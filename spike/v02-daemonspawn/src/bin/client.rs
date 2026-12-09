//! Spike client: sends its stdio fds (stdio mode) or relays a PTY master (pty mode).
//!
//!   client stdio <sock> -- <argv...>
//!   client pty   <sock> <rows> <cols> -- <argv...>
//!
//! Exit convention: workload exit code verbatim; death by signal s -> 128+s;
//! daemon connection lost before final status -> 75 (EX_TEMPFAIL).
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::RawFd;
use std::os::unix::net::UnixStream;

use vv_daemonspawn_spike as vv;

static WINCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
extern "C" fn on_winch(_sig: libc::c_int) {
    WINCH.store(true, std::sync::atomic::Ordering::SeqCst);
}

fn connect(path: &str) -> io::Result<UnixStream> {
    UnixStream::connect(path)
}

fn run_id() -> u64 {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    t ^ ((unsafe { libc::getpid() } as u64) << 32)
}

fn await_status(stream: &UnixStream) -> Option<vv::Response> {
    use std::os::unix::io::AsRawFd;
    match vv::recv_frame(stream.as_raw_fd()) {
        Ok((body, _fds)) => vv::parse_response(&body).ok(),
        Err(e) => {
            eprintln!("[client] no final status ({e}) -> exit 75");
            None
        }
    }
}

fn stdio_mode(sock: &str, argv: Vec<Vec<u8>>) -> i32 {
    let stream = match connect(sock) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[client] connect {sock}: {e}");
            return vv::EXIT_NO_STATUS;
        }
    };
    use std::os::unix::io::AsRawFd;
    let body = vv::encode_spawn(vv::REQ_STDIO, run_id(), 0, 0, &argv);
    if let Err(e) = vv::send_frame(stream.as_raw_fd(), &body, &[0, 1, 2]) {
        eprintln!("[client] send stdio fds: {e}");
        return vv::EXIT_NO_STATUS;
    }
    // Our stdio fds now belong to the workload as well (same open file
    // descriptions). All we do is wait for the daemon's status on the socket;
    // no workload bytes pass through this process.
    match await_status(&stream) {
        Some(resp) => vv::status_to_exit_code(resp.state, resp.code_or_sig),
        None => vv::EXIT_NO_STATUS,
    }
}

