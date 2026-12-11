//! Toy DaemonSpawn daemon + `supervise` mode + status-file reaping (SP-1/SP-2/SP-4).
//!
//! Modes:
//!   daemon serve <sock_path> <status_dir>
//!   daemon reap  <status_dir>
//!   daemon supervise --status <path> --go-fd <n> (--stdio <i,o,e> | --tty-fd <n>) -- <argv...>
use std::ffi::CString;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::io::RawFd;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use vv_daemonspawn_spike as vv;

// ---------- supervise ----------

fn read_start_ticks(pid: i32) -> i64 {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return -1;
    };
    let Some(rparen) = stat.rfind(')') else { return -1 };
    // fields after comm start at field 3 (state); starttime is field 22 -> index 19 here
    stat[rparen + 2..]
        .split_whitespace()
        .nth(19)
        .and_then(|s| s.parse().ok())
        .unwrap_or(-1)
}

fn boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn write_status_atomic(path: &str, json: &str) -> io::Result<()> {
    let tmp = format!("{}.tmp{}", path, unsafe { libc::getpid() });
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

fn supervise_main(args: &[std::ffi::OsString]) -> i32 {
    let mut status_path: Option<String> = None;
    let mut go_fd: RawFd = -1;
    let mut stdio_fds: Option<(RawFd, RawFd, RawFd)> = None;
    let mut tty_fd: RawFd = -1;
    let mut i = 0;
    while i < args.len() && args[i] != "--" {
        match args[i].to_str().unwrap_or("") {
            "--status" => {
                i += 1;
                status_path = args.get(i).map(|s| s.to_string_lossy().into_owned());
            }
            "--go-fd" => {
                i += 1;
                go_fd = args.get(i).and_then(|s| s.to_str()).and_then(|s| s.parse().ok()).unwrap_or(-1);
            }
            "--stdio" => {
                i += 1;
                if let Some(s) = args.get(i).and_then(|s| s.to_str()) {
                    let p: Vec<RawFd> = s.split(',').filter_map(|x| x.parse().ok()).collect();
                    if p.len() == 3 {
                        stdio_fds = Some((p[0], p[1], p[2]));
                    }
                }
            }
            "--tty-fd" => {
                i += 1;
                tty_fd = args.get(i).and_then(|s| s.to_str()).and_then(|s| s.parse().ok()).unwrap_or(-1);
            }
            _ => {}
        }
        i += 1;
    }
    let workload_argv: Vec<std::ffi::OsString> = args.iter().skip(i + 1).cloned().collect();
    let Some(status_path) = status_path else { return 125 };
    if workload_argv.is_empty() || go_fd < 0 {
        return 125;
    }

    unsafe {
        // The supervisor must not die from job-control signals generated on the
        // workload's controlling tty (^C goes to the foreground pgrp; the
        // supervisor shares the session in this spike design).
        for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU, libc::SIGWINCH] {
            libc::signal(sig, libc::SIG_IGN);
        }
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
        if libc::setsid() < 0 {
            // Already a pgrp leader (should not happen via daemon fork); continue anyway.
        }
        if tty_fd >= 0 {
            libc::ioctl(tty_fd, libc::TIOCSCTTY, 0);
            libc::dup2(tty_fd, 0);
            libc::dup2(tty_fd, 1);
            libc::dup2(tty_fd, 2);
            if tty_fd > 2 {
                libc::close(tty_fd);
            }
        } else if let Some((fi, fo, fe)) = stdio_fds {
            libc::dup2(fi, 0);
            libc::dup2(fo, 1);
            libc::dup2(fe, 2);
            for f in [fi, fo, fe] {
                if f > 2 {
                    libc::close(f);
                }
            }
        } else {
            return 125;
        }
    }

    // Wait for the daemon's GO byte before exec'ing the workload (placement hook).
    let mut byte = [0u8; 1];
    let mut go_ok = false;
    loop {
        let n = unsafe { libc::read(go_fd, byte.as_mut_ptr() as *mut libc::c_void, 1) };
        if n == 1 {
            go_ok = byte[0] == 1;
            break;
        }
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
        }
        break; // EOF: daemon died before GO.
    }
    unsafe { libc::close(go_fd) };
    if !go_ok {
        return 125;
    }

    // Fork the workload; supervisor stays to reap it (and any reparented
    // descendants, since we are a child subreaper).
    let cargv: Vec<CString> = workload_argv
        .iter()
        .map(|a| CString::new(a.as_bytes()).unwrap_or_default())
        .collect();
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return 125;
    }
    if pid == 0 {
        unsafe {
            // A normal C program would not inherit Rust's SIGPIPE ignore; restore
            // defaults for job signals so the workload behaves like a direct exec.
            for sig in [
                libc::SIGPIPE,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGTSTP,
                libc::SIGTTIN,
                libc::SIGTTOU,
                libc::SIGWINCH,
            ] {
                libc::signal(sig, libc::SIG_DFL);
            }
            let mut ptrs: Vec<*const libc::c_char> =
                cargv.iter().map(|c| c.as_ptr()).collect();
            ptrs.push(std::ptr::null());
            libc::execvp(cargv[0].as_ptr(), ptrs.as_ptr());
            libc::_exit(127);
        }
    }
    let workload_pid = pid;
    let start_ticks = read_start_ticks(workload_pid);

    let mut main_status: Option<i32> = None;
    loop {
        let mut st: libc::c_int = 0;
        let n = unsafe { libc::waitpid(-1, &mut st, 0) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break; // ECHILD: nobody left to reap.
        }
        if n == workload_pid {
            main_status = Some(st);
            // Keep looping: adopted grandchildren (subreaper) may still exit later.
            // But if we are nobody's ancestor anymore waitpid will return ECHILD.
            // To avoid hanging forever on a daemonized grandchild we continue only
            // while waitpid blocks would... spike workloads do not daemonize; the
            // loop ends at the next ECHILD once reparented stragglers die. A
            // WNOHANG probe decides: if children remain, block in waitpid again,
            // which is the correct subreaper behaviour.
            let mut st2: libc::c_int = 0;
            let probe = unsafe { libc::waitpid(-1, &mut st2, libc::WNOHANG) };
            if probe == 0 {
                // Children exist but none exited yet: fall through to blocking wait.
                continue;
            }
            if probe < 0 {
                break;
            }
            // probe reaped someone else; loop (it may have been a straggler).
            if probe != workload_pid {
                continue;
            }
        }
    }

    let (exit_code, signal, core_dumped) = match main_status {
        Some(st) if libc::WIFEXITED(st) => (Some(libc::WEXITSTATUS(st)), None, false),
        Some(st) if libc::WIFSIGNALED(st) => (
            None,
            Some(libc::WTERMSIG(st)),
            libc::WCOREDUMP(st),
        ),
        _ => (None, None, false),
    };
    let sup_pid = unsafe { libc::getpid() };
    let json = format!(
        "{{\"supervisor_pid\":{},\"workload_pid\":{},\"start_ticks\":{},\"boot_id\":\"{}\",\"exit_code\":{},\"signal\":{},\"core_dumped\":{},\"ended_at\":{:.3}}}",
        sup_pid,
        workload_pid,
        start_ticks,
        boot_id(),
        exit_code.map(|v| v.to_string()).unwrap_or_else(|| "null".into()),
        signal.map(|v| v.to_string()).unwrap_or_else(|| "null".into()),
        core_dumped,
        now_unix(),
    );
    let _ = write_status_atomic(&status_path, &json);
    match (exit_code, signal) {
        (Some(c), _) => c,
        (_, Some(s)) => 128 + s,
        _ => 125,
    }
}

