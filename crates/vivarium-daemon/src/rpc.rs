use std::fs::{self, File};
use std::io::{self, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use vivarium_core::Event;

const MAX_LINE: u64 = 128 * 1024;
const MAX_ORDINARY_CLIENTS: usize = 32;
const MAX_LONG_LIVED_CLIENTS: usize = 32;
const MAX_OVERFLOW_CLIENTS: usize = 16;
const MAX_CLASSIFYING_CLIENTS: usize = 16;
const MAX_REQUIRED_CLIENTS: usize = 8;
const MAX_STOP_CLIENTS: usize = 8;
const REQUIRED_QUEUE_CAPACITY: usize = 16;
const CAPACITY_RETRY: Duration = Duration::from_millis(5);
const ACCEPT_INITIAL_BACKOFF: Duration = Duration::from_millis(10);
const ACCEPT_MAX_BACKOFF: Duration = Duration::from_secs(1);
const ACCEPT_LOG_INTERVAL: Duration = Duration::from_secs(5);
const PRIORITY_POLL_INTERVAL: Duration = Duration::from_millis(20);
const FIRST_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const CLASSIFICATION_TIMEOUT: Duration = Duration::from_secs(1);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const CLIENT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
const SCHEDULER_RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);
// Lifecycle replies wait for the work itself: worktree creation (git, up to
// 120s), launch and ownership verification, or a checkpoint restore. Their
// deadlines must exceed that path, or a client could see a timeout while the
// agent still starts and then launch a duplicate on retry.
const LIFECYCLE_SCHEDULER_TIMEOUT: Duration = Duration::from_secs(240);
const LIFECYCLE_CLIENT_TIMEOUT: Duration = Duration::from_secs(270);

fn lifecycle(method: &str) -> bool {
    matches!(method, "run" | "resume" | "stop" | "restore")
}
pub(crate) fn required(method: &str) -> bool {
    matches!(method, "stop" | "event" | "gate.finish" | "gate.poll")
}

fn overload(method: &str) -> RpcError {
    if matches!(
        method,
        "run" | "resume" | "stop" | "restore" | "gate.acquire"
    ) {
        RpcError::busy()
    } else {
        RpcError::domain("vivarium daemon connection capacity reached")
    }
}

const BUSY: i32 = -32001;
const RESPONSE_TIMEOUT: i32 = -32002;

#[derive(Debug, Clone, Deserialize, Serialize, thiserror::Error)]
#[error("{message}")]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    /// Structured refusal detail (D96): `{"code": "<diagnostic>"}`
    /// for placement/capacity refusals. Additive: v0.1 clients that
    /// never read `data` keep working from `message` alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn is_busy(&self) -> bool {
        self.code == BUSY
    }

    pub fn is_timeout(&self) -> bool {
        self.code == RESPONSE_TIMEOUT
    }

    pub(crate) fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub(crate) fn with_data(code: i32, message: impl Into<String>, data: Value) -> Self {
        Self {
            code,
            message: message.into(),
            data: Some(data),
        }
    }

    pub(crate) fn domain(message: impl Into<String>) -> Self {
        Self::new(-32000, message)
    }

    pub(crate) fn invalid() -> Self {
        Self::new(-32602, "Invalid params")
    }

    fn busy() -> Self {
        Self::new(BUSY, "vivarium daemon is busy, retry")
    }

    pub(crate) fn timeout() -> Self {
        Self::new(
            RESPONSE_TIMEOUT,
            "vivarium daemon did not answer in time; the operation may still complete, check `vivarium ls`",
        )
    }
}

#[derive(Debug)]
pub(crate) enum Reply {
    Value(Value),
    /// Value plus SCM_RIGHTS descriptors for the reply line
    /// (PTY master fd for DaemonSpawn, ARCH §2.5).
    ValueWithFds(Value, Vec<std::os::fd::OwnedFd>),
    Attach(Box<Command>, PathBuf),
    Follow(i64),
}

#[derive(Clone)]
pub(crate) struct Scheduler {
    ordinary: SyncSender<Message>,
    required: SyncSender<Message>,
    stop: SyncSender<Message>,
}

pub(crate) struct Requests {
    ordinary: mpsc::Receiver<Message>,
    required: mpsc::Receiver<Message>,
    stop: mpsc::Receiver<Message>,
}

pub(crate) fn scheduler_channel(capacity: usize) -> (Scheduler, Requests) {
    let (ordinary, normal) = mpsc::sync_channel(capacity);
    let (required, priority) = mpsc::sync_channel(REQUIRED_QUEUE_CAPACITY);
    let (stop, stops) = mpsc::sync_channel(MAX_STOP_CLIENTS);
    (
        Scheduler {
            ordinary,
            required,
            stop,
        },
        Requests {
            ordinary: normal,
            required: priority,
            stop: stops,
        },
    )
}

impl Requests {
    pub(crate) fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Message, mpsc::RecvTimeoutError> {
        if let Ok(message) = self.stop.try_recv().or_else(|_| self.required.try_recv()) {
            return Ok(message);
        }
        match self
            .ordinary
            .recv_timeout(timeout.min(PRIORITY_POLL_INTERVAL))
        {
            // The last sender can drop after a priority message was enqueued.
            Err(mpsc::RecvTimeoutError::Disconnected) => self
                .stop
                .try_recv()
                .or_else(|_| self.required.try_recv())
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            result => result,
        }
    }

    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = Message> + '_ {
        std::iter::from_fn(|| loop {
            match self.recv_timeout(PRIORITY_POLL_INTERVAL) {
                Ok(message) => return Some(message),
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        })
    }
}

