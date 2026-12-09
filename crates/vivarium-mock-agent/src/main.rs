//! vivarium-mock-agent binary. See the crate-level documentation in
//! `lib.rs` for the full README (flags, protocols, sessions, modes).

use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
use vivarium_mock_agent::{
    alloc_steps, build_events, extract_stream_json_prompt, generate_session_id, generate_turn_id,
    now_unix_ms, parse_signal, prompt_preview, resolve_state_dir, validate_session_id, Args,
    InputFormat, PatternGen, SessionInfo, SessionStore, Usage, FNV1A64_INIT,
};

fn diag(msg: &str) {
    let _ = writeln!(io::stderr(), "vivarium-mock-agent: {msg}");
}

fn fail2(msg: &str) -> ! {
    diag(msg);
    std::process::exit(2);
}

#[derive(Debug)]
enum EmitError {
    BrokenPipe,
    Other(io::Error),
}

fn emit_error_exit(e: EmitError) -> ! {
    match e {
        EmitError::BrokenPipe => std::process::exit(141),
        EmitError::Other(err) => fail2(&format!("stdout write failed: {err}")),
    }
}

fn sleep_ms(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// Emit event lines, delaying between lines when slow output is on.
fn emit_events<W: Write>(
    w: &mut W,
    events: &[String],
    delay_ms: Option<u64>,
) -> Result<(), EmitError> {
    for (idx, line_text) in events.iter().enumerate() {
        if idx > 0 {
            if let Some(ms) = delay_ms {
                sleep_ms(ms);
            }
        }
        w.write_all(line_text.as_bytes())
            .and_then(|()| w.write_all(b"\n"))
            .and_then(|()| w.flush())
            .map_err(|e| {
                if e.kind() == io::ErrorKind::BrokenPipe {
                    EmitError::BrokenPipe
                } else {
                    EmitError::Other(e)
                }
            })?;
    }
    Ok(())
}

/// Write exactly `n` pattern bytes in 8 KiB chunks; returns the checksum.
fn emit_pattern<W: Write>(w: &mut W, n: u64, delay_ms: Option<u64>) -> Result<u64, EmitError> {
    let mut gen = PatternGen::new();
    let mut hash = FNV1A64_INIT;
    let mut remaining = n;
    let mut first = true;
    let mut buf = [0u8; 8192];
    while remaining > 0 {
        if !first {
            if let Some(ms) = delay_ms {
                sleep_ms(ms);
            }
        }
        first = false;
        let take = std::cmp::min(remaining, buf.len() as u64) as usize;
        gen.fill(&mut buf[..take]);
        hash = vivarium_mock_agent::fnv1a64_update(hash, &buf[..take]);
        w.write_all(&buf[..take])
            .and_then(|()| w.flush())
            .map_err(|e| {
                if e.kind() == io::ErrorKind::BrokenPipe {
                    EmitError::BrokenPipe
                } else {
                    EmitError::Other(e)
                }
            })?;
        remaining -= take as u64;
    }
    Ok(hash)
}

fn read_stdin_prompt(args: &Args) -> String {
    let mut bytes: Vec<u8> = Vec::new();
    if let Err(e) = io::stdin().lock().read_to_end(&mut bytes) {
        fail2(&format!("reading stdin failed: {e}"));
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    match args.input_format {
        InputFormat::Text => text,
        InputFormat::StreamJson => match extract_stream_json_prompt(&text) {
            Ok(p) => p,
            Err(e) => fail2(&e),
        },
    }
}

fn spawn_children(count: u64) -> Result<Vec<Child>, String> {
    let exe: PathBuf = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    let spawner_pid = std::process::id() as i32;
    let mut children: Vec<Child> = Vec::new();
    for _ in 0..count {
        let mut cmd = Command::new(&exe);
        cmd.arg("--internal-child-sleep")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // PR_SET_PDEATHSIG=SIGKILL: children die with this process, so a
        // supervisor killing only the parent still leaves no orphans
        // (standalone equivalent of a cgroup tree kill). The ppid check
        // closes the race where the parent died between fork and prctl.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != spawner_pid {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
        match cmd.spawn() {
            Ok(child) => {
                diag(&format!("child pid={}", child.id()));
                children.push(child);
            }
            Err(e) => {
                return Err(format!("spawning child {} failed: {e}", children.len()));
            }
        }
    }
    Ok(children)
}

/// Held anonymous-memory allocation. One-shot, or grown gradually by a
/// helper thread; never shrunk/freed until the process exits.
struct AllocHold {
    buf: Arc<Mutex<Vec<u8>>>,
}

fn touch_from(buf: &mut [u8], start: usize) {
    let mut i = start;
    while i < buf.len() {
        buf[i] = 1;
        i += 4096;
    }
    if !buf.is_empty() {
        let last = buf.len() - 1;
        buf[last] = 1;
    }
}

impl AllocHold {
    fn start(args: &Args) -> AllocHold {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        if args.alloc_mb == 0 {
            return AllocHold { buf };
        }
        let target_bytes = (args.alloc_mb * 1024 * 1024) as usize;
        if args.alloc_step_mb == 0 {
            {
                let mut guard = buf.lock().unwrap();
                guard.resize(target_bytes, 0);
                touch_from(&mut guard, 0);
                std::hint::black_box(guard.as_ptr());
            }
            diag(&format!(
                "allocated_mb={} touched_bytes={target_bytes}",
                args.alloc_mb
            ));
            return AllocHold { buf };
        }
        // Gradual growth on a helper thread; the buffer is only ever
        // extended (never freed) and lives until process exit.
        let steps = alloc_steps(args.alloc_mb, args.alloc_step_mb);
        let thread_buf = Arc::clone(&buf);
        let step_ms = args.step_ms;
        let target_mb = args.alloc_mb;
        std::thread::spawn(move || {
            let total_steps = steps.len();
            for (idx, cum_mb) in steps.iter().enumerate() {
                let cum_bytes = (*cum_mb * 1024 * 1024) as usize;
                {
                    let mut guard = thread_buf.lock().unwrap();
                    let prev = guard.len();
                    guard.resize(cum_bytes, 0);
                    touch_from(&mut guard, prev);
                    std::hint::black_box(guard.as_ptr());
                }
                diag(&format!(
                    "alloc_step: allocated_mb_now={cum_mb} target_mb={target_mb}"
                ));
                if idx + 1 < total_steps {
                    sleep_ms(step_ms);
                }
            }
            diag(&format!(
                "allocated_mb={target_mb} touched_bytes={target_bytes}"
            ));
        });
        AllocHold { buf }
    }

    fn len(&self) -> usize {
        self.buf.lock().map(|g| g.len()).unwrap_or(0)
    }
}

/// Sweep `reclaimable-<pid>.tmp` files in the state dir whose pid is dead
/// (left behind by SIGKILL/crash). Live pids and our own file are kept.
fn sweep_stale_reclaimable(state_dir: &std::path::Path) {
    let own = std::process::id() as i32;
    let entries = match std::fs::read_dir(state_dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = match name.to_str() {
            Some(n) => n.to_string(),
            None => continue,
        };
        let pid_str = match name
            .strip_prefix("reclaimable-")
            .and_then(|rest| rest.strip_suffix(".tmp"))
        {
            Some(p) => p,
            None => continue,
        };
        let pid: i32 = match pid_str.parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        if pid == own {
            continue;
        }
        let alive = unsafe { libc::kill(pid, 0) } == 0
            || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
        if !alive {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Create the reclaimable file: `mb` MiB of real bytes, fsynced, mode 0600,
/// named `reclaimable-<pid>.tmp` inside the private state dir.
fn create_reclaimable(state_dir: &std::path::Path, mb: u64) -> Result<PathBuf, String> {
    let path = state_dir.join(format!("reclaimable-{}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&path)
        .map_err(|e| format!("create {}: {e}", path.display()))?;
    let chunk = [0xa5u8; 64 * 1024];
    let mut remaining = mb * 1024 * 1024;
    while remaining > 0 {
        let take = std::cmp::min(remaining, chunk.len() as u64) as usize;
        file.write_all(&chunk[..take])
            .map_err(|e| format!("write {}: {e}", path.display()))?;
        remaining -= take as u64;
    }
    file.flush()
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("fsync {}: {e}", path.display()))?;
    diag(&format!("reclaimable_mb={mb} path={}", path.display()));
    Ok(path)
}

fn remove_reclaimable(path: &Option<PathBuf>) {
    if let Some(p) = path {
        let _ = std::fs::remove_file(p);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TtyOutcome {
    Finish,
    Interrupt,
}

fn tty_winsize(fd: i32) -> (u16, u16) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
    if rc != 0 {
        return (0, 0);
    }
    (ws.ws_col, ws.ws_row)
}

fn run_tty(
    args: &Args,
    info: &SessionInfo,
    events: &[String],
    mut stdout: impl Write,
) -> Result<TtyOutcome, String> {
    let mut tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|e| format!("--tty requires /dev/tty: {e}"))?;
    let fd = tty.as_raw_fd();

    let mut original: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd, &mut original) } != 0 {
        return Err(format!(
            "--tty: tcgetattr(/dev/tty) failed: {}",
            io::Error::last_os_error()
        ));
    }
    let mut raw = original;
    unsafe {
        libc::cfmakeraw(&mut raw);
        libc::tcsetattr(fd, libc::TCSANOW, &raw);
    }
    let restore = |fd: i32, original: &libc::termios| unsafe {
        libc::tcsetattr(fd, libc::TCSANOW, original);
    };

    let winch_flag = Arc::new(AtomicBool::new(false));
    let int_flag = Arc::new(AtomicBool::new(false));
    let term_flag = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(libc::SIGWINCH, Arc::clone(&winch_flag))
        .map_err(|e| format!("registering SIGWINCH handler: {e}"))?;
    signal_hook::flag::register(libc::SIGINT, Arc::clone(&int_flag))
        .map_err(|e| format!("registering SIGINT handler: {e}"))?;
    if !args.ignore_sigterm {
        signal_hook::flag::register(libc::SIGTERM, Arc::clone(&term_flag))
            .map_err(|e| format!("registering SIGTERM handler: {e}"))?;
    }

    let (cols, rows) = tty_winsize(fd);
    let _ = writeln!(
        tty,
        "vivarium-mock-agent tty: cols={cols} rows={rows} session={}",
        info.session_id
    );
    let _ = tty.flush();

    // Protocol events go to the tty in tty mode.
    if let Err(e) = emit_events(&mut tty, events, args.event_delay_ms()) {
        restore(fd, &original);
        return Err(format!("writing events to /dev/tty failed: {e:?}"));
    }
    if args.stdout_bytes > 0 {
        match emit_pattern(&mut stdout, args.stdout_bytes, args.event_delay_ms()) {
            Ok(hash) => {
                diag(&format!(
                    "stdout_bytes={} fnv1a64={hash:016x}",
                    args.stdout_bytes
                ));
            }
            Err(e) => {
                restore(fd, &original);
                return Err(format!("writing --stdout-bytes pattern failed: {e:?}"));
            }
        }
    }

    let mut key_buf = [0u8; 64];
    loop {
        if term_flag.swap(false, Ordering::SeqCst) {
            restore(fd, &original);
            unsafe {
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
                libc::raise(libc::SIGTERM);
            }
            std::process::exit(143);
        }
        if int_flag.swap(false, Ordering::SeqCst) {
            let _ = writeln!(tty, "interrupt");
            let _ = tty.flush();
            restore(fd, &original);
            return Ok(TtyOutcome::Interrupt);
        }
        if winch_flag.swap(false, Ordering::SeqCst) {
            let (c, r) = tty_winsize(fd);
            let _ = writeln!(tty, "winch: cols={c} rows={r}");
            let _ = tty.flush();
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 20) };
        if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
            let n =
                unsafe { libc::read(fd, key_buf.as_mut_ptr() as *mut libc::c_void, key_buf.len()) };
            if n == 0 {
                let _ = writeln!(tty, "eof");
                let _ = tty.flush();
                restore(fd, &original);
                return Ok(TtyOutcome::Finish);
            }
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                restore(fd, &original);
                return Err(format!("reading /dev/tty failed: {err}"));
            }
            for &byte in &key_buf[..n as usize] {
                match byte {
                    0x03 => {
                        let _ = writeln!(tty, "interrupt");
                        let _ = tty.flush();
                        restore(fd, &original);
                        return Ok(TtyOutcome::Interrupt);
                    }
                    0x04 => {
                        let _ = writeln!(tty, "eof");
                        let _ = tty.flush();
                        restore(fd, &original);
                        return Ok(TtyOutcome::Finish);
                    }
                    b'q' => {
                        let _ = writeln!(tty, "quit");
                        let _ = tty.flush();
                        restore(fd, &original);
                        return Ok(TtyOutcome::Finish);
                    }
                    _ => {}
                }
            }
        }
    }
}

fn main() {
    let args = Args::parse();

    // Hidden child mode for --spawn-children: just sleep until killed.
    // Checked before validation/env effects so children are inert.
    if args.internal_child_sleep {
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }

    if let Err(e) = args.validate() {
        fail2(&e);
    }

    if args.ignore_sigterm {
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
        }
    }

    if let Some(ms) = args.crash_after_ms {
        std::thread::spawn(move || {
            sleep_ms(ms);
            unsafe {
                // The Rust runtime installs a SIGSEGV handler (stack-overflow
                // guard) that would swallow a bare raise(); reset to SIG_DFL
                // first so the process really dies by SIGSEGV.
                libc::signal(libc::SIGSEGV, libc::SIG_DFL);
                libc::raise(libc::SIGSEGV);
            }
        });
    }

    // Kept alive for the whole run; children also die via PDEATHSIG.
    let _children: Vec<Child> = match spawn_children(args.spawn_children) {
        Ok(c) => c,
        Err(e) => fail2(&e),
    };

    let state_dir = match resolve_state_dir(&args.state_dir) {
        Ok(p) => p,
        Err(e) => fail2(&e),
    };
    let store = match SessionStore::open(&state_dir) {
        Ok(s) => s,
        Err(e) => fail2(&e),
    };
    sweep_stale_reclaimable(&state_dir);

    // Resolve the session id.
    let resume_spec: Option<String> = if args.continue_ {
        Some("last".to_string())
    } else {
        args.resume.clone()
    };
    let session_id: String = match &resume_spec {
        Some(spec) if spec == "last" => match store.last() {
            Some(rec) => rec.session_id,
            None => fail2("no previous session to resume (state dir is empty)"),
        },
        Some(spec) => match store.load(spec) {
            Ok(Some(_)) => spec.clone(),
            Ok(None) => fail2(&format!(
                "unknown session {spec:?}: cannot resume, no such session in {}",
                state_dir.display()
            )),
            Err(e) => fail2(&e),
        },
        None => match &args.session_id {
            Some(id) => {
                if let Err(e) = validate_session_id(id) {
                    fail2(&e);
                }
                id.clone()
            }
            None => generate_session_id(),
        },
    };

    // Prompt assembly: stdin part first, then positional/--prompt.
    let read_stdin = if args.tty {
        false
    } else if args.stdin_prompt {
        true
    } else if args.no_stdin {
        false
    } else {
        !io::stdin().is_terminal()
    };
    let mut prompt_parts: Vec<String> = Vec::new();
    if read_stdin {
        let text = read_stdin_prompt(&args);
        if !text.is_empty() {
            prompt_parts.push(text);
        }
    }
    if !args.prompt_parts.is_empty() {
        prompt_parts.push(args.prompt_parts.join(" "));
    }
    if let Some(p) = &args.prompt {
        if !p.is_empty() {
            prompt_parts.push(p.clone());
        }
    }
    let effective_prompt = prompt_parts.join("\n");
    let preview = prompt_preview(&effective_prompt);

    // Persist the turn immediately (counts even if killed mid-turn).
    let (mut record, resumed, prior_turns) =
        match store.begin_turn(&session_id, effective_prompt.len(), &preview, now_unix_ms()) {
            Ok(v) => v,
            Err(e) => fail2(&e),
        };
    let info = SessionInfo {
        session_id: session_id.clone(),
        resumed,
        prior_turns,
        prompt_len: effective_prompt.len(),
        prompt_preview: preview,
    };
    let turn_id = generate_turn_id();

    // Allocation is touched now and held for the whole run (gradual when
    // --alloc-step-mb is set); reclaimable file likewise held until a
    // graceful exit path removes it.
    let alloc_hold = AllocHold::start(&args);
    let reclaimable_path: Option<PathBuf> = if args.reclaimable_mb > 0 {
        match create_reclaimable(&state_dir, args.reclaimable_mb) {
            Ok(p) => Some(p),
            Err(e) => fail2(&e),
        }
    } else {
        None
    };

    let events = build_events(
        args.protocol,
        &info,
        args.model_calls,
        &turn_id,
        now_unix_ms(),
        args.exit_code,
    );

    let stdout = io::stdout();
    if args.tty {
        match run_tty(&args, &info, &events, stdout.lock()) {
            Ok(TtyOutcome::Finish) => {}
            Ok(TtyOutcome::Interrupt) => {
                remove_reclaimable(&reclaimable_path);
                std::process::exit(130);
            }
            Err(e) => fail2(&e),
        }
    } else if args.stdout_bytes > 0 {
        match emit_pattern(&mut stdout.lock(), args.stdout_bytes, args.event_delay_ms()) {
            Ok(hash) => {
                diag(&format!(
                    "stdout_bytes={} fnv1a64={hash:016x}",
                    args.stdout_bytes
                ));
            }
            Err(e) => {
                remove_reclaimable(&reclaimable_path);
                emit_error_exit(e);
            }
        }
    } else {
        let mut lock = stdout.lock();
        if let Err(e) = emit_events(&mut lock, &events, args.event_delay_ms()) {
            remove_reclaimable(&reclaimable_path);
            emit_error_exit(e);
        }
    }

    if args.hold_ms > 0 {
        sleep_ms(args.hold_ms);
    }

    if let Err(e) = store.complete_turn(&mut record, Usage::after(args.model_calls), now_unix_ms())
    {
        fail2(&e);
    }

    if args.hang {
        loop {
            // Keep the allocation referenced/resident while hanging.
            std::hint::black_box(alloc_hold.len());
            std::thread::sleep(Duration::from_secs(3600));
        }
    }

    // Graceful exit paths from here on remove the reclaimable file.
    remove_reclaimable(&reclaimable_path);

    if let Some(spec) = &args.signal {
        let sig = match parse_signal(spec) {
            Ok(s) => s,
            Err(e) => fail2(&e),
        };
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
        // Unreachable for fatal default dispositions; SIGKILL/SIGSTOP
        // semantics aside, never fall through to a normal exit.
        std::process::exit(128 + sig);
    }

    std::process::exit(args.exit_code as i32);
}