// ---------- daemon serve / reap ----------

fn sweep_status_dir(dir: &Path, prefix: &str) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut paths: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().map(|x| x == "json").unwrap_or(false))
        .collect();
    paths.sort();
    for p in paths {
        match std::fs::read_to_string(&p) {
            Ok(text) => {
                println!("{prefix} {} {}", p.display(), text.trim());
                let _ = std::fs::remove_file(&p);
            }
            Err(e) => println!("{prefix}_error {} {e}", p.display()),
        }
    }
    let _ = io::stdout().flush();
}

/// Fork+exec our own binary in `supervise` mode. Returns (sup_pid, go_write_fd).
/// The child inherits `inherit_fds` (stdio triple or tty slave) plus the GO pipe;
/// all other daemon fds are CLOEXEC or explicitly closed pre-exec.
fn spawn_supervise(
    status_path: &str,
    inherit: &[RawFd],
    tty: bool,
    workload_argv: &[Vec<u8>],
    close_in_child: &[RawFd],
) -> io::Result<(i32, RawFd)> {
    let exe = std::env::current_exe()?;
    let mut go_pipe = [0 as RawFd; 2];
    if unsafe { libc::pipe2(go_pipe.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let (go_read, go_write) = (go_pipe[0], go_pipe[1]);

    let mut arg_os: Vec<std::ffi::OsString> = vec![
        "supervise".into(),
        "--status".into(),
        status_path.into(),
        "--go-fd".into(),
        go_read.to_string().into(),
    ];
    if tty {
        arg_os.push("--tty-fd".into());
        arg_os.push(inherit[0].to_string().into());
    } else {
        arg_os.push("--stdio".into());
        arg_os.push(
            format!("{},{},{}", inherit[0], inherit[1], inherit[2]).into(),
        );
    }
    arg_os.push("--".into());
    for a in workload_argv {
        arg_os.push(std::ffi::OsString::from_vec(a.clone()));
    }
    let exe_os: std::ffi::OsString = exe.clone().into();
    let cargv: Vec<CString> = std::iter::once(&exe_os)
        .chain(arg_os.iter())
        .map(|a| CString::new(a.as_bytes()).expect("argv without NUL"))
        .collect();

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        unsafe {
            libc::close(go_read);
            libc::close(go_write);
        }
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        unsafe {
            libc::close(go_write);
            for f in close_in_child {
                if *f >= 0 {
                    libc::close(*f);
                }
            }
            vv::clear_cloexec(go_read);
            for f in inherit {
                vv::clear_cloexec(*f);
            }
            let mut ptrs: Vec<*const libc::c_char> =
                cargv.iter().map(|c| c.as_ptr()).collect();
            ptrs.push(std::ptr::null());
            libc::execv(cargv[0].as_ptr(), ptrs.as_ptr());
            libc::_exit(127);
        }
    }
    unsafe {
        libc::close(go_read);
        for f in inherit {
            libc::close(*f);
        }
    }
    Ok((pid, go_write))
}

fn openpty_pair() -> io::Result<(RawFd, RawFd)> {
    unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
        if master < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::grantpt(master) != 0 || libc::unlockpt(master) != 0 {
            libc::close(master);
            return Err(io::Error::last_os_error());
        }
        let mut name = [0u8; 128];
        if libc::ptsname_r(master, name.as_mut_ptr() as *mut libc::c_char, name.len()) != 0 {
            libc::close(master);
            return Err(io::Error::last_os_error());
        }
        let cname = CString::new(name.iter().take_while(|&&b| b != 0).cloned().collect::<Vec<u8>>())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "ptsname"))?;
        let slave = libc::open(cname.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        if slave < 0 {
            libc::close(master);
            return Err(io::Error::last_os_error());
        }
        Ok((master, slave))
    }
}

