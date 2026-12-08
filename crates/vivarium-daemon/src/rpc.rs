use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::mem::size_of;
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
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use vivarium_core::Event;

const MAX_LINE: u64 = 128 * 1024;
const MAX_CLIENTS: usize = 64;

#[derive(Debug, Clone, Deserialize, Serialize, thiserror::Error)]
#[error("{message}")]
pub struct RpcError {
    pub code: i32,
    pub message: String,
}

impl RpcError {
    pub(crate) fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn domain(message: impl Into<String>) -> Self {
        Self::new(-32000, message)
    }

    pub(crate) fn invalid() -> Self {
        Self::new(-32602, "Invalid params")
    }
}

#[derive(Debug)]
pub(crate) enum Reply {
    Value(Value),
    Attach(Box<Command>, PathBuf),
    Follow(i64),
}

pub(crate) type Scheduler = SyncSender<Message>;

pub(crate) enum Message {
    Request {
        client: u64,
        method: String,
        params: Value,
        reply: mpsc::Sender<Result<Reply, RpcError>>,
    },
    Events {
        after: i64,
        reply: mpsc::Sender<Result<Vec<(i64, Event)>>>,
    },
    Disconnect(u64),
}

fn read_line(reader: &mut impl BufRead, bytes: &mut Vec<u8>) -> io::Result<usize> {
    bytes.clear();
    let size = reader.take(MAX_LINE + 1).read_until(b'\n', bytes)?;
    if size as u64 > MAX_LINE || (size > 0 && !bytes.ends_with(b"\n")) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid JSON-RPC frame length",
        ));
    }
    Ok(size)
}

fn write_line(stream: &mut UnixStream, value: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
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
) -> Result<Reply, RpcError> {
    let (reply, wait) = mpsc::channel();
    scheduler
        .send(Message::Request {
            client,
            method: method.to_owned(),
            params,
            reply,
        })
        .map_err(|_| RpcError::new(-32603, "Scheduler unavailable"))?;
    wait.recv()
        .map_err(|_| RpcError::new(-32603, "Scheduler unavailable"))?
}

enum Response {
    Json(Value),
    Follow(Value, i64),
    Attach(Value, Box<Command>, PathBuf),
    None,
}

fn request(scheduler: &Scheduler, client: u64, request: Value, individual: bool) -> Response {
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
        call(scheduler, client, method, params)
    } else {
        Err(RpcError::invalid())
    };
    if notification {
        return Response::None;
    }
    match reply {
        Ok(Reply::Value(value)) => Response::Json(result(id, value)),
        Ok(Reply::Follow(after)) => Response::Follow(result(id, json!({"following":true})), after),
        Ok(Reply::Attach(command, tty)) => Response::Attach(id, command, tty),
        Err(problem) => Response::Json(error(id, problem)),
    }
}

struct ClientGuard<'a> {
    scheduler: &'a Scheduler,
    id: u64,
}

impl Drop for ClientGuard<'_> {
    fn drop(&mut self) {
        let _ = self.scheduler.send(Message::Disconnect(self.id));
    }
}

pub(crate) fn connection(mut stream: UnixStream, client: u64, scheduler: Scheduler) -> Result<()> {
    let _guard = ClientGuard {
        scheduler: &scheduler,
        id: client,
    };
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut bytes = Vec::new();
    while read_line(&mut reader, &mut bytes)? != 0 {
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Array(batch)) if !batch.is_empty() => {
                let replies: Vec<_> = batch
                    .into_iter()
                    .filter_map(|item| match request(&scheduler, client, item, false) {
                        Response::Json(value) => Some(value),
                        _ => None,
                    })
                    .collect();
                if !replies.is_empty() {
                    write_line(&mut stream, &replies)?;
                }
            }
            Ok(value) => match request(&scheduler, client, value, true) {
                Response::Json(value) => write_line(&mut stream, &value)?,
                Response::None => {}
                Response::Follow(ack, after) => {
                    write_line(&mut stream, &ack)?;
                    return follow(&mut stream, &scheduler, after);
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
    }
    Ok(())
}

fn follow(stream: &mut UnixStream, scheduler: &Scheduler, mut after: i64) -> Result<()> {
    while !peer_closed(stream, 0)? {
        let (reply, wait) = mpsc::channel();
        scheduler.send(Message::Events { after, reply })?;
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
    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN | libc::POLLRDHUP,
        revents: 0,
    };
    // SAFETY: fd points to one initialized pollfd, valid for this call.
    if unsafe { libc::poll(&mut fd, 1, timeout_ms) } < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    // Following and attaching dedicate a connection. Any further input ends the stream.
    Ok(fd.revents != 0)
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
        // SAFETY: lock is an open file descriptor and remains open for our lifetime.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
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
        let clients = Arc::new(AtomicUsize::new(0));
        for (index, connection) in self.listener.incoming().enumerate() {
            let stream = connection?;
            if !same_user(&stream) || clients.load(Ordering::Relaxed) >= MAX_CLIENTS {
                continue;
            }
            clients.fetch_add(1, Ordering::Relaxed);
            let clients_for_worker = Arc::clone(&clients);
            let scheduler = scheduler.clone();
            if std::thread::Builder::new()
                .name("vivarium-rpc".into())
                .spawn(move || {
                    let _ = self::connection(stream, index as u64, scheduler);
                    clients_for_worker.fetch_sub(1, Ordering::Relaxed);
                })
                .is_err()
            {
                clients.fetch_sub(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn same_user(stream: &UnixStream) -> bool {
    let mut peer = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: peer and length are initialized, writable, and sized for SO_PEERCRED.
    unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut peer as *mut libc::ucred).cast(),
            &mut length,
        ) == 0
            && peer.uid == libc::geteuid()
    }
}

pub struct Client {
    reader: BufReader<UnixStream>,
    stream: UnixStream,
    next_id: u64,
}

impl Client {
    pub fn connect(socket: &Path) -> Result<Self> {
        let stream = UnixStream::connect(socket).context("cannot connect to the vivarium daemon")?;
        Ok(Self {
            reader: BufReader::new(stream.try_clone()?),
            stream,
            next_id: 1,
        })
    }

    pub fn call<T: DeserializeOwned>(&mut self, method: &str, params: Value) -> Result<T> {
        let id = self.next_id;
        self.next_id += 1;
        write_line(
            &mut self.stream,
            &json!({"jsonrpc":"2.0","method":method,"params":params,"id":id}),
        )?;
        let mut line = Vec::new();
        if read_line(&mut self.reader, &mut line)? == 0 {
            bail!("connection to the vivarium daemon closed");
        }
        let response: Value = serde_json::from_slice(&line)?;
        if response.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || response.get("id").and_then(Value::as_u64) != Some(id)
        {
            bail!("invalid JSON-RPC response");
        }
        if let Some(error) = response.get("error") {
            return Err(serde_json::from_value::<RpcError>(error.clone())?.into());
        }
        let value = response.get("result").context("JSON-RPC response has no result")?;
        Ok(serde_json::from_value(value.clone())?)
    }

    pub fn next_event(&mut self) -> Result<Option<Event>> {
        let mut line = Vec::new();
        if read_line(&mut self.reader, &mut line)? == 0 {
            return Ok(None);
        }
        Ok(Some(serde_json::from_slice(&line)?))
    }

    pub fn raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }
}
