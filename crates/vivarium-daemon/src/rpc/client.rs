//! Outbound RPC client (response timeouts, scheduler calls).

use std::io;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use vivarium_core::Event;

use super::{
    BUSY, CLIENT_RESPONSE_TIMEOUT, LIFECYCLE_CLIENT_TIMEOUT, RESPONSE_TIMEOUT, RpcError,
    WRITE_TIMEOUT, LineReader, lifecycle, write_line, write_line_with_fds,
};

pub struct Client {
    reader: LineReader,
    pub(super) stream: UnixStream,
    next_id: u64,
    pub(super) response_timeout: Option<Duration>,
    /// Descriptors carried by the most recent reply line.
    last_reply_fds: Vec<std::os::fd::OwnedFd>,
}

pub(super) fn client_response_timeout(value: Option<&str>) -> Option<Duration> {
    match value.and_then(|value| value.parse().ok()) {
        Some(0) => None,
        Some(seconds) => Some(Duration::from_secs(seconds)),
        None => Some(CLIENT_RESPONSE_TIMEOUT),
    }
}

impl Client {
    pub fn connect(socket: &Path) -> Result<Self> {
        let stream =
            UnixStream::connect(socket).context("cannot connect to the vivarium daemon")?;
        Self::from_stream(stream)
    }

    /// Use an already connected socket for the onboarding health check.
    pub fn for_health_check(stream: UnixStream, timeout: Duration) -> Result<Self> {
        let mut client = Self::from_stream(stream)?;
        client.stream.set_write_timeout(Some(timeout))?;
        client.response_timeout = Some(timeout);
        Ok(client)
    }

    pub(super) fn from_stream(stream: UnixStream) -> Result<Self> {
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        Ok(Self {
            reader: LineReader::new(stream.try_clone()?),
            stream,
            next_id: 1,
            response_timeout: client_response_timeout(
                std::env::var("VIVARIUM_RPC_TIMEOUT_SECS").ok().as_deref(),
            ),
            last_reply_fds: Vec::new(),
        })
    }

    pub fn call<T: DeserializeOwned>(&mut self, method: &str, params: Value) -> Result<T> {
        let (value, _fds) = self.call_inner(method, params, &[], false)?;
        Ok(value)
    }

    /// Call with SCM_RIGHTS descriptors attached to the request
    /// line (DaemonSpawn stdio fds).
    pub fn call_with_fds<T: DeserializeOwned>(
        &mut self,
        method: &str,
        params: Value,
        fds: &[std::os::fd::OwnedFd],
    ) -> Result<T> {
        let (value, _dropped) = self.call_inner(method, params, fds, false)?;
        Ok(value)
    }

    /// Call expecting SCM_RIGHTS descriptors on the reply line
    /// (PTY master fd); returns them owned.
    pub fn call_with_fd_reply(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<(Value, Vec<std::os::fd::OwnedFd>)> {
        self.call_inner(method, params, &[], true)
    }

    pub(super) fn call_inner<T: DeserializeOwned>(
        &mut self,
        method: &str,
        params: Value,
        send_fds: &[std::os::fd::OwnedFd],
        take_fds: bool,
    ) -> Result<(T, Vec<std::os::fd::OwnedFd>)> {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({"jsonrpc":"2.0","method":method,"params":params,"id":id});
        let sent = if send_fds.is_empty() {
            write_line(&mut self.stream, &request)
        } else {
            write_line_with_fds(&mut self.stream, &request, send_fds)
        };
        let response = if let Err(write_error) = sent {
            // An overloaded listener can send its refusal and close before
            // the first request reaches it. Check for that reply after EPIPE.
            let timeout = self
                .stream
                .write_timeout()
                .ok()
                .flatten()
                .unwrap_or(WRITE_TIMEOUT);
            self.read_reply(Some(timeout)).map_err(|_| write_error)?
        } else {
            // The attach response contains the terminal's exit status.
            let timeout = if method == "attach" {
                None
            } else if lifecycle(method) {
                self.response_timeout
                    .map(|timeout| timeout.max(LIFECYCLE_CLIENT_TIMEOUT))
            } else {
                self.response_timeout
            };
            self.read_reply(timeout)?
        };
        let connection_refused = response.get("id").is_some_and(Value::is_null)
            && matches!(response["error"]["code"].as_i64(), Some(code) if code == i64::from(BUSY) || code == i64::from(RESPONSE_TIMEOUT));
        if response.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || (!connection_refused && response.get("id").and_then(Value::as_u64) != Some(id))
        {
            bail!("invalid JSON-RPC response");
        }
        if let Some(error) = response.get("error") {
            return Err(serde_json::from_value::<RpcError>(error.clone())?.into());
        }
        let value = response
            .get("result")
            .context("JSON-RPC response has no result")?;
        let decoded: T = serde_json::from_value(value.clone())?;
        let fds = if take_fds {
            std::mem::take(&mut self.last_reply_fds)
        } else {
            Vec::new()
        };
        Ok((decoded, fds))
    }

    pub(super) fn read_reply(&mut self, timeout: Option<Duration>) -> Result<Value> {
        self.reader.deadline = timeout.map(|duration| {
            let now = Instant::now();
            now.checked_add(duration)
                .unwrap_or(now + CLIENT_RESPONSE_TIMEOUT)
        });
        let reply = self.read_response();
        self.reader.deadline = None;
        if reply.as_ref().is_err_and(|err| {
            err.downcast_ref::<io::Error>().is_some_and(|err| {
                matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                )
            })
        }) {
            // A late response or a partial frame cannot be used by a later call.
            let _ = self.stream.shutdown(Shutdown::Both);
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for a response from the vivarium daemon; the operation may still complete, check `vivarium ls`",
            )
            .into());
        }
        reply
    }

    pub(super) fn read_response(&mut self) -> Result<Value> {
        let mut line = Vec::new();
        let (size, fds) = self.reader.read_line(&mut line)?;
        self.last_reply_fds = fds;
        if size == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection to the vivarium daemon closed",
            )
            .into());
        }
        Ok(serde_json::from_slice(&line)?)
    }

    pub fn next_event(&mut self) -> Result<Option<Event>> {
        let mut line = Vec::new();
        let (size, _fds) = self.reader.read_line(&mut line)?;
        if size == 0 {
            return Ok(None);
        }
        Ok(Some(serde_json::from_slice(&line)?))
    }

    pub fn raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }
}