pub(crate) enum Message {
    Request {
        client: u64,
        method: String,
        params: Value,
        deadline: Instant,
        peer_pid: Option<u32>,
        reply: mpsc::Sender<Result<Reply, RpcError>>,
        /// SCM_RIGHTS descriptors attached to this request line
        /// (DaemonSpawn stdio fds, ARCH §2.4); empty for plain calls.
        fds: Vec<std::os::fd::OwnedFd>,
    },
    Events {
        after: i64,
        reply: mpsc::Sender<Result<Vec<(i64, Event)>>>,
    },
    Disconnect(u64),
}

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

fn write_line(stream: &mut UnixStream, value: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
    Ok(())
}

fn write_line_with_fds(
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

fn result(id: Value, value: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":value})
}

fn error(id: Value, error: RpcError) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":error})
}

fn call(
    scheduler: &Scheduler,
    client: u64,
    method: &str,
    params: Value,
    deadline: Instant,
    peer_pid: Option<u32>,
    fds: Vec<std::os::fd::OwnedFd>,
) -> Result<Reply, RpcError> {
    let (reply, wait) = mpsc::channel();
    let unavailable = || RpcError::new(-32603, "Scheduler unavailable");
    let priority = required(method);
    let sender = match method {
        "stop" => &scheduler.stop,
        _ if priority => &scheduler.required,
        _ => &scheduler.ordinary,
    };
    let mut message = Message::Request {
        client,
        method: method.to_owned(),
        params,
        deadline,
        peer_pid,
        reply,
        fds,
    };
    loop {
        if Instant::now() >= deadline {
            return Err(RpcError::timeout());
        }
        match sender.try_send(message) {
            Ok(()) => break,
            Err(mpsc::TrySendError::Full(pending)) if priority => {
                message = pending;
                thread::sleep(
                    CAPACITY_RETRY.min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            Err(mpsc::TrySendError::Full(_)) => return Err(overload(method)),
            Err(mpsc::TrySendError::Disconnected(_)) => return Err(unavailable()),
        }
    }
    wait.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|err| match err {
            mpsc::RecvTimeoutError::Timeout => RpcError::timeout(),
            mpsc::RecvTimeoutError::Disconnected => unavailable(),
        })?
}

enum Response {
    Json(Value),
    WithFds(Value, Vec<std::os::fd::OwnedFd>),
    Follow(Value, i64),
    Attach(Value, Box<Command>, PathBuf),
    None,
}

fn request(
    session: &mut Session<'_>,
    request: Value,
    individual: bool,
    fds: Vec<std::os::fd::OwnedFd>,
) -> Response {
    let invalid = || Response::Json(error(Value::Null, RpcError::new(-32600, "Invalid Request")));
    let Some(mut fields) = request.as_object().cloned() else {
        return invalid();
    };
    let id = fields.remove("id");
    let Some(method) = fields.get("method").and_then(Value::as_str) else {
        return invalid();
    };
    if fields.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || id
            .as_ref()
            .is_some_and(|id| !(id.is_string() || id.is_number() || id.is_null()))
    {
        return invalid();
    }
    let notification = id.is_none();
    let id = id.unwrap_or(Value::Null);
    if (!individual || notification) && matches!(method, "attach" | "events.follow") {
        return if notification {
            Response::None
        } else {
            Response::Json(error(id, RpcError::invalid()))
        };
    }
    let params = fields.get("params").cloned().unwrap_or_else(|| json!({}));
    let reply = if params.is_object() || params.is_array() {
        session.dispatch(method, params, fds)
    } else {
        Err(RpcError::invalid())
    };
    if notification {
        return Response::None;
    }
    match reply {
        Ok(Reply::Value(value)) => Response::Json(result(id, value)),
        Ok(Reply::ValueWithFds(value, fds)) => Response::WithFds(result(id, value), fds),
        Ok(Reply::Follow(after)) => Response::Follow(result(id, json!({"following":true})), after),
        Ok(Reply::Attach(command, tty)) => Response::Attach(id, command, tty),
        Err(problem) => Response::Json(error(id, problem)),
    }
}

struct SlotPool {
    active: AtomicUsize,
    limit: usize,
}

impl SlotPool {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            active: AtomicUsize::new(0),
            limit,
        })
    }

    fn acquire(self: &Arc<Self>) -> Option<Slot> {
        let mut active = self.active.load(Ordering::Relaxed);
        while active < self.limit {
            match self.active.compare_exchange_weak(
                active,
                active + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Slot(Arc::clone(self))),
                Err(current) => active = current,
            }
        }
        None
    }
}

struct Slot(Arc<SlotPool>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

struct ConnectionLimits {
    ordinary: Arc<SlotPool>,
    long_lived: Arc<SlotPool>,
    overflow: Arc<SlotPool>,
    classifying: Arc<SlotPool>,
    required: Arc<SlotPool>,
    stop: Arc<SlotPool>,
    first_request_timeout: Duration,
    idle_timeout: Duration,
    response_timeout: Duration,
    lifecycle_timeout: Duration,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            ordinary: SlotPool::new(MAX_ORDINARY_CLIENTS),
            long_lived: SlotPool::new(MAX_LONG_LIVED_CLIENTS),
            overflow: SlotPool::new(MAX_OVERFLOW_CLIENTS),
            classifying: SlotPool::new(MAX_CLASSIFYING_CLIENTS),
            required: SlotPool::new(MAX_REQUIRED_CLIENTS),
            stop: SlotPool::new(MAX_STOP_CLIENTS),
            first_request_timeout: FIRST_REQUEST_TIMEOUT,
            idle_timeout: IDLE_TIMEOUT,
            response_timeout: SCHEDULER_RESPONSE_TIMEOUT,
            lifecycle_timeout: LIFECYCLE_SCHEDULER_TIMEOUT,
        }
    }
}

