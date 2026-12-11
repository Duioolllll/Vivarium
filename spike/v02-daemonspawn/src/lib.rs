//! Shared framing + fd-passing helpers for the DaemonSpawn spike (SP-1/SP-2/SP-4).
//!
//! Wire format (all integers little-endian):
//!   frame  = u32 body_len, body[body_len]
//!   body   = u32 magic 'VV01', u8 kind, u64 run_id, ...
//! The first 4 bytes (length prefix) are read with the recvmsg that carries the
//! ancillary fds, so a stream socket never over-reads into the next frame.

use std::io;
use std::os::unix::io::RawFd;

pub const MAGIC: u32 = 0x56563031; // "VV01"
pub const REQ_STDIO: u8 = 1;
pub const REQ_PTY: u8 = 2;
pub const RESP_PTY_READY: u8 = 1;
pub const RESP_STATUS: u8 = 2;
pub const STATE_EXITED: u8 = 0;
pub const STATE_SIGNALED: u8 = 1;
pub const STATE_OTHER: u8 = 2;

/// Exit code the client uses when the daemon connection is lost before a final
/// status arrives (75 = EX_TEMPFAIL). Documented client convention.
pub const EXIT_NO_STATUS: i32 = 75;

fn cmsg_space(nfds: usize) -> usize {
    unsafe { libc::CMSG_SPACE((nfds * std::mem::size_of::<RawFd>()) as u32) as usize }
}

/// Send one frame (length-prefixed body). If `fds` is non-empty they travel with
/// the first sendmsg chunk via SCM_RIGHTS.
pub fn send_frame(sock: RawFd, body: &[u8], fds: &[RawFd]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(body);
    let mut sent = 0usize;
    let mut first = true;
    while sent < buf.len() {
        let mut iov = libc::iovec {
            iov_base: unsafe { buf.as_ptr().add(sent) } as *mut libc::c_void,
            iov_len: buf.len() - sent,
        };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        let mut control: Vec<u8> = Vec::new();
        if first && !fds.is_empty() {
            control = vec![0u8; cmsg_space(fds.len())];
            msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
            msg.msg_controllen = control.len() as _;
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&msg);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len =
                    libc::CMSG_LEN((fds.len() * std::mem::size_of::<RawFd>()) as u32) as u64 as _;
                let data = libc::CMSG_DATA(cmsg) as *mut RawFd;
                std::ptr::copy_nonoverlapping(fds.as_ptr(), data, fds.len());
            }
        }
        let n = unsafe { libc::sendmsg(sock, &msg, 0) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        sent += n as usize;
        first = false;
    }
    Ok(())
}

/// Receive one frame plus any fds attached to its first chunk.
pub fn recv_frame(sock: RawFd) -> io::Result<(Vec<u8>, Vec<RawFd>)> {
    // 1) recvmsg for the 4-byte length prefix; ancillary data rides along here.
    let mut lenbuf = [0u8; 4];
    let mut control = vec![0u8; cmsg_space(8)];
    let mut iov = libc::iovec {
        iov_base: lenbuf.as_mut_ptr() as *mut libc::c_void,
        iov_len: 4,
    };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = control.len() as _;
    let n = loop {
        let n = unsafe { libc::recvmsg(sock, &mut msg, 0) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        break n;
    };
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof on length"));
    }
    if n < 4 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short length"));
    }
    let mut fds: Vec<RawFd> = Vec::new();
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(cmsg) as *const RawFd;
                let count = ((*cmsg).cmsg_len as usize
                    - libc::CMSG_LEN(0) as usize)
                    / std::mem::size_of::<RawFd>();
                for i in 0..count {
                    fds.push(*data.add(i));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    let body_len = u32::from_le_bytes(lenbuf) as usize;
    if body_len > (1 << 26) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    // 2) plain reads for the rest of the body.
    let mut body = vec![0u8; body_len];
    let mut got = 0usize;
    while got < body_len {
        let n = unsafe {
            libc::recv(
                sock,
                body.as_mut_ptr().add(got) as *mut libc::c_void,
                body_len - got,
                0,
            )
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof in body"));
        }
        got += n as usize;
    }
    Ok((body, fds))
}

