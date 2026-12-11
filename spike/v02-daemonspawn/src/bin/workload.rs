//! Synthetic workloads for the DaemonSpawn spikes.
//!   workload cat
//!   workload exit <code>
//!   workload signal <NAME>
//!   workload argvhex
//!   workload sleep <secs>
//!   workload bindata <nbytes>   (writes deterministic byte pattern to stdout)
//!   workload tty-open           (open /dev/tty, read one line, read to EOF)
//!   workload tty-winch          (print size; on SIGWINCH re-print; on SIGINT exit 42)
use std::io::{self, Read, Write};
use std::os::unix::io::RawFd;

static WINCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static INT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
extern "C" fn on_winch(_s: libc::c_int) {
    WINCH.store(true, std::sync::atomic::Ordering::SeqCst);
}
extern "C" fn on_int(_s: libc::c_int) {
    INT.store(true, std::sync::atomic::Ordering::SeqCst);
}

fn tty_open() -> io::Result<RawFd> {
    let cname = std::ffi::CString::new("/dev/tty").unwrap();
    let fd = unsafe { libc::open(cname.as_ptr(), libc::O_RDWR) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

fn tty_write(fd: RawFd, s: &str) {
    unsafe {
        let mut off = 0;
        while off < s.len() {
            let w = libc::write(fd, s.as_ptr().add(off) as *const libc::c_void, s.len() - off);
            if w <= 0 {
                break;
            }
            off += w as usize;
        }
    }
}

fn tty_read(fd: RawFd, buf: &mut [u8]) -> isize {
    unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) }
}

fn become_fg(fd: RawFd) {
    unsafe {
        // Standard shell practice: ignore SIGTTOU/SIGTTIN around tcsetpgrp,
        // otherwise calling it from a background pgrp stops us with SIGTTOU.
        libc::signal(libc::SIGTTOU, libc::SIG_IGN);
        libc::signal(libc::SIGTTIN, libc::SIG_IGN);
        libc::setpgid(0, 0);
        libc::tcsetpgrp(fd, libc::getpgrp());
    }
}

fn winsize_str(fd: RawFd) -> String {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws as *mut _) } == 0 {
        format!("SIZE {} {}\n", ws.ws_row, ws.ws_col)
    } else {
        "SIZE err\n".into()
    }
}

fn mode_tty_open() -> i32 {
    let fd = match tty_open() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("tty-open: open /dev/tty: {e}");
            return 3;
        }
    };
    become_fg(fd);
    tty_write(fd, "TTY_OPEN_OK\n");
    // Read one line (canonical mode delivers the whole line).
    let mut line: Vec<u8> = Vec::new();
    let mut b = [0u8; 1];
    loop {
        let r = tty_read(fd, &mut b);
        if r == 0 {
            tty_write(fd, "TTY_EOF\n");
            return 0;
        }
        if r < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            tty_write(fd, "TTY_READ_ERR\n");
            return 4;
        }
        if b[0] == b'\n' {
            break;
        }
        line.push(b[0]);
    }
    while line.last() == Some(&b'\r') {
        line.pop();
    }
    tty_write(
        fd,
        &format!("LINE:{}\n", String::from_utf8_lossy(&line)),
    );
    // Next read: harness sends ^D -> EOF marker path.
    let mut buf = [0u8; 64];
    loop {
        let r = tty_read(fd, &mut buf);
        if r == 0 {
            tty_write(fd, "TTY_EOF\n");
            return 0;
        }
        if r < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            tty_write(fd, "TTY_READ_ERR\n");
            return 4;
        }
    }
}

fn mode_tty_winch() -> i32 {
    let fd = match tty_open() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("tty-winch: open /dev/tty: {e}");
            return 3;
        }
    };
    become_fg(fd);
    unsafe {
        libc::signal(libc::SIGWINCH, on_winch as usize);
        libc::signal(libc::SIGINT, on_int as usize);
    }
    tty_write(fd, &winsize_str(fd));
    while !INT.load(std::sync::atomic::Ordering::SeqCst) {
        if WINCH.swap(false, std::sync::atomic::Ordering::SeqCst) {
            tty_write(fd, &winsize_str(fd));
        }
        unsafe { libc::usleep(20_000) };
    }
    tty_write(fd, "GOT_SIGINT\n");
    42
}

fn signal_num(name: &str) -> Option<i32> {
    Some(match name {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "ILL" => libc::SIGILL,
        "TRAP" => libc::SIGTRAP,
        "ABRT" => libc::SIGABRT,
        "BUS" => libc::SIGBUS,
        "FPE" => libc::SIGFPE,
        "KILL" => libc::SIGKILL,
        "USR1" => libc::SIGUSR1,
        "SEGV" => libc::SIGSEGV,
        "USR2" => libc::SIGUSR2,
        "PIPE" => libc::SIGPIPE,
        "ALRM" => libc::SIGALRM,
        "TERM" => libc::SIGTERM,
        "SYS" => libc::SIGSYS,
        _ => name.parse().ok()?,
    })
}

fn main() {
    // Behave like a plain C program: Rust installs SIG_IGN for SIGPIPE; a client
    // workload exec'd directly would get SIG_DFL. Restore it (supervise also
    // resets before exec; belt and braces, and needed when run standalone).
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    // args_os, not args(): argv may be non-UTF8 (that is precisely what SP-1
    // checks); std::env::args() panics on invalid UTF-8.
    let args: Vec<String> = std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let mode = args.get(1).map(|s| s.as_str()).unwrap_or("");
    let code = match mode {
        "cat" => {
            let mut inp = io::stdin().lock();
            let mut out = io::stdout().lock();
            match io::copy(&mut inp, &mut out).and_then(|_| out.flush()) {
                Ok(_) => 0,
                Err(_) => 1,
            }
        }
        "bindata" => {
            let n: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
            let mut out = io::stdout().lock();
            let mut buf = vec![0u8; 65536];
            let mut written = 0usize;
            while written < n {
                let take = buf.len().min(n - written);
                for (i, b) in buf[..take].iter_mut().enumerate() {
                    *b = ((written + i) % 251) as u8;
                }
                if out.write_all(&buf[..take]).is_err() {
                    break;
                }
                written += take;
            }
            let _ = out.flush();
            0
        }
        "exit" => args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0),
        "signal" => {
            unsafe {
                // Avoid multi-MB core files in the spike dir.
                let lim = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                libc::setrlimit(libc::RLIMIT_CORE, &lim);
            }
            let name = args.get(2).map(|s| s.as_str()).unwrap_or("");
            match signal_num(name) {
                Some(sig) => {
                    unsafe {
                        libc::signal(sig, libc::SIG_DFL);
                        libc::raise(sig);
                        libc::_exit(128 + sig);
                    }
                }
                None => 64,
            }
        }
        "argvhex" => {
            let os_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
            let mut out = io::stdout().lock();
            for (i, a) in os_args.iter().enumerate() {
                use std::os::unix::ffi::OsStrExt;
                let hex: String = a.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
                let _ = writeln!(out, "argv[{i}]={hex}");
            }
            let _ = out.flush();
            0
        }
        "sleep" => {
            let secs: f64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0.0);
            std::thread::sleep(std::time::Duration::from_secs_f64(secs));
            0
        }
        "tty-open" => mode_tty_open(),
        "tty-winch" => mode_tty_winch(),
        _ => 64,
    };
    std::process::exit(code);
}