#[derive(PartialEq, Eq)]
enum GateState {
    Idle,
    // An acquire can record a ticket before an error occurs.
    Unconfirmed,
    Active,
}

struct Session<'a> {
    scheduler: &'a Scheduler,
    id: u64,
    limits: &'a ConnectionLimits,
    slot: Slot,
    gate: GateState,
    timed_out: bool,
    /// SO_PEERCRED pid of the connecting process (B2 identity binding).
    peer_pid: Option<u32>,
    /// A DaemonSpawn worker is attached on this connection: it must
    /// not idle-expire (the daemon applies client-loss policy only
    /// on real disconnect).
    attached: bool,
}

impl Session<'_> {
    fn dispatch(
        &mut self,
        method: &str,
        params: Value,
        fds: Vec<std::os::fd::OwnedFd>,
    ) -> Result<Reply, RpcError> {
        let classifying = Arc::ptr_eq(&self.slot.0, &self.limits.classifying);
        if (classifying || Arc::ptr_eq(&self.slot.0, &self.limits.stop)) && method != "stop" {
            return Err(overload(method));
        }
        if classifying {
            self.slot = self.limits.stop.acquire().ok_or_else(|| overload(method))?;
        }
        if self.timed_out && !required(method) {
            return Err(RpcError::timeout());
        }
        let deadline = Instant::now()
            + if lifecycle(method) {
                self.limits.lifecycle_timeout
            } else {
                self.limits.response_timeout
            };
        if method == "stop" && Arc::ptr_eq(&self.slot.0, &self.limits.overflow) {
            // Keep the overflow slot if stop connections are already at capacity.
            if let Some(slot) = self.limits.stop.acquire() {
                self.slot = slot;
            }
        } else if required(method) && Arc::ptr_eq(&self.slot.0, &self.limits.overflow) {
            self.slot = loop {
                if let Some(slot) = self.limits.required.acquire() {
                    break slot;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    self.timed_out = true;
                    return Err(RpcError::timeout());
                }
                thread::sleep(CAPACITY_RETRY.min(remaining));
            };
        } else if matches!(
            method,
            "gate.acquire" | "events.follow" | "attach" | "worker.start" | "worker.attach_client"
        ) && !Arc::ptr_eq(&self.slot.0, &self.limits.long_lived)
        {
            self.slot = self
                .limits
                .long_lived
                .acquire()
                .ok_or_else(|| overload(method))?;
        } else if Arc::ptr_eq(&self.slot.0, &self.limits.overflow)
            || (Arc::ptr_eq(&self.slot.0, &self.limits.required) && !required(method))
        {
            self.slot = self
                .limits
                .ordinary
                .acquire()
                .ok_or_else(|| overload(method))?;
        }
        let reply = call(
            self.scheduler,
            self.id,
            method,
            params,
            deadline,
            self.peer_pid,
            fds,
        );
        if matches!(method, "worker.start" | "worker.attach_client")
            && matches!(&reply, Ok(Reply::Value(_)) | Ok(Reply::ValueWithFds(_, _)))
        {
            self.attached = true;
        }
        if method == "gate.acquire"
            && self.gate == GateState::Idle
            && !matches!(&reply, Err(err) if err.code == BUSY)
        {
            self.gate = GateState::Unconfirmed;
        }
        let reply = reply.inspect_err(|err| self.timed_out |= err.code == RESPONSE_TIMEOUT)?;
        if let Reply::Value(value) = &reply {
            match (method, value["status"].as_str()) {
                ("gate.acquire" | "gate.poll", Some("waiting" | "granted")) => {
                    self.gate = GateState::Active;
                }
                ("gate.acquire" | "gate.poll", Some("timed_out")) | ("gate.finish", _) => {
                    self.gate = GateState::Idle;
                }
                _ => {}
            }
        }
        Ok(reply)
    }

    fn restore_ordinary_slot(&mut self) -> bool {
        if Arc::ptr_eq(&self.slot.0, &self.limits.ordinary) {
            return true;
        }
        let Some(slot) = self.limits.ordinary.acquire() else {
            return false;
        };
        self.slot = slot;
        true
    }
}

fn refuse(mut stream: UnixStream) {
    // Refusals at accept time have no request ID. Do not stall the listener
    // while reporting overload to a client.
    if stream.set_nonblocking(true).is_ok() {
        let _ = write_line(&mut stream, &error(Value::Null, RpcError::busy()));
    }
    let _ = stream.shutdown(Shutdown::Write);
}

#[cfg(test)]
pub(crate) fn connection(stream: UnixStream, client: u64, scheduler: Scheduler) -> Result<()> {
    let limits = ConnectionLimits::default();
    let slot = limits.ordinary.acquire().unwrap();
    let peer = peer_pid(&stream);
    serve_connection(
        stream,
        Session {
            scheduler: &scheduler,
            id: client,
            limits: &limits,
            slot,
            gate: GateState::Idle,
            timed_out: false,
            attached: false,
            peer_pid: peer,
        },
        Instant::now(),
    )
}