fn set_winsize(fd: RawFd, rows: u16, cols: u16) {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws as *const _) };
}

fn handle_conn(conn: RawFd, listen_fd: RawFd, status_dir: &Path, counter: u64) {
    let (body, fds) = match vv::recv_frame(conn) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[daemon] recv_frame error: {e}");
            unsafe { libc::close(conn) };
            return;
        }
    };
    let req = match vv::parse_spawn(&body) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[daemon] parse error: {e}");
            unsafe { libc::close(conn) };
            return;
        }
    };
    let run_id = if req.run_id != 0 { req.run_id } else { counter };
    let status_path = status_dir
        .join(format!("run-{run_id}.json"))
        .to_string_lossy()
        .into_owned();

    if req.kind == vv::REQ_STDIO {
        if fds.len() < 3 || req.argv.is_empty() {
            eprintln!("[daemon] stdio req with {} fds / {} argv", fds.len(), req.argv.len());
            unsafe { libc::close(conn) };
            return;
        }
        let (sup_pid, go_write) = match spawn_supervise(
            &status_path,
            &fds[..3],
            false,
            &req.argv,
            &[conn, listen_fd],
        ) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[daemon] spawn_supervise error: {e}");
                unsafe { libc::close(conn) };
                return;
            }
        };
        println!("[daemon] SPAWN run={run_id} supervisor_pid={sup_pid}");
        let _ = io::stdout().flush();
        unsafe { libc::write(go_write, [1u8].as_ptr() as *const libc::c_void, 1) };
        unsafe { libc::close(go_write) };
        let mut st: libc::c_int = 0;
        loop {
            let n = unsafe { libc::waitpid(sup_pid, &mut st, 0) };
            if n >= 0 {
                break;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
        let (state, code, core) = status_from_file(&status_path);
        println!("[daemon] EXITED run={run_id} state={state} code_or_sig={code} core={core}");
        let _ = io::stdout().flush();
        let resp = vv::encode_response(vv::RESP_STATUS, run_id, state, code, core, sup_pid);
        let _ = vv::send_frame(conn, &resp, &[]);
        unsafe { libc::close(conn) };
    } else if req.kind == vv::REQ_PTY {
        if req.argv.is_empty() {
            unsafe { libc::close(conn) };
            return;
        }
        let (master, slave) = match openpty_pair() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("[daemon] openpty error: {e}");
                unsafe { libc::close(conn) };
                return;
            }
        };
        set_winsize(master, req.rows, req.cols);
        let (sup_pid, go_write) = match spawn_supervise(
            &status_path,
            &[slave],
            true,
            &req.argv,
            &[conn, listen_fd, master],
        ) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[daemon] spawn_supervise error: {e}");
                unsafe {
                    libc::close(master);
                    libc::close(conn);
                }
                return;
            }
        };
        println!("[daemon] SPAWN run={run_id} supervisor_pid={sup_pid} pty=1");
        let _ = io::stdout().flush();
        unsafe { libc::write(go_write, [1u8].as_ptr() as *const libc::c_void, 1) };
        unsafe { libc::close(go_write) };
        // Hand the master to the client; daemon leaves the byte path entirely.
        let resp = vv::encode_response(vv::RESP_PTY_READY, run_id, vv::STATE_OTHER, 0, false, sup_pid);
        if let Err(e) = vv::send_frame(conn, &resp, &[master]) {
            eprintln!("[daemon] send pty_ready error: {e}");
        }
        unsafe { libc::close(master) };
        let mut st: libc::c_int = 0;
        loop {
            let n = unsafe { libc::waitpid(sup_pid, &mut st, 0) };
            if n >= 0 {
                break;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
        let (state, code, core) = status_from_file(&status_path);
        println!("[daemon] EXITED run={run_id} state={state} code_or_sig={code} core={core}");
        let _ = io::stdout().flush();
        let resp = vv::encode_response(vv::RESP_STATUS, run_id, state, code, core, sup_pid);
        let _ = vv::send_frame(conn, &resp, &[]);
        unsafe { libc::close(conn) };
    } else {
        eprintln!("[daemon] unknown kind {}", req.kind);
        unsafe { libc::close(conn) };
    }
}

