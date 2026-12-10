//! Wire framing: line/FD-aware read+write over the daemon socket.

use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::Instant;

use anyhow::Result;
use serde::Serialize;

use super::MAX_LINE;

/// Line reader over recvmsg: collects SCM_RIGHTS descriptors sent
/// with a request line and hands them to that line's dispatch.
/// Socket timeouts apply per recvmsg; the frame deadline is
/// recomputed so a partial line cannot renew it.
pub(crate) struct LineReader {
    stream: UnixStream,
    buffer: Vec<u8>,
    pending_fds: Vec<std::os::fd::OwnedFd>,
    pub(crate) deadline: Option<Instant>,
}

pub(crate) const MAX_RECV_FDS: usize = 8;

impl LineReader {
    pub(crate) fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
            pending_fds: Vec::new(),
            deadline: None,
        }
    }

    /// Read one newline-terminated line into `bytes`. Returns the
    /// byte count (0 on clean EOF at a line boundary) and the
    /// descriptors attached to this line's sends.
    pub(crate) fn read_line(
        &mut self,
        bytes: &mut Vec<u8>,
    ) -> io::Result<(usize, Vec<std::os::fd::OwnedFd>)> {
        bytes.clear();
        loop {
            if let Some(pos) = self.buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=pos).collect();
                if line.len() as u64 > MAX_LINE {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid JSON-RPC frame length",
                    ));
                }
                bytes.extend_from_slice(&line);
                return Ok((line.len(), std::mem::take(&mut self.pending_fds)));
            }
            if self.buffer.len() as u64 >= MAX_LINE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid JSON-RPC frame length",
                ));
            }
            // Socket timeouts apply to individual receives. Recompute
            // the remaining time so a partial line cannot keep
            // renewing the frame deadline.
            let remaining = match self.deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    Some(remaining)
                }
                None => None,
            };
            self.stream.set_read_timeout(remaining)?;
            let mut chunk = [0u8; 16384];
            let (size, fds) =
                vivarium_sys::recv_rights(self.stream.as_raw_fd(), &mut chunk, MAX_RECV_FDS)?;
            self.pending_fds.extend(fds);
            if size == 0 {
                if self.buffer.is_empty() {
                    return Ok((0, std::mem::take(&mut self.pending_fds)));
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "invalid JSON-RPC frame length",
                ));
            }
            self.buffer.extend_from_slice(&chunk[..size]);
        }
    }
}

pub(super) fn write_line(stream: &mut UnixStream, value: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
    Ok(())
}

pub(super) fn write_line_with_fds(
    stream: &mut UnixStream,
    value: &impl Serialize,
    fds: &[std::os::fd::OwnedFd],
) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    if fds.is_empty() {
        stream.write_all(&bytes)?;
        return Ok(());
    }
    let rights: Vec<RawFd> = fds.iter().map(|fd| fd.as_raw_fd()).collect();
    vivarium_sys::send_rights(stream.as_raw_fd(), &rights, &bytes)?;
    Ok(())
}