fn serve_connection(stream: UnixStream, mut session: Session<'_>, accepted: Instant) -> Result<()> {
    let result = serve_requests(stream, &mut session, accepted);
    if session.gate != GateState::Idle || session.attached {
        // Keep the slot while queuing cleanup so overload cannot accumulate
        // an unbounded number of waiting connection threads.
        let _ = session
            .scheduler
            .required
            .send(Message::Disconnect(session.id));
    }
    result
}

fn serve_requests(
    mut stream: UnixStream,
    session: &mut Session<'_>,
    accepted: Instant,
) -> Result<()> {
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let first_request_timeout = if Arc::ptr_eq(&session.slot.0, &session.limits.classifying) {
        CLASSIFICATION_TIMEOUT.min(session.limits.first_request_timeout)
    } else {
        session.limits.first_request_timeout
    };
    let mut reader = LineReader::new(stream.try_clone()?);
    reader.deadline = Some(accepted + first_request_timeout);
    let mut bytes = Vec::new();
    loop {
        let line_fds: Vec<std::os::fd::OwnedFd>;
        match reader.read_line(&mut bytes) {
            Ok((0, _)) => break,
            Ok((_, fds)) => {
                line_fds = fds;
                if reader
                    .deadline
                    .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    break;
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                write_line(
                    &mut stream,
                    &error(Value::Null, RpcError::new(-32700, err.to_string())),
                )?;
                break;
            }
            Err(err) => return Err(err.into()),
        }
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Array(batch)) if !batch.is_empty() => {
                let mut first = Some(line_fds);
                let replies: Vec<_> = batch
                    .into_iter()
                    .filter_map(|item| {
                        let fds = first.take().unwrap_or_default();
                        match request(session, item, false, fds) {
                            Response::Json(value) => Some(value),
                            _ => None,
                        }
                    })
                    .collect();
                if !replies.is_empty() {
                    write_line(&mut stream, &replies)?;
                }
            }
            Ok(value) => match request(session, value, true, line_fds) {
                Response::Json(value) => write_line(&mut stream, &value)?,
                Response::WithFds(value, fds) => write_line_with_fds(&mut stream, &value, &fds)?,
                Response::None => {}
                Response::Follow(ack, after) => {
                    write_line(&mut stream, &ack)?;
                    return follow(&mut stream, session.scheduler, after);
                }
                Response::Attach(id, command, tty) => {
                    let response = match attach(*command, &tty, &stream) {
                        Ok(code) => result(id, json!({"exit_code":code})),
                        Err(_) => error(id, RpcError::domain("failed to attach terminal")),
                    };
                    write_line(&mut stream, &response)?;
                }
            },
            Err(_) => write_line(
                &mut stream,
                &error(Value::Null, RpcError::new(-32700, "Parse error")),
            )?,
        }
        if session.timed_out
            || Arc::ptr_eq(&session.slot.0, &session.limits.stop)
            || Arc::ptr_eq(&session.slot.0, &session.limits.classifying)
        {
            break;
        }
        reader.deadline = if session.gate == GateState::Active || session.attached {
            None
        } else {
            if !session.restore_ordinary_slot() {
                break;
            }
            Some(Instant::now() + session.limits.idle_timeout)
        };
    }
    Ok(())
}

fn follow(stream: &mut UnixStream, scheduler: &Scheduler, mut after: i64) -> Result<()> {
    while !peer_closed(stream, 0)? {
        let (reply, wait) = mpsc::channel();
        scheduler.ordinary.send(Message::Events { after, reply })?;
        let events = wait.recv()??;
        let has_more = events.len() == 256;
        for (sequence, event) in events {
            write_line(stream, &event)?;
            after = sequence;
        }
        if !has_more && peer_closed(stream, 250)? {
            break;
        }
    }
    Ok(())
}

fn peer_closed(stream: &UnixStream, timeout_ms: i32) -> io::Result<bool> {
    // Following and attaching dedicate a connection. Any further input ends the stream.
    vivarium_sys::wait_readable(stream.as_raw_fd(), timeout_ms)
}

fn attach(mut command: Command, tty: &Path, stream: &UnixStream) -> Result<i32> {
    let tty = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(tty)?;
    // SAFETY: tty is open and owned by this function. F_GETFL takes no third argument.
    let flags = unsafe { libc::fcntl(tty.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::isatty(tty.as_raw_fd()) } != 1
        || unsafe { libc::fcntl(tty.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0
    {
        bail!("invalid terminal");
    }
    let mut child = command
        .stdin(tty.try_clone()?)
        .stdout(tty.try_clone()?)
        .stderr(std::process::Stdio::null())
        .spawn()?;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.code().unwrap_or(1));
        }
        if peer_closed(stream, 200).unwrap_or(true) {
            let _ = child.kill();
            child.wait()?;
            bail!("terminal connection closed");
        }
    }
}

pub(crate) struct Socket {
    listener: UnixListener,
    path: PathBuf,
    _lock: File,
}

impl Socket {
    pub fn bind(path: &Path, lock_path: &Path) -> Result<Self> {
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(lock_path)?;
        // The lock file stays open for our lifetime in the Socket struct.
        if vivarium_sys::try_flock(&lock).is_err() {
            bail!("vivarium daemon is already running");
        }
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_socket() => match UnixStream::connect(path) {
                Ok(_) => bail!("vivarium daemon is already running"),
                Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
                    fs::remove_file(path)?
                }
                Err(err) => return Err(err.into()),
            },
            Ok(_) => bail!("another file exists at the socket path"),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let socket = Self {
            listener: UnixListener::bind(path)?,
            path: path.to_owned(),
            _lock: lock,
        };
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(socket)
    }

    pub fn serve(self, scheduler: Scheduler) -> Result<()> {
        serve_clients(self.listener.incoming(), scheduler, thread::sleep)
            .context("failed to accept a connection on the Vivarium daemon socket")
    }
}