/// Little-endian cursor over a frame body.
pub struct Reader<'a> {
    pub buf: &'a [u8],
    pub pos: usize,
}
impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    pub fn u32(&mut self) -> io::Result<u32> {
        if self.pos + 4 > self.buf.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "short u32"));
        }
        let v = u32::from_le_bytes(self.buf[self.pos..self.pos + 4].try_into().unwrap());
        self.pos += 4;
        Ok(v)
    }
    pub fn u64(&mut self) -> io::Result<u64> {
        if self.pos + 8 > self.buf.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "short u64"));
        }
        let v = u64::from_le_bytes(self.buf[self.pos..self.pos + 8].try_into().unwrap());
        self.pos += 8;
        Ok(v)
    }
    pub fn u16(&mut self) -> io::Result<u16> {
        if self.pos + 2 > self.buf.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "short u16"));
        }
        let v = u16::from_le_bytes(self.buf[self.pos..self.pos + 2].try_into().unwrap());
        self.pos += 2;
        Ok(v)
    }
    pub fn u8(&mut self) -> io::Result<u8> {
        if self.pos + 1 > self.buf.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "short u8"));
        }
        let v = self.buf[self.pos];
        self.pos += 1;
        Ok(v)
    }
    pub fn i32(&mut self) -> io::Result<i32> {
        Ok(self.u32()? as i32)
    }
    pub fn bytes(&mut self, n: usize) -> io::Result<Vec<u8>> {
        if self.pos + n > self.buf.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "short bytes"));
        }
        let v = self.buf[self.pos..self.pos + n].to_vec();
        self.pos += n;
        Ok(v)
    }
    pub fn len_prefixed(&mut self) -> io::Result<Vec<u8>> {
        let n = self.u32()? as usize;
        self.bytes(n)
    }
}

pub fn put_u32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}
pub fn put_u64(v: &mut Vec<u8>, x: u64) {
    v.extend_from_slice(&x.to_le_bytes());
}
pub fn put_u16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}

/// Spawn request body: magic, kind, run_id, rows, cols, argc, argv...
pub fn encode_spawn(kind: u8, run_id: u64, rows: u16, cols: u16, argv: &[Vec<u8>]) -> Vec<u8> {
    let mut b = Vec::new();
    put_u32(&mut b, MAGIC);
    b.push(kind);
    put_u64(&mut b, run_id);
    put_u16(&mut b, rows);
    put_u16(&mut b, cols);
    put_u32(&mut b, argv.len() as u32);
    for a in argv {
        put_u32(&mut b, a.len() as u32);
        b.extend_from_slice(a);
    }
    b
}

/// Status/ready response body.
pub fn encode_response(
    kind: u8,
    run_id: u64,
    state: u8,
    code_or_sig: i32,
    core_dumped: bool,
    supervisor_pid: i32,
) -> Vec<u8> {
    let mut b = Vec::new();
    put_u32(&mut b, MAGIC);
    b.push(kind);
    put_u64(&mut b, run_id);
    b.push(state);
    put_u32(&mut b, code_or_sig as u32);
    b.push(core_dumped as u8);
    put_u32(&mut b, supervisor_pid as u32);
    b
}

#[derive(Debug, Clone)]
pub struct SpawnReq {
    pub kind: u8,
    pub run_id: u64,
    pub rows: u16,
    pub cols: u16,
    pub argv: Vec<Vec<u8>>,
}

pub fn parse_spawn(body: &[u8]) -> io::Result<SpawnReq> {
    let mut r = Reader::new(body);
    if r.u32()? != MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad magic"));
    }
    let kind = r.u8()?;
    let run_id = r.u64()?;
    let rows = r.u16()?;
    let cols = r.u16()?;
    let argc = r.u32()? as usize;
    let mut argv = Vec::with_capacity(argc);
    for _ in 0..argc {
        argv.push(r.len_prefixed()?);
    }
    Ok(SpawnReq {
        kind,
        run_id,
        rows,
        cols,
        argv,
    })
}

#[derive(Debug, Clone, Copy)]
pub struct Response {
    pub kind: u8,
    pub run_id: u64,
    pub state: u8,
    pub code_or_sig: i32,
    pub core_dumped: bool,
    pub supervisor_pid: i32,
}

pub fn parse_response(body: &[u8]) -> io::Result<Response> {
    let mut r = Reader::new(body);
    if r.u32()? != MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad magic"));
    }
    Ok(Response {
        kind: r.u8()?,
        run_id: r.u64()?,
        state: r.u8()?,
        code_or_sig: r.i32()?,
        core_dumped: r.u8()? != 0,
        supervisor_pid: r.i32()?,
    })
}

/// Client exit convention: workload exit code verbatim; death by signal s -> 128+s.
pub fn status_to_exit_code(state: u8, code_or_sig: i32) -> i32 {
    match state {
        STATE_EXITED => code_or_sig,
        STATE_SIGNALED => 128 + code_or_sig,
        _ => 125,
    }
}

pub fn clear_cloexec(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
        }
    }
}

pub fn set_cloexec(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

/// Extract an integer field from the hand-written status JSON (spike-grade parser).
pub fn json_int(text: &str, key: &str) -> Option<i64> {
    let pat = format!("\"{}\":", key);
    let idx = text.find(&pat)? + pat.len();
    let rest = text[idx..].trim_start();
    if rest.starts_with("null") {
        return None;
    }
    let num: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    num.parse().ok()
}

pub fn json_bool(text: &str, key: &str) -> bool {
    let pat = format!("\"{}\":true", key);
    text.contains(&pat)
}