fn get_winsize(fd: RawFd) -> Option<(u16, u16)> {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws as *mut _) };
    if r == 0 && (ws.ws_row != 0 || ws.ws_col != 0) {
        Some((ws.ws_row, ws.ws_col))
    } else {
        None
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

fn pty_mode(sock: &str, rows: u16, cols: u16, argv: Vec<Vec<u8>>) -> i32 {
    let stream = match connect(sock) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[client] connect {sock}: {e}");
            return vv::EXIT_NO_STATUS;
        }
    };
    use std::os::unix::io::AsRawFd;
    let body = vv::encode_spawn(vv::REQ_PTY, run_id(), rows, cols, &argv);
    if let Err(e) = vv::send_frame(stream.as_raw_fd(), &body, &[]) {
        eprintln!("[client] send pty request: {e}");
        return vv::EXIT_NO_STATUS;
    }
    let (body, fds) = match vv::recv_frame(stream.as_raw_fd()) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[client] recv pty master: {e}");
            return vv::EXIT_NO_STATUS;
        }
    };
    if fds.is_empty() {
        eprintln!("[client] daemon sent no master fd");
        return vv::EXIT_NO_STATUS;
    }
    let master = fds[0];
    let ready = vv::parse_response(&body).ok();
    eprintln!(
        "[client] PTY_READY master_fd={master} supervisor_pid={}",
        ready.map(|r| r.supervisor_pid).unwrap_or(-1)
    );

    // Raw mode on our own tty so control bytes (^C, ^D) reach the workload's
    // line discipline untouched.
    let mut saved_termios: Option<libc::termios> = None;
    let stdin_is_tty = unsafe { libc::isatty(0) == 1 };
    if stdin_is_tty {
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) == 0 {
                saved_termios = Some(t);
                let mut raw = t;
                libc::cfmakeraw(&mut raw);
                libc::tcsetattr(0, libc::TCSANOW, &raw);
            }
        }
    }
    unsafe { libc::signal(libc::SIGWINCH, on_winch as usize) };

    let mut last_size = get_winsize(0).or(Some((rows, cols)));
    let mut stdin_open = true;
    'relay: loop {
        // Propagate size: on SIGWINCH, and also by polling each iteration (the
        // harness pty may not deliver SIGWINCH if we are not its fg session).
        let flag = WINCH.swap(false, std::sync::atomic::Ordering::SeqCst);
        if flag || stdin_is_tty {
            if let Some(sz) = get_winsize(0) {
                if last_size != Some(sz) {
                    set_winsize(master, sz.0, sz.1);
                    last_size = Some(sz);
                }
            }
        }
        let mut fds_poll: Vec<libc::pollfd> = Vec::new();
        if stdin_open {
            fds_poll.push(libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        fds_poll.push(libc::pollfd {
            fd: master,
            events: libc::POLLIN,
            revents: 0,
        });
        let n = unsafe { libc::poll(fds_poll.as_mut_ptr(), fds_poll.len() as _, 100) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if n == 0 {
            continue;
        }
        let mut idx = 0;
        if stdin_open {
            let rev = fds_poll[idx].revents;
            idx += 1;
            if rev & libc::POLLIN != 0 {
                let mut buf = [0u8; 8192];
                let r = unsafe { libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                if r > 0 {
                    let mut off = 0;
                    while off < r as usize {
                        let w = unsafe {
                            libc::write(
                                master,
                                buf.as_ptr().add(off) as *const libc::c_void,
                                r as usize - off,
                            )
                        };
                        if w <= 0 {
                            break 'relay;
                        }
                        off += w as usize;
                    }
                } else if r == 0 {
                    stdin_open = false; // EOF: keep relaying master->stdout until slave closes.
                } else if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    stdin_open = false;
                }
            }
            if rev & (libc::POLLHUP | libc::POLLERR) != 0 && rev & libc::POLLIN == 0 {
                stdin_open = false;
            }
        }
        let rev = fds_poll[idx].revents;
        if rev & libc::POLLIN != 0 || rev & (libc::POLLHUP | libc::POLLERR) != 0 {
            let mut buf = [0u8; 8192];
            let r = unsafe { libc::read(master, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if r > 0 {
                let mut off = 0;
                let mut broken = false;
                while off < r as usize {
                    let w = unsafe {
                        libc::write(
                            1,
                            buf.as_ptr().add(off) as *const libc::c_void,
                            r as usize - off,
                        )
                    };
                    if w <= 0 {
                        broken = true;
                        break;
                    }
                    off += w as usize;
                }
                if broken {
                    break;
                }
            } else {
                // r==0 or EIO: slave side closed (workload exited) -> relay done.
                break;
            }
        }
    }
    unsafe { libc::close(master) };
    if let Some(mut t) = saved_termios {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &mut t) };
    }
    // Final status still travels on the daemon control socket.
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(15)));
    match await_status(&stream) {
        Some(resp) => vv::status_to_exit_code(resp.state, resp.code_or_sig),
        None => vv::EXIT_NO_STATUS,
    }
}

fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let mode = args.get(1).and_then(|s| s.to_str()).unwrap_or("");
    // split at "--"
    let sep = args.iter().position(|a| a == "--");
    let Some(sep) = sep else {
        eprintln!("usage: client stdio <sock> -- <argv...> | client pty <sock> <rows> <cols> -- <argv...>");
        std::process::exit(64);
    };
    let argv: Vec<Vec<u8>> = args[sep + 1..]
        .iter()
        .map(|a| a.as_bytes().to_vec())
        .collect();
    let code = match mode {
        "stdio" => {
            let sock = args.get(2).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            stdio_mode(&sock, argv)
        }
        "pty" => {
            let sock = args.get(2).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let rows: u16 = args.get(3).and_then(|s| s.to_str()).and_then(|s| s.parse().ok()).unwrap_or(24);
            let cols: u16 = args.get(4).and_then(|s| s.to_str()).and_then(|s| s.parse().ok()).unwrap_or(80);
            pty_mode(&sock, rows, cols, argv)
        }
        _ => 64,
    };
    std::process::exit(code);
}