fn transient_accept_error(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(
            libc::EMFILE
                | libc::ENFILE
                | libc::ENOBUFS
                | libc::ENOMEM
                | libc::ECONNABORTED
                | libc::EPROTO
                | libc::EINTR
                | libc::EAGAIN
        )
    )
}

fn serve_clients(
    connections: impl Iterator<Item = io::Result<UnixStream>>,
    scheduler: Scheduler,
    mut sleep: impl FnMut(Duration),
) -> io::Result<()> {
    let limits = Arc::new(ConnectionLimits::default());
    let mut backoff = ACCEPT_INITIAL_BACKOFF;
    let mut next_log = Instant::now();
    let mut suppressed = 0u64;
    for (index, connection) in connections.enumerate() {
        match connection {
            Ok(stream) => {
                backoff = ACCEPT_INITIAL_BACKOFF;
                start_client(stream, index as u64, &scheduler, &limits);
            }
            Err(error) if transient_accept_error(&error) => {
                let now = Instant::now();
                if now >= next_log {
                    let _ = writeln!(
                        io::stderr(),
                        "vivarium: socket accept failed: {error}; retrying in {backoff:?} ({suppressed} errors suppressed)"
                    );
                    next_log = now + ACCEPT_LOG_INTERVAL;
                    suppressed = 0;
                } else {
                    suppressed = suppressed.saturating_add(1);
                }
                sleep(backoff);
                backoff = (backoff * 2).min(ACCEPT_MAX_BACKOFF);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn start_client(
    stream: UnixStream,
    id: u64,
    scheduler: &Scheduler,
    limits: &Arc<ConnectionLimits>,
) -> Option<JoinHandle<()>> {
    let accepted = Instant::now();
    if !same_user(&stream) {
        return None;
    }
    let deadline = accepted + 2 * CLASSIFICATION_TIMEOUT;
    let slot = loop {
        if let Some(slot) = limits
            .ordinary
            .acquire()
            .or_else(|| limits.overflow.acquire())
            // Charge the stop pool only after parsing a valid stop request.
            .or_else(|| limits.classifying.acquire())
        {
            break slot;
        }
        // Keep the next connection at the head of the accept loop while a
        // classifier expires. Later connections cannot race it for the slot.
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            refuse(stream);
            return None;
        }
        thread::sleep(CAPACITY_RETRY.min(remaining));
    };
    let admitted = Instant::now();
    let scheduler = scheduler.clone();
    let limits = Arc::clone(limits);
    thread::Builder::new()
        .name("vivarium-rpc".into())
        .spawn(move || {
            let session = Session {
                scheduler: &scheduler,
                id,
                limits: &limits,
                slot,
                gate: GateState::Idle,
                timed_out: false,
                attached: false,
                peer_pid: peer_pid(&stream),
            };
            let _ = serve_connection(stream, session, admitted);
        })
        .ok()
}

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Peer pid from SO_PEERCRED (B2): `Some` only for a live,
/// positive pid; `None` leaves binding to the uid check alone.
fn peer_pid(stream: &UnixStream) -> Option<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred/len describe a writable ucred for getsockopt.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc == 0 && cred.pid > 0 {
        Some(cred.pid as u32)
    } else {
        None
    }
}

fn same_user(stream: &UnixStream) -> bool {
    vivarium_sys::peer_uid(stream).is_some_and(|uid| uid == vivarium_sys::current_uid())
}

pub struct Client {
    reader: LineReader,
    stream: UnixStream,
    next_id: u64,
    response_timeout: Option<Duration>,
    /// Descriptors carried by the most recent reply line.
    last_reply_fds: Vec<std::os::fd::OwnedFd>,
}

fn client_response_timeout(value: Option<&str>) -> Option<Duration> {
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

    fn from_stream(stream: UnixStream) -> Result<Self> {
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

    fn call_inner<T: DeserializeOwned>(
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

    fn read_reply(&mut self, timeout: Option<Duration>) -> Result<Value> {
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

    fn read_response(&mut self) -> Result<Value> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    #[test]
    fn classifies_accept_errors_by_errno() {
        for errno in [
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOBUFS,
            libc::ENOMEM,
            libc::ECONNABORTED,
            libc::EPROTO,
            libc::EINTR,
            libc::EAGAIN,
            libc::EWOULDBLOCK,
        ] {
            assert!(transient_accept_error(&io::Error::from_raw_os_error(errno)));
        }
        for errno in [
            libc::EBADF,
            libc::EINVAL,
            libc::ENOTSOCK,
            libc::EOPNOTSUPP,
            libc::EFAULT,
            libc::EIO,
        ] {
            assert!(!transient_accept_error(&io::Error::from_raw_os_error(
                errno
            )));
        }
        assert!(!transient_accept_error(&io::Error::other("unknown")));
    }

    #[test]
    fn accept_retries_with_capped_backoff_and_resets_after_serving() {
        let (scheduler, worker) = scheduler();
        let (client, server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut client = Client::from_stream(client).unwrap();
        client.response_timeout = Some(Duration::from_secs(3));
        let fd_limit = || Err(io::Error::from_raw_os_error(libc::EMFILE));
        let connections = (0..9).map(|_| fd_limit()).chain([Ok(server), fd_limit()]);
        let mut delays = Vec::new();

        serve_clients(connections, scheduler, |delay| delays.push(delay)).unwrap();

        assert_eq!(
            delays,
            [10, 20, 40, 80, 160, 320, 640, 1000, 1000, 10].map(Duration::from_millis)
        );
        assert_eq!(client.call::<Value>("ls", json!({})).unwrap(), json!([]));
        drop(client);
        worker.join().unwrap();
    }

    #[test]
    fn accept_returns_fatal_errors_immediately() {
        let (scheduler, worker) = scheduler();
        let fatal = Err(io::Error::from_raw_os_error(libc::EBADF));
        let connections =
            std::iter::once(fatal).chain(std::iter::from_fn(|| panic!("retried a fatal error")));
        let error = serve_clients(connections, scheduler, |_| {
            panic!("backed off a fatal error")
        })
        .unwrap_err();

        assert_eq!(error.raw_os_error(), Some(libc::EBADF));
        worker.join().unwrap();
    }

    fn limits() -> ConnectionLimits {
        ConnectionLimits {
            ordinary: SlotPool::new(1),
            long_lived: SlotPool::new(1),
            ..ConnectionLimits::default()
        }
    }

    fn scheduler() -> (Scheduler, JoinHandle<()>) {
        let (scheduler, messages) = scheduler_channel(4);
        let worker = thread::spawn(move || {
            let mut gate = None;
            for message in messages.iter() {
                match message {
                    Message::Request {
                        client,
                        method,
                        reply,
                        ..
                    } => {
                        let response = match method.as_str() {
                            "ls" => Reply::Value(json!([])),
                            "events.follow" => Reply::Follow(0),
                            "gate.acquire" => {
                                assert_eq!(gate.replace(client), None);
                                Reply::Value(json!({"status":"waiting","position":1}))
                            }
                            "gate.poll" => {
                                assert_eq!(gate, Some(client));
                                Reply::Value(json!({"status":"granted"}))
                            }
                            "gate.finish" => {
                                assert_eq!(gate.take(), Some(client));
                                Reply::Value(json!({"ok":true}))
                            }
                            method => panic!("unexpected method: {method}"),
                        };
                        reply.send(Ok(response)).unwrap();
                    }
                    Message::Events { reply, .. } => reply.send(Ok(Vec::new())).unwrap(),
                    Message::Disconnect(client) => assert_eq!(gate.take(), Some(client)),
                }
            }
            assert_eq!(gate, None);
        });
        (scheduler, worker)
    }

    fn connect(
        id: u64,
        scheduler: &Scheduler,
        limits: &Arc<ConnectionLimits>,
    ) -> (Client, Option<JoinHandle<()>>) {
        let (client, server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let worker = start_client(server, id, scheduler, limits);
        (Client::from_stream(client).unwrap(), worker)
    }

    fn assert_busy(client: &mut Client, method: &str) {
        let err = client.call::<Value>(method, json!({})).unwrap_err();
        let rpc_error = err.downcast_ref::<RpcError>().unwrap();
        assert_eq!(rpc_error.code, BUSY);
        assert_eq!(rpc_error.message, "vivarium daemon is busy, retry");
    }

    #[test]
    fn client_times_out_when_server_never_answers() {
        let (client, server) = UnixStream::pair().unwrap();
        let mut client = Client::from_stream(client).unwrap();
        client.response_timeout = Some(Duration::from_millis(40));
        let err = client.call::<Value>("ls", json!({})).unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::TimedOut
        );

        let mut reader = LineReader::new(server);
        let mut request = Vec::new();
        assert!(reader.read_line(&mut request).unwrap().0 > 0);
        assert_eq!(
            serde_json::from_slice::<Value>(&request).unwrap()["method"],
            "ls"
        );
        assert_eq!(reader.read_line(&mut request).unwrap().0, 0);
    }

    #[test]
    fn client_response_timeout_accepts_overrides_and_zero() {
        assert_eq!(client_response_timeout(None), Some(Duration::from_secs(30)));
        assert_eq!(
            client_response_timeout(Some("12")),
            Some(Duration::from_secs(12))
        );
        assert_eq!(client_response_timeout(Some("0")), None);
        assert_eq!(
            client_response_timeout(Some("invalid")),
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn terminal_exit_and_event_frames_are_untimed() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let mut client = Client::from_stream(client).unwrap();
        client.response_timeout = Some(Duration::ZERO);
        write_line(&mut server, &result(json!(1), json!({"exit_code":0}))).unwrap();
        assert_eq!(
            client.call::<Value>("attach", json!({})).unwrap()["exit_code"],
            0
        );

        write_line(&mut server, &json!({"ts":"2026-01-01", "type":"test"})).unwrap();
        assert_eq!(client.next_event().unwrap().unwrap().kind, "test");
    }

    #[test]
    fn scheduler_timeout_replies_with_error_and_releases_slot() {
        let (scheduler, requests) = scheduler_channel(1);
        let limits = Arc::new(ConnectionLimits {
            response_timeout: Duration::from_millis(40),
            ..limits()
        });
        let (mut client, worker) = connect(1, &scheduler, &limits);
        client.response_timeout = Some(Duration::from_secs(1));
        let err = client.call::<Value>("ls", json!({})).unwrap_err();
        let rpc_error = err.downcast_ref::<RpcError>().unwrap();
        assert_eq!(rpc_error.code, -32002);
        assert!(rpc_error
            .message
            .starts_with("vivarium daemon did not answer in time"));
        assert_eq!(client.stream.read(&mut [0]).unwrap(), 0);
        worker.unwrap().join().unwrap();
        assert!(limits.ordinary.acquire().is_some());

        let Message::Request { reply, .. } = requests.ordinary.try_recv().unwrap() else {
            panic!("expected the scheduler request");
        };
        assert!(reply.send(Ok(Reply::Value(json!([])))).is_err());
    }

    #[test]
    fn lifecycle_calls_wait_for_the_lifecycle_deadline() {
        let (scheduler, requests) = scheduler_channel(1);
        let limits = Arc::new(ConnectionLimits {
            response_timeout: Duration::from_millis(40),
            lifecycle_timeout: Duration::from_secs(5),
            ..limits()
        });
        let (mut client, worker) = connect(1, &scheduler, &limits);
        client.response_timeout = Some(Duration::from_millis(40));
        let answer = thread::spawn(move || {
            let Message::Request { method, reply, .. } = requests.ordinary.recv().unwrap() else {
                panic!("expected the scheduler request");
            };
            assert_eq!(method, "run");
            // Longer than the ordinary deadlines on both sides.
            thread::sleep(Duration::from_millis(200));
            reply.send(Ok(Reply::Value(json!({"id":"a1"})))).unwrap();
        });
        let value = client.call::<Value>("run", json!({})).unwrap();
        assert_eq!(value, json!({"id":"a1"}));
        answer.join().unwrap();
        drop(client);
        worker.unwrap().join().unwrap();
    }

    #[test]
    fn full_scheduler_queue_returns_busy() {
        let (scheduler, _requests) = scheduler_channel(0);
        let limits = Arc::new(limits());
        let (mut client, worker) = connect(1, &scheduler, &limits);
        client.response_timeout = Some(Duration::from_secs(1));
        assert_busy(&mut client, "gate.acquire");
        drop(client);
        worker.unwrap().join().unwrap();
    }

    #[test]
    fn stop_uses_reserved_ingress_when_non_stop_connections_and_queues_are_full() {
        let (scheduler, requests) = scheduler_channel(1);
        let limits = Arc::new(limits());
        let occupied = limits.ordinary.acquire().unwrap();
        let (reply, _waiting) = mpsc::channel();
        scheduler
            .ordinary
            .try_send(Message::Request {
                client: 0,
                method: "run".into(),
                params: json!({}),
                deadline: Instant::now() + Duration::from_secs(2),
                peer_pid: None,
                reply,
                fds: Vec::new(),
            })
            .unwrap();

        let (mut gate, gate_worker) = connect(1, &scheduler, &limits);
        assert_busy(&mut gate, "gate.acquire");
        drop(gate);
        gate_worker.unwrap().join().unwrap();

        let _overflow: Vec<_> = (0..MAX_OVERFLOW_CLIENTS)
            .map(|_| limits.overflow.acquire().unwrap())
            .collect();
        let _required: Vec<_> = (0..MAX_REQUIRED_CLIENTS)
            .map(|_| limits.required.acquire().unwrap())
            .collect();
        for id in 0..REQUIRED_QUEUE_CAPACITY {
            scheduler
                .required
                .try_send(Message::Disconnect(id as u64))
                .unwrap();
        }

        let (mut other, other_worker) = connect(2, &scheduler, &limits);
        assert_busy(&mut other, "run");
        drop(other);
        other_worker.unwrap().join().unwrap();

        let idle: Vec<_> = (0..MAX_CLASSIFYING_CLIENTS)
            .map(|id| connect(id as u64 + 4, &scheduler, &limits))
            .collect();
        assert_eq!(
            limits.classifying.active.load(Ordering::Relaxed),
            MAX_CLASSIFYING_CLIENTS
        );
        assert_eq!(limits.stop.active.load(Ordering::Relaxed), 0);

        let finish = thread::spawn(move || {
            let Message::Request {
                method,
                params,
                reply,
                ..
            } = requests.stop.recv_timeout(Duration::from_secs(3)).unwrap()
            else {
                panic!("expected a stop request");
            };
            assert_eq!(method, "stop");
            assert_eq!(params["id"], "a1");
            reply
                .send(Ok(Reply::Value(json!({"state": "Done"}))))
                .unwrap();
            assert!(requests.ordinary.try_recv().is_ok());
            assert!(requests.required.try_recv().is_ok());
        });
        let (mut client, stop_worker) = connect(3, &scheduler, &limits);
        let response = client.call::<Value>("stop", json!({"id":"a1"})).unwrap();
        assert_eq!(response["state"], "Done");
        finish.join().unwrap();
        drop(occupied);
        drop(client);
        stop_worker.unwrap().join().unwrap();
        for (client, worker) in idle {
            drop(client);
            worker.unwrap().join().unwrap();
        }
    }

    #[test]
    fn silent_peer_releases_ordinary_slot_after_first_request_deadline() {
        let (scheduler, scheduler_worker) = scheduler();
        let limits = Arc::new(ConnectionLimits {
            first_request_timeout: Duration::from_millis(250),
            ..limits()
        });
        let (mut idle, idle_worker) = connect(1, &scheduler, &limits);
        let (mut refused, worker) = connect(2, &scheduler, &limits);
        assert_eq!(
            refused
                .call::<Value>("ls", json!({}))
                .unwrap_err()
                .downcast_ref::<RpcError>()
                .unwrap()
                .code,
            -32000
        );
        worker.unwrap().join().unwrap();

        assert_eq!(idle.stream.read(&mut [0]).unwrap(), 0);
        idle_worker.unwrap().join().unwrap();
        let (mut client, worker) = connect(3, &scheduler, &limits);
        assert_eq!(client.call::<Value>("ls", json!({})).unwrap(), json!([]));
        drop(client);
        worker.unwrap().join().unwrap();
        drop(scheduler);
        scheduler_worker.join().unwrap();
    }

    #[test]
    fn partial_first_request_cannot_extend_the_deadline() {
        let (scheduler, scheduler_worker) = scheduler();
        let limits = Arc::new(ConnectionLimits {
            first_request_timeout: Duration::from_millis(250),
            ..limits()
        });
        let (mut client, worker) = connect(1, &scheduler, &limits);
        let mut writer = client.stream.try_clone().unwrap();
        let drip = thread::spawn(move || {
            for _ in 0..200 {
                if writer.write_all(b" ").is_err() {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
        match client.stream.read(&mut [0]) {
            Ok(0) => {}
            Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {}
            result => panic!("expected server to close the partial request: {result:?}"),
        }
        drip.join().unwrap();
        worker.unwrap().join().unwrap();
        drop(scheduler);
        scheduler_worker.join().unwrap();
    }

    #[test]
    fn ordinary_connection_expires_between_requests() {
        let (scheduler, scheduler_worker) = scheduler();
        let limits = Arc::new(ConnectionLimits {
            idle_timeout: Duration::from_millis(100),
            ..limits()
        });
        let (mut client, worker) = connect(1, &scheduler, &limits);
        assert_eq!(client.call::<Value>("ls", json!({})).unwrap(), json!([]));
        assert_eq!(client.stream.read(&mut [0]).unwrap(), 0);
        worker.unwrap().join().unwrap();
        drop(scheduler);
        scheduler_worker.join().unwrap();
    }

    #[test]
    fn long_lived_clients_have_a_separate_limit() {
        let (scheduler, scheduler_worker) = scheduler();
        let limits = Arc::new(limits());
        let (mut follower, follow_worker) = connect(1, &scheduler, &limits);
        assert_eq!(
            follower.call::<Value>("events.follow", json!({})).unwrap(),
            json!({"following":true})
        );
        let (mut client, worker) = connect(2, &scheduler, &limits);
        for method in ["events.follow", "attach"] {
            assert_eq!(
                client
                    .call::<Value>(method, json!({}))
                    .unwrap_err()
                    .downcast_ref::<RpcError>()
                    .unwrap()
                    .code,
                -32000
            );
        }
        assert_busy(&mut client, "gate.acquire");
        assert_eq!(client.call::<Value>("ls", json!({})).unwrap(), json!([]));
        drop(client);
        worker.unwrap().join().unwrap();
        drop(follower);
        follow_worker.unwrap().join().unwrap();

        let (mut follower, worker) = connect(3, &scheduler, &limits);
        assert!(follower.call::<Value>("events.follow", json!({})).is_ok());
        drop(follower);
        worker.unwrap().join().unwrap();
        drop(scheduler);
        scheduler_worker.join().unwrap();
    }

    #[test]
    fn rejects_request_at_the_size_limit_without_a_newline() {
        let (scheduler, scheduler_worker) = scheduler();
        let limits = Arc::new(limits());
        let (mut client, worker) = connect(1, &scheduler, &limits);
        // A newline counts toward the limit. A frame of exactly this size
        // succeeds when the last byte is the delimiter.
        let mut frame = br#"{"jsonrpc":"2.0","id":1,"method":"ls"}"#.to_vec();
        frame.resize(MAX_LINE as usize - 1, b' ');
        frame.push(b'\n');
        client.stream.write_all(&frame).unwrap();
        assert_eq!(client.read_response().unwrap()["result"], json!([]));

        client
            .stream
            .write_all(&vec![b' '; MAX_LINE as usize])
            .unwrap();
        let response = client.read_response().unwrap();
        assert_eq!(response["error"]["code"], -32700);
        assert_eq!(
            response["error"]["message"],
            "invalid JSON-RPC frame length"
        );
        assert_eq!(client.stream.read(&mut [0]).unwrap(), 0);
        worker.unwrap().join().unwrap();
        drop(scheduler);
        scheduler_worker.join().unwrap();
    }

    #[test]
    fn gate_stays_connected_while_waiting_and_holding_a_reservation() {
        let (scheduler, scheduler_worker) = scheduler();
        let limits = Arc::new(ConnectionLimits {
            idle_timeout: Duration::from_millis(50),
            ..limits()
        });
        let (mut gate, gate_worker) = connect(1, &scheduler, &limits);
        let response = gate.call::<Value>("gate.acquire", json!({})).unwrap();
        assert_eq!(response["status"], "waiting");
        thread::sleep(2 * limits.idle_timeout);
        let response = gate.call::<Value>("gate.poll", json!({})).unwrap();
        assert_eq!(response["status"], "granted");

        // Model the gated command inheriting the socket. The last reference,
        // rather than the launcher, determines when the daemon sees EOF.
        let inherited = gate.stream.try_clone().unwrap();
        drop(gate);
        thread::sleep(2 * limits.idle_timeout);
        let (mut other, worker) = connect(2, &scheduler, &limits);
        assert_busy(&mut other, "gate.acquire");
        drop(other);
        worker.unwrap().join().unwrap();

        let mut gate = Client::from_stream(inherited).unwrap();
        assert_eq!(
            gate.call::<Value>("gate.finish", json!({})).unwrap(),
            json!({"ok":true})
        );
        assert_eq!(gate.stream.read(&mut [0]).unwrap(), 0);
        gate_worker.unwrap().join().unwrap();
        drop(scheduler);
        scheduler_worker.join().unwrap();
    }
}