fn status_from_file(path: &str) -> (u8, i32, bool) {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let core = vv::json_bool(&text, "core_dumped");
            if let Some(c) = vv::json_int(&text, "exit_code") {
                (vv::STATE_EXITED, c as i32, core)
            } else if let Some(s) = vv::json_int(&text, "signal") {
                (vv::STATE_SIGNALED, s as i32, core)
            } else {
                (vv::STATE_OTHER, 125, core)
            }
        }
        Err(_) => (vv::STATE_OTHER, 125, false),
    }
}

fn serve(sock_path: &str, status_dir: &Path) -> i32 {
    std::fs::create_dir_all(status_dir).ok();
    sweep_status_dir(status_dir, "REAPED_ON_START");
    let _ = std::fs::remove_file(sock_path);
    let listener = match UnixListener::bind(sock_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[daemon] bind {sock_path} failed: {e}");
            return 70;
        }
    };
    use std::os::unix::io::AsRawFd;
    let listen_fd = listener.as_raw_fd();
    println!("[daemon] READY sock={sock_path} status_dir={}", status_dir.display());
    let _ = io::stdout().flush();
    let mut counter: u64 = 0;
    for conn in listener.incoming() {
        match conn {
            Ok(stream) => {
                use std::os::unix::io::IntoRawFd;
                let fd = stream.into_raw_fd();
                vv::set_cloexec(fd);
                counter += 1;
                let dir = status_dir.to_path_buf();
                let n = counter;
                std::thread::spawn(move || handle_conn(fd, listen_fd, &dir, n));
            }
            Err(e) => eprintln!("[daemon] accept error: {e}"),
        }
    }
    0
}

fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let code = match args.first().and_then(|s| s.to_str()) {
        Some("serve") => serve(
            args.get(1).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default().as_str(),
            &PathBuf::from(args.get(2).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()),
        ),
        Some("reap") => {
            let dir = PathBuf::from(
                args.get(1)
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
            sweep_status_dir(&dir, "REAPED");
            0
        }
        Some("supervise") => supervise_main(&args[1..]),
        _ => {
            eprintln!("usage: daemon serve <sock> <status_dir> | daemon reap <status_dir> | daemon supervise ...");
            64
        }
    };
    std::process::exit(code);
}
