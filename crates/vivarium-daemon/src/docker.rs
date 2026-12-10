//! Observe Docker containers without applying limits or lifecycle operations.

use std::collections::{hash_map::DefaultHasher, BTreeMap, BTreeSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{ErrorKind, Read, Seek};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use vivarium_core::admission::Admission;
use vivarium_core::AgentId;
use vivarium_sys::procfs;

use crate::store::Store;

const DOCKER: &str = "docker";
const GATE_LABEL: &str = "vivarium.gate";
const AGENT_LABEL: &str = "vivarium.agent";
const DOCKER_UNAVAILABLE_WARNING: Duration = Duration::from_secs(10 * 60);
const RELEASED_RETENTION_SECS: i64 = 7 * 24 * 60 * 60;
const ENVIRONMENT: &[&str] = &[
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "DOCKER_CONFIG",
    "DOCKER_TLS",
    "DOCKER_TLS_VERIFY",
    "DOCKER_CERT_PATH",
];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Endpoint {
    flags: Vec<String>,
    env: BTreeMap<String, String>,
}

impl Endpoint {
    fn diagnostic_id(&self) -> String {
        let mut hash = DefaultHasher::new();
        self.hash(&mut hash);
        format!("{:016x}", hash.finish())
    }

    fn capture(flags: &[String], cwd: &Path) -> Self {
        let flags = endpoint_flags(flags, cwd);
        let env = ENVIRONMENT
            .iter()
            .filter_map(|&key| {
                let mut value = std::env::var(key).ok()?;
                if matches!(key, "DOCKER_CONFIG" | "DOCKER_CERT_PATH") && !value.is_empty() {
                    value = cwd.join(value).to_string_lossy().into_owned();
                }
                Some((key.into(), value))
            })
            .collect();
        let mut endpoint = Self { flags, env };
        if endpoint.context().is_none() && endpoint.host().is_none() {
            // Pin the selected context so a later `docker context use` cannot
            // direct a probe to a different Docker server.
            let context = endpoint
                .current_context()
                .unwrap_or_else(|| "default".into());
            endpoint.env.insert("DOCKER_CONTEXT".into(), context);
        }
        endpoint
    }

    fn flag(&self, prefix: &str) -> Option<&str> {
        self.flags
            .iter()
            .rev()
            .find_map(|arg| arg.strip_prefix(prefix))
    }

    fn env(&self, name: &str) -> Option<&str> {
        self.env
            .get(name)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    fn host(&self) -> Option<&str> {
        self.flag("--host=").or_else(|| self.env("DOCKER_HOST"))
    }

    fn context(&self) -> Option<&str> {
        if let Some(context) = self
            .flag("--context=")
            .filter(|context| !context.is_empty())
        {
            Some(context)
        } else if self.host().is_none() {
            self.env("DOCKER_CONTEXT")
        } else {
            None
        }
    }

    fn config_dir(&self) -> Option<PathBuf> {
        self.flag("--config=")
            .or_else(|| self.env("DOCKER_CONFIG"))
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".docker")))
    }

    fn current_context(&self) -> Option<String> {
        let config = read_context_json(&self.config_dir()?.join("config.json"))?;
        config["currentContext"]
            .as_str()
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    }

    fn named_context(&self) -> Option<String> {
        match self.context() {
            Some(context) => Some(context.to_owned()),
            None if self.host().is_none() => self.current_context(),
            None => None,
        }
        .filter(|context| context != "default")
    }

    // The host's cgroups can only provide evidence for a local Docker endpoint.
    fn uses_local_cgroups(&self) -> bool {
        self.context().map_or(true, |context| context == "default")
            && unix_socket(self.host()).is_some()
    }

    fn direct_socket(&self) -> Option<PathBuf> {
        if self.named_context().is_some() {
            return None;
        }
        canonical_unix_socket(self.host())
    }

    fn context_socket(&self, program: &Path) -> Option<PathBuf> {
        let context = self.named_context()?;
        let mut command = self.probe(program);
        command.args([
            "context",
            "inspect",
            "--format",
            "{{json .Endpoints.docker.Host}}",
            "--",
            &context,
        ]);
        let bytes = output(command).ok()?;
        let host: String = serde_json::from_slice(&bytes).ok()?;
        canonical_unix_socket(Some(&host))
    }

    fn probe(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        for name in ENVIRONMENT {
            command.env_remove(name);
        }
        command.args(&self.flags).envs(&self.env);
        command
    }
}

fn unix_socket(host: Option<&str>) -> Option<&Path> {
    match host {
        None | Some("unix://") => Some(Path::new("/var/run/docker.sock")),
        Some(host) => host.strip_prefix("unix://").map(Path::new),
    }
}

fn canonical_unix_socket(host: Option<&str>) -> Option<PathBuf> {
    let path = unix_socket(host).filter(|path| path.is_absolute())?;
    fs::canonicalize(path).ok()
}

// Pin an explicitly addressed direct socket to its canonical path. The
// recorded host may name the socket through a symlink that can later be
// retargeted at another daemon; the canonical path cannot. Endpoints
// without an explicit socket path keep their recorded form.
fn canonical_direct_endpoint(endpoint: &Endpoint) -> Endpoint {
    let Some(socket) = endpoint.direct_socket() else {
        return endpoint.clone();
    };
    let Some(host) = endpoint.host() else {
        return endpoint.clone();
    };
    if !host
        .strip_prefix("unix://")
        .is_some_and(|path| !path.is_empty())
    {
        return endpoint.clone();
    }
    // A canonical path that is not valid UTF-8 cannot be recorded in the
    // string endpoint; keep the recorded form rather than persisting a
    // lossy display path that names no socket.
    let Some(socket) = socket.to_str() else {
        return endpoint.clone();
    };
    let host = format!("unix://{socket}");
    let mut canonical = endpoint.clone();
    if canonical
        .flags
        .iter()
        .any(|flag| flag.starts_with("--host="))
    {
        for flag in &mut canonical.flags {
            if flag.starts_with("--host=") {
                *flag = format!("--host={host}");
            }
        }
    } else if canonical.env.contains_key("DOCKER_HOST") {
        canonical.env.insert("DOCKER_HOST".into(), host);
    } else {
        canonical.flags.push(format!("--host={host}"));
    }
    canonical
}

fn read_context_json(path: &Path) -> Option<serde_json::Value> {
    const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Selector {
    Run,
    Project {
        name: String,
        previously_running: BTreeSet<String>,
    },
    Start(Vec<String>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Discovery {
    endpoint: Endpoint,
    selector: Selector,
}

impl Discovery {
    /// Resolve the Compose project with the same globals, cwd and environment
    /// as the user command. Only the project name crosses the gate socket.
    pub fn from_command(program: &Path, argv: &[String], cwd: &Path) -> DiscoveryResult {
        let Some((flags, arguments)) = docker_arguments(argv) else {
            return DiscoveryResult::Other;
        };
        let endpoint = Endpoint::capture(flags, cwd);
        let selector = match arguments {
            [operation, args @ ..] if operation == "run" => {
                if help(args) {
                    return DiscoveryResult::Other;
                }
                Selector::Run
            }
            [operation, args @ ..] if operation == "start" => match start_targets(args) {
                Some(targets) => Selector::Start(targets),
                None => return DiscoveryResult::Untrackable,
            },
            [operation, args @ ..] if operation == "compose" => {
                let Some((globals, command)) = compose_arguments(args) else {
                    return DiscoveryResult::Untrackable;
                };
                if !matches!(
                    command.first().map(String::as_str),
                    Some("up" | "start" | "run")
                ) || help(&command[1..])
                {
                    return DiscoveryResult::Other;
                }
                // Reading a Compose file from stdin would consume the user's
                // input ahead of the actual Compose command.
                if globals
                    .iter()
                    .any(|flag| matches!(flag.as_str(), "-" | "--file=-" | "-f-"))
                {
                    return DiscoveryResult::Untrackable;
                }
                let mut probe = Command::new(program);
                probe
                    .args(flags)
                    .arg("compose")
                    .args(globals)
                    .args(["config", "--format", "json"])
                    .current_dir(cwd);
                if let Some(context) = endpoint.env.get("DOCKER_CONTEXT") {
                    probe.env("DOCKER_CONTEXT", context);
                }
                #[derive(Deserialize)]
                struct Project {
                    name: String,
                }
                let Ok(project) =
                    output(probe).and_then(|bytes| Ok(serde_json::from_slice::<Project>(&bytes)?))
                else {
                    return DiscoveryResult::Untrackable;
                };
                let Ok(containers) = scan(endpoint.probe(program)) else {
                    return DiscoveryResult::Untrackable;
                };
                let previously_running = containers
                    .into_iter()
                    .filter(|container| container.running && container.project == project.name)
                    .map(|container| container.id)
                    .collect();
                Selector::Project {
                    name: project.name,
                    previously_running,
                }
            }
            _ => return DiscoveryResult::Other,
        };
        DiscoveryResult::Ready(Self { endpoint, selector })
    }

    pub fn pin_context(&self, command: &mut Command) {
        if let Some(context) = self.endpoint.env.get("DOCKER_CONTEXT") {
            command.env("DOCKER_CONTEXT", context);
        }
    }

    pub(crate) fn matches(&self, argv: &[String], cwd: &Path) -> bool {
        let Some((flags, arguments)) = docker_arguments(argv) else {
            return false;
        };
        // Reparse the CLI's options to restrict daemon probes to Docker
        // endpoint flags. The CLI can resolve relative path-valued flags.
        self.endpoint.flags == endpoint_flags(flags, cwd)
            && self
                .endpoint
                .env
                .keys()
                .all(|key| ENVIRONMENT.contains(&key.as_str()))
            && match (&self.selector, arguments.first().map(String::as_str)) {
                (Selector::Run, Some("run")) => true,
                (Selector::Start(targets), Some("start")) => {
                    start_targets(&arguments[1..]).as_ref() == Some(targets)
                }
                (Selector::Project { name, .. }, Some("compose")) => {
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
                        && compose_arguments(&arguments[1..]).is_some_and(|(_, command)| {
                            matches!(
                                command.first().map(String::as_str),
                                Some("up" | "start" | "run")
                            )
                        })
                }
                _ => false,
            }
    }

    pub(crate) fn inject_label(
        &self,
        argv: &[String],
        key: &str,
        agent: Option<&AgentId>,
    ) -> Option<Injection> {
        let (_, arguments) = docker_arguments(argv)?;
        let command = match self.selector {
            Selector::Run => arguments,
            Selector::Project { .. } => {
                let (_, command) = compose_arguments(&arguments[1..])?;
                if command.first()?.as_str() != "run" {
                    return None;
                }
                command
            }
            Selector::Start(_) => return None,
        };
        let mut labels = vec![format!("{GATE_LABEL}={key}")];
        if let Some(agent) = agent {
            labels.push(format!("{AGENT_LABEL}={}", agent.0));
        }
        Some(Injection {
            index: argv.len() - command.len() + 1,
            labels,
        })
    }
}

pub enum DiscoveryResult {
    Other,
    Untrackable,
    Ready(Discovery),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Injection {
    pub index: usize,
    pub labels: Vec<String>,
}

fn help(args: &[String]) -> bool {
    args.first()
        .is_some_and(|arg| matches!(arg.as_str(), "-h" | "--help"))
}

const DOCKER_VALUES: &[&str] = &[
    "--config",
    "--context",
    "-c",
    "--host",
    "-H",
    "--tlscacert",
    "--tlscert",
    "--tlskey",
    "--log-level",
    "-l",
];
const DOCKER_SWITCHES: &[&str] = &["--debug", "-D", "--tls", "--tlsverify"];

fn docker_arguments(argv: &[String]) -> Option<(&[String], &[String])> {
    let (program, args) = argv.split_first()?;
    if Path::new(program).file_name()? != "docker" {
        return None;
    }
    let (flags, command) = leading_flags(args, DOCKER_VALUES, DOCKER_SWITCHES)?;
    let command = if command.first().is_some_and(|word| word == "container") {
        &command[1..]
    } else {
        command
    };
    Some((flags, command))
}

fn compose_arguments(args: &[String]) -> Option<(&[String], &[String])> {
    leading_flags(
        args,
        &[
            "--file",
            "-f",
            "--env-file",
            "--profile",
            "--project-directory",
            "--project-name",
            "-p",
            "--ansi",
            "--progress",
            "--parallel",
        ],
        &["--compatibility", "--all-resources", "--dry-run"],
    )
}

fn leading_flags<'a>(
    args: &'a [String],
    values: &[&str],
    switches: &[&str],
) -> Option<(&'a [String], &'a [String])> {
    let mut index = 0;
    while let Some(arg) = args.get(index).filter(|arg| arg.starts_with('-')) {
        let (name, value) = option(arg);
        index += 1;
        if values.contains(&name) {
            if value.is_none() {
                args.get(index)?;
                index += 1;
            }
        } else if !switches.contains(&name) {
            return None;
        }
    }
    Some(args.split_at(index))
}

fn option(arg: &str) -> (&str, Option<&str>) {
    if let Some((name, value)) = arg.split_once('=') {
        (name, Some(value))
    } else if arg.starts_with('-')
        && !arg.starts_with("--")
        && arg.len() > 2
        && arg.is_char_boundary(2)
    {
        (&arg[..2], Some(&arg[2..]))
    } else {
        (arg, None)
    }
}

fn endpoint_flags(flags: &[String], cwd: &Path) -> Vec<String> {
    let mut args = flags.iter();
    let mut normalized = Vec::new();
    while let Some(flag) = args.next() {
        let (name, value) = option(flag);
        if DOCKER_VALUES.contains(&name) {
            let Some(value) = value.or_else(|| args.next().map(String::as_str)) else {
                break;
            };
            if matches!(name, "--config" | "--tlscacert" | "--tlscert" | "--tlskey") {
                normalized.push(format!("{name}={}", cwd.join(value).display()));
            } else if !matches!(name, "--log-level" | "-l") {
                // Long spelling binds the value even when it begins with "-".
                let name = match name {
                    "-c" => "--context",
                    "-H" => "--host",
                    name => name,
                };
                normalized.push(format!("{name}={value}"));
            }
        } else if matches!(name, "--tls" | "--tlsverify") {
            normalized.push(flag.clone());
        }
    }
    normalized
}

fn start_targets(args: &[String]) -> Option<Vec<String>> {
    let (_, targets) = leading_flags(
        args,
        &["--detach-keys"],
        &["--attach", "-a", "--interactive", "-i", "-ai", "-ia"],
    )?;
    (!targets.is_empty() && targets.iter().all(|target| !target.starts_with('-')))
        .then(|| targets.to_vec())
}

fn output(mut command: Command) -> Result<Vec<u8>> {
    let mut file = tempfile::tempfile()?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                bail!("Docker query {status}");
            }
            break;
        }
        if started.elapsed() >= Duration::from_secs(3) {
            // Terminate only the read-only query process that we started.
            let _ = child.kill();
            let _ = child.wait();
            bail!("Docker query timed out");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    file.rewind()?;
    let mut bytes = Vec::new();
    const MAX_OUTPUT: usize = 16 * 1024 * 1024;
    file.take(MAX_OUTPUT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_OUTPUT {
        bail!("Docker query output exceeded the size limit");
    }
    Ok(bytes)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProcessIdentity {
    pid: u32,
    ticks: u64,
    boot_id: String,
}

impl ProcessIdentity {
    pub fn read(pid: u32) -> Option<Self> {
        let process = procfs::process(pid).ok()??;
        Some(Self {
            pid,
            ticks: process.start_ticks,
            boot_id: std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?,
        })
    }

    pub fn live(&self) -> bool {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .as_ref()
            == Some(&self.boot_id)
            && procfs::process(self.pid)
                .ok()
                .flatten()
                .is_some_and(|process| process.start_ticks == self.ticks && process.live())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Reservation {
    endpoint: Endpoint,
    bytes: u64,
    kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Kind {
    Pending {
        selector: Selector,
        launcher: Option<ProcessIdentity>,
        held: bool,
    },
    Container {
        running: bool,
        usage: Option<u64>,
        // Older SQLite records have neither field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cgroup: Option<ContainerCgroup>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        released_at: Option<i64>,
    },
}

impl Reservation {
    fn remaining(&self) -> Option<u64> {
        match self.kind {
            Kind::Pending { held: true, .. } => Some(self.bytes),
            Kind::Container {
                running: true,
                usage,
                released_at: None,
                ..
            } => Some(self.bytes.saturating_sub(usage.unwrap_or(0))),
            _ => None,
        }
    }
}

#[derive(Debug)]
struct Container {
    id: String,
    reservation: String,
    project: String,
    names: String,
    running: bool,
    started: bool,
    usage: Option<u64>,
}

impl Container {
    fn matches(&self, key: &str, selector: &Selector) -> bool {
        match selector {
            Selector::Run => self.reservation == key,
            Selector::Project {
                name,
                previously_running,
            } => {
                self.reservation == key
                    || (&self.project == name
                        && !previously_running.contains(&self.id)
                        && (self.running || self.started))
            }
            Selector::Start(targets) => targets.iter().any(|target| {
                self.id.starts_with(target)
                    || self
                        .names
                        .split(',')
                        .any(|name| name == target.trim_start_matches('/'))
            }),
        }
    }
}

fn scan(mut command: Command) -> Result<Vec<Container>> {
    command.args([
        "ps",
        "--all",
        "--no-trunc",
        "--format",
        r#"[{{json .ID}},{{json (.Label "vivarium.gate")}},{{json (.Label "com.docker.compose.project")}},{{json .Names}},{{json .State}}]"#,
    ]);
    let bytes = output(command)?;
    std::str::from_utf8(&bytes)?
        .lines()
        .map(|line| {
            let [id, reservation, project, names, state]: [String; 5] = serde_json::from_str(line)?;
            if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                bail!("invalid Docker container ID");
            }
            Ok(Container {
                id,
                reservation,
                project,
                names,
                running: matches!(state.as_str(), "running" | "paused" | "restarting"),
                started: false,
                usage: None,
            })
        })
        .collect()
}

fn docker_memory(text: &str) -> Option<u64> {
    let (used, _) = text.split_once('/')?;
    let used = used.trim();
    let index = used.find(|character: char| !character.is_ascii_digit() && character != '.')?;
    let (value, unit) = used.split_at(index);
    let multiplier: u64 = match unit {
        "B" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        "TiB" => 1 << 40,
        "PiB" => 1 << 50,
        _ => return None,
    };
    let bytes = value.parse::<f64>().ok()? * multiplier as f64;
    (bytes.is_finite() && bytes <= u64::MAX as f64).then_some(bytes as u64)
}

fn observe(endpoint: &Endpoint, tracked: &[(String, Reservation)]) -> Result<Vec<Container>> {
    let docker = Path::new(DOCKER);
    let mut events = endpoint.probe(docker);
    let now = chrono::Utc::now();
    let until = (now + chrono::Duration::milliseconds(200)).to_rfc3339();
    events.args([
        "events",
        "--since",
        "5s",
        "--until",
        &until,
        "--filter",
        "type=container",
        "--filter",
        "event=start",
        "--format",
        "{{.Actor.ID}}",
    ]);
    // A bounded event subscription augments the startup and periodic
    // inventory. Inventory is authoritative for the current state even when
    // events are unavailable or the server's bounded event buffer wraps.
    let starts = output(events)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default();
    let started: BTreeSet<_> = starts.lines().collect();
    let mut containers = scan(endpoint.probe(docker))?;
    for container in &mut containers {
        container.started = started.contains(container.id.as_str());
    }
    let ids: Vec<_> = containers
        .iter()
        .filter(|container| {
            container.running
                && tracked.iter().any(|(key, record)| match &record.kind {
                    Kind::Pending { selector, .. } => container.matches(key, selector),
                    Kind::Container { .. } => container_id(key) == container.id,
                })
        })
        .map(|container| &container.id)
        .collect();
    if ids.is_empty() {
        return Ok(containers);
    }
    let mut stats = endpoint.probe(docker);
    stats
        .args([
            "stats",
            "--no-stream",
            "--no-trunc",
            "--format",
            r#"[{{json .ID}},{{json .MemUsage}}]"#,
        ])
        .args(ids);
    let stats = output(stats)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default();
    let usage: BTreeMap<_, _> = stats
        .lines()
        .filter_map(|line| {
            let [id, memory]: [String; 2] = serde_json::from_str(line).ok()?;
            Some((id, docker_memory(&memory)?))
        })
        .collect();
    for container in &mut containers {
        container.usage = usage.get(&container.id).copied();
    }
    Ok(containers)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ContainerCgroup {
    path: PathBuf,
    parent_identity: (u64, u64),
    boot_id: String,
}

impl ContainerCgroup {
    fn observe(path: PathBuf) -> Option<Self> {
        let parent_identity = Self::parent_identity(&path)?;
        if !path.join("cgroup.events").is_file()
            || Self::parent_identity(&path) != Some(parent_identity)
        {
            return None;
        }
        Some(Self {
            path,
            parent_identity,
            boot_id: fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?,
        })
    }

    fn parent_identity(path: &Path) -> Option<(u64, u64)> {
        let metadata = fs::symlink_metadata(path.parent()?).ok()?;
        metadata
            .is_dir()
            .then_some((metadata.dev(), metadata.ino()))
    }

    fn still_present(&self) -> bool {
        fs::read_to_string("/proc/sys/kernel/random/boot_id").is_ok_and(|id| id == self.boot_id)
            && Self::parent_identity(&self.path) == Some(self.parent_identity)
            && fs::symlink_metadata(&self.path).is_ok_and(|metadata| metadata.is_dir())
    }

    fn verified_absent(&self) -> bool {
        // Losing or replacing the observed root does not prove its container exited.
        fs::read_to_string("/proc/sys/kernel/random/boot_id").is_ok_and(|id| id == self.boot_id)
            && Self::parent_identity(&self.path) == Some(self.parent_identity)
            && fs::symlink_metadata(&self.path)
                .is_err_and(|error| error.kind() == ErrorKind::NotFound)
            && Self::parent_identity(&self.path) == Some(self.parent_identity)
    }
}

enum CgroupProbe {
    Present(PathBuf),
    Absent,
    Unknown,
}

fn container_id(key: &str) -> &str {
    key.rsplit_once(':').map_or(key, |(_, id)| id)
}

fn probe_cgroup(root: &Path, id: &str) -> CgroupProbe {
    if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return CgroupProbe::Unknown;
    }
    let mut result = CgroupProbe::Absent;
    for path in [
        root.join("system.slice").join(format!("docker-{id}.scope")),
        root.join("docker").join(id),
    ] {
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => return CgroupProbe::Present(path),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            _ => result = CgroupProbe::Unknown,
        }
    }
    result
}

// An empty cgroup directory can outlive its container (for example after
// `docker rm`), so presence alone is not evidence that it still runs
// anything. Only `populated 1` in `cgroup.events` is; an unreadable or
// unpopulated file counts as not populated.
/// `Some(true)` populated, `Some(false)` readable-but-empty,
/// `None` unreadable (F9: unreadable evidence keeps holding, D7).
fn cgroup_populated(path: &Path) -> Option<bool> {
    let events = fs::read_to_string(path.join("cgroup.events")).ok()?;
    for line in events.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("populated") {
            return Some(fields.next() == Some("1"));
        }
    }
    Some(false)
}

fn released_expired(released_at: Option<i64>, now: i64) -> bool {
    released_at
        .is_some_and(|released_at| now.saturating_sub(released_at) >= RELEASED_RETENTION_SECS)
}

struct Scan {
    keys: Vec<String>,
    active_at_start: BTreeSet<String>,
    result: Result<Vec<Container>>,
}

struct Outage {
    started: Instant,
    since: chrono::DateTime<chrono::Utc>,
    warned: bool,
}

#[derive(Serialize)]
pub(crate) struct UnreachableEndpoint {
    endpoint: String,
    unreachable_since: String,
    kept_reservations: usize,
    kept_bytes: u64,
}

pub(crate) struct Tracker {
    reservations: BTreeMap<String, Reservation>,
    cgroup_root: PathBuf,
    context_sockets: BTreeMap<Endpoint, PathBuf>,
    connected: BTreeSet<String>,
    probes: BTreeMap<Endpoint, Receiver<(Option<PathBuf>, Scan)>>,
    unavailable: BTreeMap<Endpoint, Outage>,
    unmeasured: BTreeSet<Endpoint>,
}

fn socket_duplicates(
    reservations: &BTreeMap<String, Reservation>,
    context_sockets: &BTreeMap<Endpoint, PathBuf>,
) -> (Vec<String>, BTreeMap<String, Reservation>) {
    let mut paths = BTreeMap::new();
    let mut keys = BTreeMap::new();
    let mut remove = Vec::new();
    let mut upsert: BTreeMap<String, Reservation> = BTreeMap::new();
    for (key, record) in reservations {
        if !matches!(record.kind, Kind::Container { .. }) {
            continue;
        }
        let socket = paths
            .entry(&record.endpoint)
            .or_insert_with(|| socket_for(&record.endpoint, context_sockets));
        let Some(socket) = socket else {
            continue;
        };
        let original = *keys
            .entry((socket.clone(), container_id(key)))
            .or_insert(key);
        if original != key {
            let kept = upsert
                .entry(original.clone())
                .or_insert_with(|| reservations[original].clone());
            kept.bytes = kept.bytes.max(record.bytes);
            // A direct socket cannot be repointed like a named context, so
            // it owns the merged reservation regardless of key order. Pin
            // whichever direct endpoint owns it to the canonical socket
            // path: a symlink to the socket can later be retargeted.
            if kept.endpoint.direct_socket().is_some() {
                kept.endpoint = canonical_direct_endpoint(&kept.endpoint);
            } else if record.endpoint.direct_socket().is_some() {
                kept.endpoint = canonical_direct_endpoint(&record.endpoint);
            }
            if kept.remaining().is_none() && record.remaining().is_some() {
                kept.kind = record.kind.clone();
            }
            remove.push(key.clone());
        }
    }
    (remove, upsert)
}

fn socket_for(
    endpoint: &Endpoint,
    context_sockets: &BTreeMap<Endpoint, PathBuf>,
) -> Option<PathBuf> {
    context_sockets
        .get(endpoint)
        .cloned()
        .or_else(|| endpoint.direct_socket())
}

impl Tracker {
    pub fn recover(store: &mut Store, admission: &mut Admission) -> Result<Self> {
        let mut reservations = store.docker_reservations()?;
        for record in reservations.values_mut() {
            if let Kind::Container { usage, .. } = &mut record.kind {
                // Host usage is current, but this saved sample predates startup.
                *usage = None;
            }
        }
        // Rows recorded through a socket symlink keep that repointable
        // endpoint until a scan replaces it; pin them to the canonical
        // socket path while they still resolve to the owning daemon.
        let mut pinned = BTreeMap::new();
        for (key, record) in &mut reservations {
            if matches!(record.kind, Kind::Container { .. }) {
                let canonical = canonical_direct_endpoint(&record.endpoint);
                if canonical != record.endpoint {
                    record.endpoint = canonical;
                    pinned.insert(key.clone(), record.clone());
                }
            }
        }
        let (remove, duplicates) = socket_duplicates(&reservations, &BTreeMap::new());
        let mut upsert: BTreeMap<String, Reservation> = pinned
            .into_iter()
            .filter(|(key, _)| !remove.contains(key))
            .collect();
        upsert.extend(duplicates);
        store.update_docker(&remove, &upsert)?;
        for key in remove {
            reservations.remove(&key);
        }
        reservations.extend(upsert);
        for (key, record) in &reservations {
            if let Some(remaining) = record.remaining() {
                admission.set_external_reservation(key.clone(), remaining);
            }
        }
        Ok(Self {
            reservations,
            cgroup_root: PathBuf::from(vivarium_sys::cgroup::MOUNT),
            context_sockets: BTreeMap::new(),
            connected: BTreeSet::new(),
            probes: BTreeMap::new(),
            unavailable: BTreeMap::new(),
            unmeasured: BTreeSet::new(),
        })
    }

    pub fn unreachable_endpoints(&self) -> Vec<UnreachableEndpoint> {
        let mut kept = BTreeMap::<_, (usize, u64)>::new();
        for reservation in self.reservations.values() {
            if self.unavailable.contains_key(&reservation.endpoint) {
                if let Some(bytes) = reservation.remaining() {
                    let (count, sum) = kept.entry(&reservation.endpoint).or_default();
                    *count += 1;
                    *sum = sum.saturating_add(bytes);
                }
            }
        }
        self.unavailable
            .iter()
            .map(|(endpoint, outage)| {
                let (kept_reservations, kept_bytes) =
                    kept.get(endpoint).copied().unwrap_or_default();
                UnreachableEndpoint {
                    endpoint: endpoint.diagnostic_id(),
                    unreachable_since: outage.since.to_rfc3339(),
                    kept_reservations,
                    kept_bytes,
                }
            })
            .collect()
    }

    pub fn watch(
        &mut self,
        store: &mut Store,
        discovery: &Discovery,
        bytes: u64,
        launcher: Option<u32>,
    ) -> Result<String> {
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).map_err(|error| anyhow::anyhow!("{error}"))?;
        let key = format!("docker:pending:{}", u128::from_le_bytes(random));
        let record = Reservation {
            bytes,
            endpoint: discovery.endpoint.clone(),
            kind: Kind::Pending {
                selector: discovery.selector.clone(),
                launcher: launcher.and_then(ProcessIdentity::read),
                held: true,
            },
        };
        store.update_docker(&[], &BTreeMap::from([(key.clone(), record.clone())]))?;
        self.reservations.insert(key.clone(), record);
        self.connected.insert(key.clone());
        Ok(key)
    }

    pub fn handoff(&mut self, admission: &mut Admission, key: &str) {
        self.connected.remove(key);
        if let Some(record) = self.reservations.get_mut(key) {
            if let Kind::Pending { launcher, .. } = &mut record.kind {
                *launcher = None;
            }
            if let Some(remaining) = record.remaining() {
                admission.set_external_reservation(key.to_string(), remaining);
            }
        }
    }

    pub fn tick(&mut self, store: &mut Store, admission: &mut Admission) -> Result<()> {
        let finished: Vec<_> = self
            .probes
            .iter()
            .filter_map(|(endpoint, receiver)| match receiver.try_recv() {
                Ok(result) => Some((endpoint.clone(), Some(result))),
                Err(TryRecvError::Disconnected) => Some((endpoint.clone(), None)),
                Err(TryRecvError::Empty) => None,
            })
            .collect();
        for (endpoint, result) in finished {
            self.probes.remove(&endpoint);
            if let Some((socket, scan)) = result {
                self.reconcile_observation(store, admission, endpoint, socket, scan)?;
            }
        }
        let mut endpoints: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (key, record) in &self.reservations {
            if self.probes.contains_key(&record.endpoint) {
                continue;
            }
            endpoints
                .entry(record.endpoint.clone())
                .or_default()
                .push((key.clone(), record.clone()));
        }
        self.context_sockets.retain(|endpoint, _| {
            endpoints.contains_key(endpoint) || self.probes.contains_key(endpoint)
        });
        for (endpoint, records) in endpoints {
            let active_at_start = records.iter()
                .filter(|(key, record)| {
                    self.connected.contains(key)
                        || matches!(&record.kind, Kind::Pending { launcher: Some(launcher), .. } if launcher.live())
                })
                .map(|(key, _)| key.clone())
                .collect();
            let (send, receive) = mpsc::channel();
            let target = endpoint.clone();
            std::thread::Builder::new()
                .name("vivarium-docker".into())
                .spawn(move || {
                    let socket = target.context_socket(Path::new(DOCKER));
                    let result = observe(&target, &records);
                    let keys = records.into_iter().map(|(key, _)| key).collect();
                    let _ = send.send((
                        socket,
                        Scan {
                            keys,
                            active_at_start,
                            result,
                        },
                    ));
                })?;
            self.probes.insert(endpoint, receive);
        }
        Ok(())
    }

    fn reconcile_observation(
        &mut self,
        store: &mut Store,
        admission: &mut Admission,
        endpoint: Endpoint,
        socket: Option<PathBuf>,
        scan: Scan,
    ) -> Result<()> {
        if let Some(socket) = socket {
            if self.context_sockets.get(&endpoint) != Some(&socket) {
                self.context_sockets.insert(endpoint.clone(), socket);
                // Recover legacy aliases and any duplicate created while a
                // context's socket was unavailable to an earlier scan.
                let (remove, upsert) = socket_duplicates(&self.reservations, &self.context_sockets);
                self.update_reservations(store, admission, remove, upsert)
                    .inspect_err(|_| {
                        self.context_sockets.remove(&endpoint);
                    })?;
            }
        } else {
            self.context_sockets.remove(&endpoint);
        }
        self.reconcile(store, admission, endpoint, scan, Instant::now())
    }

    fn cgroup(&self, endpoint: &Endpoint, id: &str) -> CgroupProbe {
        // A named context is local when the socket it resolved to is a
        // local Unix socket. `context_sockets` only gains an entry from
        // `Endpoint::context_socket`, which canonicalizes a Unix socket
        // and yields nothing for remote (tcp/ssh) contexts, and
        // `socket_for` likewise only returns a direct Unix socket, so
        // either source proves the endpoint's daemon is on this host.
        // Remote endpoints get no local cgroup probing, as before.
        if endpoint.uses_local_cgroups() || socket_for(endpoint, &self.context_sockets).is_some() {
            probe_cgroup(&self.cgroup_root, id)
        } else {
            CgroupProbe::Unknown
        }
    }

    fn observed_container(
        &self,
        endpoint: &Endpoint,
        item: &Container,
        prior: Option<&Reservation>,
    ) -> Kind {
        let released_at = match prior.map(|record| &record.kind) {
            Some(Kind::Container { released_at, .. }) => *released_at,
            _ => None,
        };
        let cgroup = if item.running {
            match self.cgroup(endpoint, &item.id) {
                CgroupProbe::Present(path) => ContainerCgroup::observe(path),
                _ => None,
            }
        } else {
            None
        };
        Kind::Container {
            running: item.running,
            usage: item.usage,
            cgroup,
            released_at: released_at.filter(|_| !item.running),
        }
    }

    fn reconcile(
        &mut self,
        store: &mut Store,
        admission: &mut Admission,
        endpoint: Endpoint,
        scan: Scan,
        now: Instant,
    ) -> Result<()> {
        let Scan {
            keys,
            active_at_start,
            result,
        } = scan;
        let mut remove = Vec::new();
        let mut released = Vec::new();
        let wall_time = chrono::Utc::now().timestamp();
        let mut socket = None;
        let mut upsert: BTreeMap<String, Reservation> = BTreeMap::new();
        let listed = match result {
            Ok(listed) => {
                self.unavailable.remove(&endpoint);
                let missing_usage = listed.iter().any(|item| {
                    item.running
                        && item.usage.is_none()
                        && keys.iter().any(|key| {
                            self.reservations
                                .get(key)
                                .is_some_and(|record| match &record.kind {
                                    Kind::Pending { selector, .. } => item.matches(key, selector),
                                    Kind::Container { .. } => container_id(key) == item.id,
                                })
                        })
                });
                if missing_usage {
                    if self.unmeasured.insert(endpoint.clone()) {
                        eprintln!("vivarium: Docker memory usage is unavailable for a tracked container. Its configured reservation is used.");
                    }
                } else {
                    self.unmeasured.remove(&endpoint);
                }
                Some(listed)
            }
            Err(_) => {
                self.unavailable.entry(endpoint.clone()).or_insert_with(|| {
                    eprintln!("vivarium: Docker container discovery is unavailable for endpoint {}. Pending reservations remain held until Docker inventory can reconcile them.", endpoint.diagnostic_id());
                    Outage {
                        started: now,
                        since: chrono::Utc::now(),
                        warned: false,
                    }
                });
                None
            }
        };
        for key in keys {
            let Some(record) = self
                .reservations
                .get(&key)
                .filter(|r| r.endpoint == endpoint)
            else {
                continue;
            };
            match (&record.kind, &listed) {
                (
                    Kind::Pending {
                        selector,
                        launcher,
                        held,
                    },
                    Some(listed),
                ) => {
                    let still_active = self.connected.contains(&key)
                        || active_at_start.contains(&key)
                        || launcher.as_ref().is_some_and(ProcessIdentity::live);
                    let mut found = false;
                    for item in listed.iter().filter(|item| item.matches(&key, selector)) {
                        found = true;
                        let plain = format!("docker:{}", item.id);
                        let scoped = format!("docker:{}:{}", endpoint.diagnostic_id(), item.id);
                        let lookup =
                            |id: &str| upsert.get(id).or_else(|| self.reservations.get(id));
                        let socket = socket
                            .get_or_insert_with(|| socket_for(&endpoint, &self.context_sockets));
                        let same_endpoint = |row: &Reservation| {
                            row.endpoint == endpoint
                                || socket.as_ref().is_some_and(|socket| {
                                    socket_for(&row.endpoint, &self.context_sockets).as_ref()
                                        == Some(socket)
                                })
                        };
                        // Preserve scoped IDs even if the reservation that originally
                        // held the unscoped ID was removed.
                        let id = upsert
                            .iter()
                            .chain(&self.reservations)
                            .find(|(id, row)| container_id(id) == item.id && same_endpoint(row))
                            .map(|(id, _)| id.clone())
                            .unwrap_or_else(|| {
                                let candidate = if lookup(&plain).is_some() {
                                    scoped
                                } else {
                                    plain
                                };
                                // The candidate can belong to another server
                                // (for example a scoped key taken over by a
                                // direct socket while this context pointed
                                // elsewhere). Sharing it would merge two live
                                // containers into one reservation, so allocate
                                // a free key for this endpoint instead.
                                match lookup(&candidate) {
                                    Some(row) if !same_endpoint(row) => {
                                        let mut attempt = 1;
                                        loop {
                                            let free = format!(
                                                "docker:{}:{attempt}:{}",
                                                endpoint.diagnostic_id(),
                                                item.id
                                            );
                                            if lookup(&free).is_none() {
                                                break free;
                                            }
                                            attempt += 1;
                                        }
                                    }
                                    _ => candidate,
                                }
                            });
                        let prior = lookup(&id);
                        let bytes =
                            prior.map_or(record.bytes, |prior| prior.bytes.max(record.bytes));
                        // An alias can later point to a different server. Keep probing
                        // the endpoint that already owns the reservation, unless
                        // this scan reaches the same socket directly: a direct
                        // socket cannot be repointed, so it takes ownership.
                        // A direct owner is never replaced by another endpoint
                        // for the same socket, and is pinned to the canonical
                        // socket path so a symlink alias cannot later move it.
                        let owner = match prior.filter(|prior| same_endpoint(prior)) {
                            Some(prior) if prior.endpoint.direct_socket().is_some() => {
                                canonical_direct_endpoint(&prior.endpoint)
                            }
                            Some(_) if endpoint.direct_socket().is_some() => {
                                canonical_direct_endpoint(&endpoint)
                            }
                            Some(prior) => prior.endpoint.clone(),
                            None => canonical_direct_endpoint(&endpoint),
                        };
                        let kind = self.observed_container(&owner, item, prior);
                        upsert.insert(
                            id,
                            Reservation {
                                bytes,
                                endpoint: owner.clone(),
                                kind,
                            },
                        );
                    }
                    if !still_active {
                        remove.push(key);
                    } else if found && *held {
                        let mut row = record.clone();
                        if let Kind::Pending { held, .. } = &mut row.kind {
                            *held = false;
                        }
                        upsert.insert(key, row);
                    }
                }
                // A detached launcher can finish before the first successful inventory.
                (Kind::Pending { .. }, None) => {}
                (
                    Kind::Container {
                        cgroup,
                        released_at,
                        ..
                    },
                    Some(listed),
                ) => {
                    if upsert.contains_key(&key) {
                        continue;
                    }
                    match listed.iter().find(|item| container_id(&key) == item.id) {
                        Some(item)
                            if item.running || !released_expired(*released_at, wall_time) =>
                        {
                            let kind = self.observed_container(&endpoint, item, Some(record));
                            if kind != record.kind {
                                upsert.insert(
                                    key,
                                    Reservation {
                                        kind,
                                        ..record.clone()
                                    },
                                );
                            }
                        }
                        // A successful inventory that does not list the
                        // container may come from a different daemon than
                        // the one the row was recorded against (a retargeted
                        // socket symlink or repointed alias). A live local
                        // cgroup is host evidence the container still runs
                        // here, so keep reserving and refresh usage from it
                        // as in the unavailable-inventory arm. With no such
                        // evidence (remote daemon, or the cgroup is gone)
                        // fall through to removal, as before.
                        None => {
                            // Only a populated cgroup counts as live here:
                            // an empty directory can outlive `docker rm`
                            // and must not hold the reservation forever.
                            // This check is local to this keep decision;
                            // other probe uses are unchanged.
                            let mut candidates = Vec::new();
                            if let CgroupProbe::Present(path) =
                                self.cgroup(&endpoint, container_id(&key))
                            {
                                candidates.push(path);
                            }
                            if let Some(evidence) = cgroup.as_ref() {
                                if evidence.still_present() {
                                    candidates.push(evidence.path.clone());
                                }
                            }
                            // F9: unreadable events on an existing
                            // cgroup keep the reservation (only a
                            // readable empty cgroup releases it).
                            let live = candidates
                                .into_iter()
                                .find(|path| cgroup_populated(path) != Some(false));
                            if let Some(path) = live {
                                let usage: Option<u64> =
                                    fs::read_to_string(path.join("memory.current"))
                                        .ok()
                                        .and_then(|value| value.trim().parse().ok());
                                let kind = Kind::Container {
                                    running: true,
                                    usage,
                                    cgroup: ContainerCgroup::observe(path.clone()).or_else(|| {
                                        (*cgroup).clone().filter(|evidence| evidence.path == path)
                                    }),
                                    released_at: None,
                                };
                                if kind != record.kind {
                                    upsert.insert(
                                        key,
                                        Reservation {
                                            kind,
                                            ..record.clone()
                                        },
                                    );
                                }
                            } else {
                                remove.push(key);
                            }
                        }
                        _ => remove.push(key),
                    }
                }
                (
                    Kind::Container {
                        running,
                        cgroup,
                        released_at,
                        ..
                    },
                    None,
                ) => {
                    let kind = match self.cgroup(&endpoint, container_id(&key)) {
                        CgroupProbe::Present(path) => {
                            let usage = fs::read_to_string(path.join("memory.current"))
                                .ok()
                                .and_then(|value| value.trim().parse().ok());
                            Kind::Container {
                                running: true,
                                usage,
                                cgroup: ContainerCgroup::observe(path),
                                released_at: None,
                            }
                        }
                        _ if released_expired(*released_at, wall_time) => {
                            remove.push(key);
                            continue;
                        }
                        _ if released_at.is_some() => continue,
                        CgroupProbe::Absent
                            if cgroup
                                .as_ref()
                                .is_some_and(ContainerCgroup::verified_absent) =>
                        {
                            released.push(key.clone());
                            Kind::Container {
                                running: false,
                                usage: None,
                                cgroup: cgroup.clone(),
                                released_at: Some(wall_time),
                            }
                        }
                        // A stale Docker sample cannot offset a current reservation.
                        _ => Kind::Container {
                            running: *running,
                            usage: None,
                            cgroup: cgroup.clone(),
                            released_at: None,
                        },
                    };
                    if kind != record.kind {
                        upsert.insert(
                            key,
                            Reservation {
                                kind,
                                ..record.clone()
                            },
                        );
                    }
                }
            }
        }
        self.update_reservations(store, admission, remove, upsert)?;
        for key in released {
            eprintln!(
                "vivarium: releasing Docker reservation {key} because its observed cgroup is gone"
            );
        }
        if let Some(outage) = self.unavailable.get_mut(&endpoint) {
            if !outage.warned && now.duration_since(outage.started) >= DOCKER_UNAVAILABLE_WARNING {
                outage.warned = true;
                eprintln!("vivarium: Docker endpoint {} has been unreachable for 10 minutes. Check Docker discovery and retained reservations in the daemon doctor status.", endpoint.diagnostic_id());
            }
        }
        Ok(())
    }

    fn update_reservations(
        &mut self,
        store: &mut Store,
        admission: &mut Admission,
        remove: Vec<String>,
        upsert: BTreeMap<String, Reservation>,
    ) -> Result<()> {
        if remove.is_empty() && upsert.is_empty() {
            return Ok(());
        }
        store.update_docker(&remove, &upsert)?;
        for key in remove {
            self.reservations.remove(&key);
            admission.release_external(&key);
        }
        for (key, record) in upsert {
            if let Some(remaining) = record.remaining() {
                admission.set_external_reservation(key.clone(), remaining);
            } else {
                admission.release_external(&key);
            }
            self.reservations.insert(key, record);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vivarium_core::{
        admission::{Job, ReservationId},
        config::Config,
        gate::{BuildGate, GateKey},
        HostMemory, Metric, Priority,
    };

    fn endpoint() -> Endpoint {
        Endpoint {
            flags: Vec::new(),
            env: BTreeMap::new(),
        }
    }

    fn reservations(admission: &mut Admission) -> BTreeMap<String, u64> {
        let id = AgentId("probe".into());
        let host = HostMemory {
            total: 1000,
            available: 1000,
            swap_total: 0,
            swap_free: 0,
        };
        let memory = admission
            .submit(
                Job {
                    id: id.clone(),
                    priority: Priority::Background,
                    expected_peak_bytes: Some(1),
                },
                host,
            )
            .unwrap()
            .memory;
        admission.cancel(&id);
        admission.finish(&id);
        memory.external
    }

    fn fake_container(id: char, reservation: &str, project: &str) -> Container {
        Container {
            id: id.to_string().repeat(64),
            reservation: reservation.into(),
            project: project.into(),
            names: format!("{project}-service-1"),
            running: true,
            started: false,
            usage: None,
        }
    }

    #[test]
    fn admission_sums_starting_running_build_and_docker_reservations() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("db")).unwrap();
        store
            .update_docker(
                &[],
                &BTreeMap::from([(
                    "docker:container".into(),
                    Reservation {
                        bytes: 150,
                        endpoint: endpoint(),
                        kind: Kind::Container {
                            running: true,
                            usage: Some(60),
                            cgroup: None,
                            released_at: None,
                        },
                    },
                )]),
            )
            .unwrap();

        let config = Config::default();
        let mut admission = Admission::new(config.admission);
        let _tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        let host = HostMemory {
            total: 1000,
            available: 1000,
            swap_total: 0,
            swap_free: 0,
        };
        let job = |id: &str, estimate| Job {
            id: AgentId(id.into()),
            priority: Priority::Background,
            expected_peak_bytes: Some(estimate),
        };
        assert!(admission
            .submit(job("starting", 100), host)
            .unwrap()
            .admitted());
        admission
            .recover(job("running", 200), Metric::Value(50))
            .unwrap();
        let mut gate = BuildGate::new(&config.gate.build, 1);
        let build = GateKey::new(&["build".into()], dir.path());
        gate.recover(&mut admission, build.clone(), 250);
        assert!(gate.update_usage(&mut admission, &build, Metric::Value(70)));
        admission.set_lingering_build("lingering".into(), 250, Metric::Value(40));

        let decision = admission.submit(job("next", 331), host).unwrap();
        let memory = decision.memory;
        assert_eq!(
            memory
                .running
                .iter()
                .map(|row| (&row.id, row.u_bytes, row.remaining_bytes))
                .collect::<Vec<_>>(),
            [
                (&ReservationId::Agent(AgentId("running".into())), 50, 150),
                (&ReservationId::Agent(AgentId("starting".into())), 0, 100),
                (&ReservationId::Build(build), 70, 180),
                (&ReservationId::LingeringBuild("lingering".into()), 40, 0),
            ]
        );
        assert_eq!(memory.sum_bytes + memory.external_bytes, 580);
        assert_eq!(memory.external["docker:container"], 150);
        assert_eq!(memory.available_for_new_bytes, 270);
        assert!(!memory.fits());
    }

    #[test]
    fn docker_run_label_is_inserted_before_user_options_and_image() {
        let argv = [
            "/usr/bin/docker",
            "--context=custom",
            "container",
            "run",
            "--",
            "image",
            "--detach",
        ]
        .map(str::to_string);
        let cwd = Path::new("/test");
        let DiscoveryResult::Ready(discovery) =
            Discovery::from_command(Path::new(&argv[0]), &argv, cwd)
        else {
            panic!("missing Docker run discovery");
        };
        assert!(discovery.matches(&argv, cwd));
        let insertion = discovery
            .inject_label(&argv, "unique", Some(&AgentId("fixture".into())))
            .unwrap();
        assert_eq!(insertion.index, 4);
        assert_eq!(
            insertion.labels,
            ["vivarium.gate=unique", "vivarium.agent=fixture"]
        );
    }

    #[test]
    fn id_reservations_survive_restart_and_end_on_a_successful_stop_observation() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("db");
        let mut store = Store::open(&database).unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = directory.path().join("cgroups");
        let target = endpoint();
        let discovery = Discovery {
            endpoint: target.clone(),
            selector: Selector::Run,
        };
        let key = tracker.watch(&mut store, &discovery, 29, None).unwrap();
        tracker.handoff(&mut admission, &key);
        assert_eq!(
            reservations(&mut admission),
            BTreeMap::from([(key.clone(), 29)])
        );
        drop(tracker);
        drop(store);

        let mut store = Store::open(&database).unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = directory.path().join("cgroups");
        let mut container = fake_container('a', &key, "");
        container.usage = Some(12);
        let id = format!("docker:{}", container.id);
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target.clone(),
                Scan {
                    keys: vec![key],
                    active_at_start: BTreeSet::new(),
                    result: Ok(vec![container, fake_container('b', "unrelated-label", "")]),
                },
                Instant::now(),
            )
            .unwrap();
        assert_eq!(
            reservations(&mut admission),
            BTreeMap::from([(id.clone(), 17)])
        );
        assert_eq!(
            store
                .docker_reservations()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            [&id]
        );
        drop(tracker);

        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        assert_eq!(
            reservations(&mut admission),
            BTreeMap::from([(id.clone(), 29)])
        );
        tracker.cgroup_root = directory.path().join("cgroups");
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target.clone(),
                Scan {
                    keys: vec![id.clone()],
                    active_at_start: BTreeSet::new(),
                    result: Err(anyhow::anyhow!("Docker unavailable")),
                },
                Instant::now(),
            )
            .unwrap();
        assert_eq!(
            reservations(&mut admission),
            BTreeMap::from([(id.clone(), 29)])
        );
        let mut stopped = fake_container('a', "", "");
        stopped.running = false;
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target.clone(),
                Scan {
                    keys: vec![id.clone()],
                    active_at_start: BTreeSet::new(),
                    result: Ok(vec![stopped]),
                },
                Instant::now(),
            )
            .unwrap();
        assert!(reservations(&mut admission).is_empty());
        assert!(store.docker_reservations().unwrap().contains_key(&id));
        let mut restarted = fake_container('a', "", "");
        restarted.usage = Some(33);
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target.clone(),
                Scan {
                    keys: vec![id.clone()],
                    active_at_start: BTreeSet::new(),
                    result: Ok(vec![restarted]),
                },
                Instant::now(),
            )
            .unwrap();
        assert_eq!(reservations(&mut admission)[&id], 0);
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target,
                Scan {
                    keys: vec![id],
                    active_at_start: BTreeSet::new(),
                    result: Ok(Vec::new()),
                },
                Instant::now(),
            )
            .unwrap();
        assert!(reservations(&mut admission).is_empty());
        assert!(store.docker_reservations().unwrap().is_empty());
    }

    #[test]
    fn old_docker_rows_load_without_cgroup_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("db");
        drop(Store::open(&path).unwrap());
        let id = format!("docker:{}", "a".repeat(64));
        let legacy = serde_json::json!({
            "endpoint": endpoint(),
            "bytes": 60,
            "kind": {"Container": {"running": true, "usage": 10}}
        });
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "INSERT INTO docker_reservations (id, record) VALUES (?1, ?2)",
                rusqlite::params![id, legacy.to_string()],
            )
            .unwrap();
        let mut store = Store::open(&path).unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        assert_eq!(reservations(&mut admission)[&id], 60);
        assert!(matches!(
            tracker.reservations[&id].kind,
            Kind::Container {
                cgroup: None,
                released_at: None,
                ..
            }
        ));
    }

    #[test]
    fn unix_socket_and_context_aliases_share_a_reservation_and_recover_legacy_duplicates() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("docker.sock");
        let alias = directory.path().join("alias.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::os::unix::fs::symlink(&socket, &alias).unwrap();
        let host = |path: &Path| format!("unix://{}", path.display());
        let direct = Endpoint {
            flags: vec![format!("--host={}", host(&socket))],
            env: BTreeMap::new(),
        };
        let via_alias = Endpoint {
            flags: Vec::new(),
            env: BTreeMap::from([("DOCKER_HOST".into(), host(&alias))]),
        };
        let context = "vivarium-fixture";
        let config = directory.path().join("docker-config");
        fs::create_dir(&config).unwrap();
        let docker = directory.path().join("docker");
        fs::write(
            &docker,
            r#"#!/bin/sh
set -eu
config=${DOCKER_CONFIG-}
selected=${DOCKER_CONTEXT-}
case "$1" in --config=*) config=${1#*=}; shift;; esac
case "$1" in --context=*) selected=${1#*=}; shift;; esac
[ "$1" = context ]
[ "$2" = inspect ]
[ "$3" = --format ]
[ "$4" = '{{json .Endpoints.docker.Host}}' ]
[ "$5" = -- ]
[ -f "$config/config.json" ]
case "$6" in
    vivarium-fixture)
        [ "$selected" = "$6" ] || [ -z "$selected" ]
        cat "$config/host.json"
        ;;
    remote) printf '%s\n' '"ssh://fixture"' ;;
    *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            config.join("host.json"),
            serde_json::to_vec(&host(&alias)).unwrap(),
        )
        .unwrap();
        fs::write(
            config.join("config.json"),
            serde_json::json!({"currentContext": context}).to_string(),
        )
        .unwrap();
        let via_flag = Endpoint {
            flags: vec![
                format!("--config={}", config.display()),
                format!("--context={context}"),
            ],
            env: BTreeMap::from([("DOCKER_CONTEXT".into(), "missing".into())]),
        };
        let via_current = Endpoint {
            flags: Vec::new(),
            env: BTreeMap::from([("DOCKER_CONFIG".into(), config.to_str().unwrap().into())]),
        };
        let mut via_env = via_current.clone();
        via_env.env.insert("DOCKER_CONTEXT".into(), context.into());
        let mut unresolved = via_current.clone();
        unresolved
            .env
            .insert("DOCKER_CONTEXT".into(), "missing".into());
        assert_eq!(unresolved.context_socket(&docker), None);
        assert_eq!(unresolved.direct_socket(), None);
        let mut remote = via_current.clone();
        remote.env.insert("DOCKER_CONTEXT".into(), "remote".into());
        assert_eq!(remote.context_socket(&docker), None);
        assert_eq!(remote.direct_socket(), None);
        let socket = socket.canonicalize().unwrap();
        for endpoint in [&via_flag, &via_env, &via_current] {
            assert_eq!(endpoint.context_socket(&docker), Some(socket.clone()));
        }

        let mut store = Store::open(&directory.path().join("db")).unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = directory.path().join("cgroups");
        let id = format!("docker:{}", "a".repeat(64));
        for (endpoint, bytes) in [
            (direct.clone(), 40),
            (via_alias, 30),
            (via_flag, 30),
            (via_env, 30),
            (via_current.clone(), 30),
        ] {
            let discovery = Discovery {
                endpoint: endpoint.clone(),
                selector: Selector::Run,
            };
            let key = tracker.watch(&mut store, &discovery, bytes, None).unwrap();
            tracker.handoff(&mut admission, &key);
            let mut container = fake_container('a', &key, "");
            container.usage = Some(10);
            tracker
                .reconcile_observation(
                    &mut store,
                    &mut admission,
                    endpoint.clone(),
                    endpoint.context_socket(&docker),
                    Scan {
                        keys: vec![key],
                        active_at_start: BTreeSet::new(),
                        result: Ok(vec![container]),
                    },
                )
                .unwrap();
        }
        assert_eq!(
            reservations(&mut admission),
            BTreeMap::from([(id.clone(), 30)])
        );

        // Older versions could write separate rows for these two routes.
        let mut old_duplicate = store.docker_reservations().unwrap().remove(&id).unwrap();
        old_duplicate.endpoint = via_current.clone();
        old_duplicate.bytes = 55;
        let scoped = format!(
            "docker:{}:{}",
            via_current.diagnostic_id(),
            container_id(&id)
        );
        store
            .update_docker(&[], &BTreeMap::from([(scoped, old_duplicate)]))
            .unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        assert_eq!(reservations(&mut admission).len(), 2);
        tracker
            .reconcile_observation(
                &mut store,
                &mut admission,
                via_current.clone(),
                via_current.context_socket(&docker),
                Scan {
                    keys: vec![],
                    active_at_start: BTreeSet::new(),
                    result: Ok(vec![fake_container('a', "", "")]),
                },
            )
            .unwrap();
        assert_eq!(
            reservations(&mut admission)
                .into_values()
                .collect::<Vec<_>>(),
            [55]
        );
        assert_eq!(store.docker_reservations().unwrap().len(), 1);
    }

    #[test]
    fn repointed_context_cannot_release_a_direct_socket_reservation() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original.sock");
        let replacement = directory.path().join("replacement.sock");
        let _original_socket = std::os::unix::net::UnixListener::bind(&original).unwrap();
        let _replacement_socket = std::os::unix::net::UnixListener::bind(&replacement).unwrap();
        let original = original.canonicalize().unwrap();
        let replacement = replacement.canonicalize().unwrap();
        let direct = Endpoint {
            flags: vec![format!("--host=unix://{}", original.display())],
            env: BTreeMap::new(),
        };
        let context = Endpoint {
            flags: vec!["--context=fixture".into()],
            env: BTreeMap::new(),
        };
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = directory.path().join("cgroups");

        let id = format!("docker:{}", "a".repeat(64));
        for (endpoint, socket, bytes) in [
            (direct.clone(), None, 40),
            (context.clone(), Some(original), 60),
        ] {
            let discovery = Discovery {
                endpoint: endpoint.clone(),
                selector: Selector::Run,
            };
            let key = tracker.watch(&mut store, &discovery, bytes, None).unwrap();
            tracker.handoff(&mut admission, &key);
            let item = fake_container('a', &key, "");
            tracker
                .reconcile_observation(
                    &mut store,
                    &mut admission,
                    endpoint,
                    socket,
                    Scan {
                        keys: vec![key],
                        active_at_start: BTreeSet::new(),
                        result: Ok(vec![item]),
                    },
                )
                .unwrap();
        }
        assert_eq!(
            reservations(&mut admission),
            BTreeMap::from([(id.clone(), 60)])
        );

        for (endpoint, socket, items, expected) in [
            (context, Some(replacement), vec![], Some(60)),
            (
                direct.clone(),
                None,
                vec![fake_container('a', "", "")],
                Some(60),
            ),
            (direct.clone(), None, vec![], None),
        ] {
            tracker
                .reconcile_observation(
                    &mut store,
                    &mut admission,
                    endpoint,
                    socket,
                    Scan {
                        keys: vec![id.clone()],
                        active_at_start: BTreeSet::new(),
                        result: Ok(items),
                    },
                )
                .unwrap();
            assert_eq!(reservations(&mut admission).get(&id).copied(), expected);
            assert_eq!(
                store
                    .docker_reservations()
                    .unwrap()
                    .get(&id)
                    .map(|row| row.endpoint.clone()),
                expected.map(|_| direct.clone())
            );
        }
    }

    #[test]
    fn direct_socket_endpoint_wins_deduplication_in_either_key_order() {
        for scoped_first in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let original = directory.path().join("original.sock");
            let replacement = directory.path().join("replacement.sock");
            let _original_socket = std::os::unix::net::UnixListener::bind(&original).unwrap();
            let _replacement_socket = std::os::unix::net::UnixListener::bind(&replacement).unwrap();
            let original = original.canonicalize().unwrap();
            let replacement = replacement.canonicalize().unwrap();
            let direct = Endpoint {
                flags: vec![format!("--host=unix://{}", original.display())],
                env: BTreeMap::new(),
            };
            let container_id = if scoped_first {
                "a".repeat(64)
            } else {
                "0".repeat(64)
            };
            let plain = format!("docker:{container_id}");
            // The scoped key sorts by the endpoint diagnostic ID, so pick a
            // context name whose ID puts it on the required side of `plain`.
            let mut attempt = 0;
            let context = loop {
                let candidate = Endpoint {
                    flags: vec![format!("--context=fixture-{attempt}")],
                    env: BTreeMap::new(),
                };
                attempt += 1;
                let scoped = format!("docker:{}:{container_id}", candidate.diagnostic_id());
                if (scoped < plain) == scoped_first {
                    break candidate;
                }
                assert!(
                    attempt < 128,
                    "no context diagnostic ID with the required order"
                );
            };
            let scoped = format!("docker:{}:{container_id}", context.diagnostic_id());
            assert_eq!(scoped < plain, scoped_first);

            let mut store = Store::open(&directory.path().join("db")).unwrap();
            let container = || Kind::Container {
                running: true,
                usage: None,
                cgroup: None,
                released_at: None,
            };
            store
                .update_docker(
                    &[],
                    &BTreeMap::from([
                        (
                            plain.clone(),
                            Reservation {
                                endpoint: direct.clone(),
                                bytes: 40,
                                kind: container(),
                            },
                        ),
                        (
                            scoped.clone(),
                            Reservation {
                                endpoint: context.clone(),
                                bytes: 60,
                                kind: container(),
                            },
                        ),
                    ]),
                )
                .unwrap();
            let mut admission = Admission::new(Config::default().admission);
            let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
            assert_eq!(reservations(&mut admission).len(), 2);

            tracker
                .reconcile_observation(
                    &mut store,
                    &mut admission,
                    context.clone(),
                    Some(original.clone()),
                    Scan {
                        keys: vec![],
                        active_at_start: BTreeSet::new(),
                        result: Ok(vec![]),
                    },
                )
                .unwrap();
            let rows = store.docker_reservations().unwrap();
            assert_eq!(rows.len(), 1);
            let survivor = rows.keys().next().unwrap().clone();
            assert_eq!(rows[&survivor].bytes, 60);
            assert_eq!(
                reservations(&mut admission)
                    .into_values()
                    .collect::<Vec<_>>(),
                [60]
            );

            // Repointing the context to another server with an empty
            // inventory must not release the surviving reservation.
            tracker
                .reconcile_observation(
                    &mut store,
                    &mut admission,
                    context.clone(),
                    Some(replacement),
                    Scan {
                        keys: vec![survivor.clone()],
                        active_at_start: BTreeSet::new(),
                        result: Ok(vec![]),
                    },
                )
                .unwrap();
            let rows = store.docker_reservations().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[&survivor].endpoint, direct);
            assert_eq!(
                reservations(&mut admission)
                    .into_values()
                    .collect::<Vec<_>>(),
                [60]
            );
        }
    }

    #[test]
    fn direct_socket_scan_takes_ownership_of_context_row_for_the_same_socket() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original.sock");
        let _original_socket = std::os::unix::net::UnixListener::bind(&original).unwrap();
        let original = original.canonicalize().unwrap();
        let direct = Endpoint {
            flags: vec![format!("--host=unix://{}", original.display())],
            env: BTreeMap::new(),
        };
        let context = Endpoint {
            flags: vec!["--context=fixture".into()],
            env: BTreeMap::new(),
        };
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = directory.path().join("cgroups");

        // A row owned by the named context, which resolves to `original`.
        let discovery = Discovery {
            endpoint: context.clone(),
            selector: Selector::Run,
        };
        let context_key = tracker.watch(&mut store, &discovery, 50, None).unwrap();
        tracker.handoff(&mut admission, &context_key);
        let item = fake_container('a', &context_key, "");
        tracker
            .reconcile_observation(
                &mut store,
                &mut admission,
                context.clone(),
                Some(original.clone()),
                Scan {
                    keys: vec![context_key],
                    active_at_start: BTreeSet::new(),
                    result: Ok(vec![item]),
                },
            )
            .unwrap();
        let id = format!("docker:{}", "a".repeat(64));
        assert_eq!(tracker.reservations[&id].endpoint, context);

        let group = tracker
            .cgroup_root
            .join("system.slice")
            .join(format!("docker-{}.scope", "a".repeat(64)));
        fs::create_dir_all(&group).unwrap();
        fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();

        // The same container observed by a direct-socket scan of that socket.
        let discovery = Discovery {
            endpoint: direct.clone(),
            selector: Selector::Run,
        };
        let direct_key = tracker.watch(&mut store, &discovery, 40, None).unwrap();
        tracker.handoff(&mut admission, &direct_key);
        let mut item = fake_container('a', &direct_key, "");
        item.usage = Some(10);
        tracker
            .reconcile_observation(
                &mut store,
                &mut admission,
                direct.clone(),
                None,
                Scan {
                    keys: vec![direct_key],
                    active_at_start: BTreeSet::new(),
                    result: Ok(vec![item]),
                },
            )
            .unwrap();

        let row = &tracker.reservations[&id];
        assert_eq!(row.endpoint, direct);
        assert!(
            matches!(&row.kind, Kind::Container { cgroup: Some(evidence), .. } if evidence.path == group)
        );
        assert_eq!(store.docker_reservations().unwrap()[&id].endpoint, direct);
        assert_eq!(reservations(&mut admission), BTreeMap::from([(id, 40)]));
    }

    #[test]
    fn direct_owner_stays_on_canonical_socket_when_scanned_via_symlink() {
        let directory = tempfile::tempdir().unwrap();
        let real_dir = directory.path().join("real");
        fs::create_dir(&real_dir).unwrap();
        let socket_a = real_dir.join("docker.sock");
        let _listener_a = std::os::unix::net::UnixListener::bind(&socket_a).unwrap();
        let canonical_a = socket_a.canonicalize().unwrap();
        let socket_b = directory.path().join("other.sock");
        let _listener_b = std::os::unix::net::UnixListener::bind(&socket_b).unwrap();
        let current = directory.path().join("current.sock");
        std::os::unix::fs::symlink(&socket_a, &current).unwrap();
        let real = Endpoint {
            flags: vec![format!("--host=unix://{}", canonical_a.display())],
            env: BTreeMap::new(),
        };
        let via_symlink = Endpoint {
            flags: vec![format!("--host=unix://{}", current.display())],
            env: BTreeMap::new(),
        };
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = directory.path().join("cgroups");
        let id = format!("docker:{}", "a".repeat(64));

        let discovery = Discovery {
            endpoint: real.clone(),
            selector: Selector::Run,
        };
        let key = tracker.watch(&mut store, &discovery, 40, None).unwrap();
        tracker.handoff(&mut admission, &key);
        let mut item = fake_container('a', &key, "");
        item.usage = Some(10);
        tracker
            .reconcile_observation(
                &mut store,
                &mut admission,
                real.clone(),
                None,
                Scan {
                    keys: vec![key],
                    active_at_start: BTreeSet::new(),
                    result: Ok(vec![item]),
                },
            )
            .unwrap();
        assert_eq!(store.docker_reservations().unwrap()[&id].endpoint, real);

        // The same daemon reached through a symlink must not replace the
        // stable direct owner with the repointable symlink endpoint.
        let discovery = Discovery {
            endpoint: via_symlink.clone(),
            selector: Selector::Run,
        };
        let key = tracker.watch(&mut store, &discovery, 50, None).unwrap();
        tracker.handoff(&mut admission, &key);
        let mut item = fake_container('a', &key, "");
        item.usage = Some(10);
        tracker
            .reconcile_observation(
                &mut store,
                &mut admission,
                via_symlink.clone(),
                None,
                Scan {
                    keys: vec![key],
                    active_at_start: BTreeSet::new(),
                    result: Ok(vec![item]),
                },
            )
            .unwrap();
        assert_eq!(
            reservations(&mut admission),
            BTreeMap::from([(id.clone(), 40)])
        );

        // Retargeting the symlink at a second daemon with an empty
        // inventory must not delete the reservation owned by the first.
        fs::remove_file(&current).unwrap();
        std::os::unix::fs::symlink(&socket_b, &current).unwrap();
        tracker
            .reconcile_observation(
                &mut store,
                &mut admission,
                via_symlink,
                None,
                Scan {
                    keys: vec![id.clone()],
                    active_at_start: BTreeSet::new(),
                    result: Ok(Vec::new()),
                },
            )
            .unwrap();
        assert_eq!(
            reservations(&mut admission),
            BTreeMap::from([(id.clone(), 40)])
        );
        assert_eq!(store.docker_reservations().unwrap()[&id].endpoint, real);
    }

    #[test]
    fn socket_duplicate_direct_upgrade_pins_the_canonical_socket() {
        let directory = tempfile::tempdir().unwrap();
        let socket_a = directory.path().join("docker.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket_a).unwrap();
        let canonical_a = socket_a.canonicalize().unwrap();
        let current = directory.path().join("current.sock");
        std::os::unix::fs::symlink(&socket_a, &current).unwrap();
        let real = Endpoint {
            flags: vec![format!("--host=unix://{}", canonical_a.display())],
            env: BTreeMap::new(),
        };
        let via_symlink = Endpoint {
            flags: vec![format!("--host=unix://{}", current.display())],
            env: BTreeMap::new(),
        };
        let cid = "f".repeat(64);
        let plain = format!("docker:{cid}");
        let mut attempt = 0;
        let context = loop {
            let candidate = Endpoint {
                flags: vec![format!("--context=fixture-{attempt}")],
                env: BTreeMap::new(),
            };
            attempt += 1;
            let scoped = format!("docker:{}:{cid}", candidate.diagnostic_id());
            if scoped < plain {
                break candidate;
            }
            assert!(attempt < 128, "no context diagnostic ID sorts first");
        };
        let scoped = format!("docker:{}:{cid}", context.diagnostic_id());
        assert!(scoped < plain);
        let container = || Kind::Container {
            running: true,
            usage: None,
            cgroup: None,
            released_at: None,
        };
        let rows = BTreeMap::from([
            (
                scoped.clone(),
                Reservation {
                    endpoint: context.clone(),
                    bytes: 40,
                    kind: container(),
                },
            ),
            (
                plain.clone(),
                Reservation {
                    endpoint: via_symlink,
                    bytes: 60,
                    kind: container(),
                },
            ),
        ]);
        let context_sockets = BTreeMap::from([(context, canonical_a)]);
        let (remove, upsert) = socket_duplicates(&rows, &context_sockets);
        assert_eq!(remove, vec![plain]);
        assert_eq!(upsert.len(), 1);
        assert_eq!(upsert[&scoped].bytes, 60);
        assert_eq!(upsert[&scoped].endpoint, real);
    }

    #[test]
    fn repointed_context_does_not_reuse_a_scoped_key_owned_by_another_socket() {
        let directory = tempfile::tempdir().unwrap();
        let socket_a = directory.path().join("a.sock");
        let _listener_a = std::os::unix::net::UnixListener::bind(&socket_a).unwrap();
        let socket_b = directory.path().join("b.sock");
        let _listener_b = std::os::unix::net::UnixListener::bind(&socket_b).unwrap();
        let canonical_a = socket_a.canonicalize().unwrap();
        let canonical_b = socket_b.canonicalize().unwrap();
        let direct_a = Endpoint {
            flags: vec![format!("--host=unix://{}", canonical_a.display())],
            env: BTreeMap::new(),
        };
        let context_c = Endpoint {
            flags: vec!["--context=fixture".into()],
            env: BTreeMap::new(),
        };
        let remote = Endpoint {
            flags: vec!["--host=tcp://192.0.2.1:2376".into()],
            env: BTreeMap::new(),
        };
        let cid = "a".repeat(64);
        let plain = format!("docker:{cid}");
        let scoped = format!("docker:{}:{cid}", context_c.diagnostic_id());
        let container = || Kind::Container {
            running: true,
            usage: None,
            cgroup: None,
            released_at: None,
        };
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        store
            .update_docker(
                &[],
                &BTreeMap::from([
                    (
                        plain,
                        Reservation {
                            endpoint: remote,
                            bytes: 11,
                            kind: container(),
                        },
                    ),
                    (
                        scoped.clone(),
                        Reservation {
                            endpoint: direct_a.clone(),
                            bytes: 70,
                            kind: container(),
                        },
                    ),
                ]),
            )
            .unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = directory.path().join("cgroups");
        assert_eq!(reservations(&mut admission).len(), 2);

        // Context C now resolves to daemon B, which holds a container with
        // the same full ID. Its scoped key belongs to direct socket A, so
        // the B container needs a new key and its own reservation.
        let discovery = Discovery {
            endpoint: context_c.clone(),
            selector: Selector::Run,
        };
        let key = tracker.watch(&mut store, &discovery, 33, None).unwrap();
        tracker.handoff(&mut admission, &key);
        let item = fake_container('a', &key, "");
        tracker
            .reconcile_observation(
                &mut store,
                &mut admission,
                context_c.clone(),
                Some(canonical_b),
                Scan {
                    keys: vec![key],
                    active_at_start: BTreeSet::new(),
                    result: Ok(vec![item]),
                },
            )
            .unwrap();

        let rows = store.docker_reservations().unwrap();
        assert_eq!(rows[&scoped].endpoint, direct_a);
        assert_eq!(rows[&scoped].bytes, 70);
        let moved: Vec<_> = rows
            .iter()
            .filter(|(_, row)| row.endpoint == context_c)
            .collect();
        assert_eq!(moved.len(), 1);
        assert_eq!(container_id(moved[0].0), cid.as_str());
        assert_eq!(moved[0].1.bytes, 33);
        assert_eq!(
            reservations(&mut admission).get(moved[0].0).copied(),
            Some(33)
        );
        assert_eq!(reservations(&mut admission)[&scoped], 70);
    }

    #[test]
    fn releases_are_scoped_to_the_endpoint_and_expire() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = directory.path().join("cgroups");
        let local = endpoint();
        let remote = Endpoint {
            flags: vec!["--host=tcp://192.0.2.1:2376".into()],
            env: BTreeMap::new(),
        };
        let id = "a".repeat(64);
        let group = tracker.cgroup_root.join("docker").join(&id);
        fs::create_dir_all(&group).unwrap();
        fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();
        let local_key = format!("docker:{id}");
        let remote_key = format!("docker:{}:{id}", remote.diagnostic_id());
        for target in [&local, &remote] {
            let discovery = Discovery {
                endpoint: target.clone(),
                selector: Selector::Run,
            };
            let key = tracker.watch(&mut store, &discovery, 24, None).unwrap();
            tracker.handoff(&mut admission, &key);
            tracker
                .reconcile(
                    &mut store,
                    &mut admission,
                    target.clone(),
                    Scan {
                        keys: vec![key.clone()],
                        active_at_start: BTreeSet::new(),
                        result: Ok(vec![fake_container('a', &key, "")]),
                    },
                    Instant::now(),
                )
                .unwrap();
        }
        assert_eq!(reservations(&mut admission).len(), 2);
        fs::remove_dir_all(group).unwrap();
        for (target, key) in [(&local, &local_key), (&remote, &remote_key)] {
            tracker
                .reconcile(
                    &mut store,
                    &mut admission,
                    target.clone(),
                    Scan {
                        keys: vec![key.clone()],
                        active_at_start: BTreeSet::new(),
                        result: Err(anyhow::anyhow!("Docker unavailable")),
                    },
                    Instant::now(),
                )
                .unwrap();
        }
        assert_eq!(
            reservations(&mut admission),
            BTreeMap::from([(remote_key, 24)])
        );
        let mut expired = tracker.reservations[&local_key].clone();
        let Kind::Container { released_at, .. } = &mut expired.kind else {
            panic!("expected container")
        };
        assert!(released_at.is_some());
        *released_at = Some(chrono::Utc::now().timestamp() - RELEASED_RETENTION_SECS);
        store
            .update_docker(&[], &BTreeMap::from([(local_key.clone(), expired)]))
            .unwrap();
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = directory.path().join("cgroups");
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                local,
                Scan {
                    keys: vec![local_key.clone()],
                    active_at_start: BTreeSet::new(),
                    result: Err(anyhow::anyhow!("Docker unavailable")),
                },
                Instant::now(),
            )
            .unwrap();
        assert!(!store
            .docker_reservations()
            .unwrap()
            .contains_key(&local_key));
    }

    #[test]
    fn reads_the_used_side_of_the_docker_memory_stat() {
        assert_eq!(docker_memory("0B / 7.572GiB"), Some(0));
        assert_eq!(docker_memory("2.5MiB / 64MiB"), Some(2_621_440));
        assert_eq!(docker_memory("-- / --"), None);
    }

    #[test]
    fn docker_outage_uses_cgroup_memory_and_releases_only_verified_absence() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = directory.path().join("cgroups");
        let target = endpoint();
        let discovery = Discovery {
            endpoint: target.clone(),
            selector: Selector::Run,
        };
        let key = tracker.watch(&mut store, &discovery, 59, None).unwrap();
        tracker.handoff(&mut admission, &key);

        let start = Instant::now();
        let mut container = fake_container('a', &key, "");
        let id = format!("docker:{}", container.id);
        let group = tracker
            .cgroup_root
            .join("system.slice")
            .join(format!("docker-{}.scope", container.id));
        container.usage = Some(10);
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target.clone(),
                Scan {
                    keys: vec![key.clone()],
                    active_at_start: BTreeSet::new(),
                    result: Ok(vec![container]),
                },
                start,
            )
            .unwrap();
        assert_eq!(reservations(&mut admission)[&id], 49);
        assert!(matches!(
            tracker.reservations[&id].kind,
            Kind::Container { cgroup: None, .. }
        ));
        fs::create_dir_all(&group).unwrap();
        fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();
        fs::write(group.join("memory.current"), "17\n").unwrap();

        let unavailable = || Scan {
            keys: vec![id.clone()],
            active_at_start: BTreeSet::new(),
            result: Err(anyhow::anyhow!("Docker unavailable")),
        };
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target.clone(),
                unavailable(),
                start,
            )
            .unwrap();
        assert_eq!(reservations(&mut admission)[&id], 42);
        let status = &tracker.unreachable_endpoints()[0];
        assert_eq!((status.kept_reservations, status.kept_bytes), (1, 42));

        fs::remove_file(group.join("memory.current")).unwrap();
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target.clone(),
                unavailable(),
                start + Duration::from_secs(1),
            )
            .unwrap();
        assert_eq!(reservations(&mut admission)[&id], 59);

        // A cgroup in the other supported layout is still evidence of the workload.
        fs::remove_dir_all(&group).unwrap();
        let moved = tracker.cgroup_root.join("docker").join("a".repeat(64));
        fs::create_dir_all(&moved).unwrap();
        fs::write(moved.join("cgroup.events"), "populated 1\n").unwrap();
        fs::write(moved.join("memory.current"), "20\n").unwrap();
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target.clone(),
                unavailable(),
                start + Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(reservations(&mut admission)[&id], 39);

        let root = tracker.cgroup_root.clone();
        drop(tracker);
        drop(store);
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = root.clone();
        assert!(matches!(
            &tracker.reservations[&id].kind,
            Kind::Container { cgroup: Some(evidence), .. } if evidence.path == moved
        ));
        fs::remove_dir_all(moved).unwrap();
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target.clone(),
                unavailable(),
                start + Duration::from_secs(3),
            )
            .unwrap();
        assert!(reservations(&mut admission).is_empty());
        assert!(matches!(
            store.docker_reservations().unwrap()[&id].kind,
            Kind::Container {
                released_at: Some(_),
                ..
            }
        ));
        assert_eq!(tracker.unreachable_endpoints()[0].kept_reservations, 0);
        drop(tracker);
        drop(store);
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = root;
        assert!(reservations(&mut admission).is_empty());

        fs::create_dir(&group).unwrap();
        fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();
        fs::write(group.join("memory.current"), "20\n").unwrap();
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target.clone(),
                unavailable(),
                start + Duration::from_secs(4),
            )
            .unwrap();
        assert_eq!(reservations(&mut admission)[&id], 39);
        fs::remove_dir_all(&group).unwrap();
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target.clone(),
                unavailable(),
                start + Duration::from_secs(5),
            )
            .unwrap();
        assert!(reservations(&mut admission).is_empty());

        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target,
                Scan {
                    keys: vec![id.clone()],
                    active_at_start: BTreeSet::new(),
                    result: Ok(vec![fake_container('a', &key, "")]),
                },
                start + Duration::from_secs(6),
            )
            .unwrap();
        assert_eq!(reservations(&mut admission)[&id], 59);
        assert!(store.docker_reservations().unwrap().contains_key(&id));
        assert!(tracker.unreachable_endpoints().is_empty());
    }

    #[test]
    fn docker_outage_keeps_unverifiable_reservations_and_warns_after_ten_minutes() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = directory.path().join("cgroups");
        let target = endpoint();
        let discovery = Discovery {
            endpoint: target.clone(),
            selector: Selector::Run,
        };
        let key = tracker.watch(&mut store, &discovery, 59, None).unwrap();
        tracker.handoff(&mut admission, &key);
        let connected = tracker.watch(&mut store, &discovery, 11, None).unwrap();
        let launcher = tracker.watch(&mut store, &discovery, 13, None).unwrap();
        tracker.connected.remove(&launcher);
        let remote = fake_container('a', &key, "");
        let local = fake_container('b', &key, "");
        let remote_id = format!("docker:{}", remote.id);
        let local_id = format!("docker:{}", local.id);
        let docker_root = tracker.cgroup_root.join("docker");
        let local_group = docker_root.join(&local.id);
        fs::create_dir_all(&local_group).unwrap();
        fs::write(local_group.join("cgroup.events"), "populated 1\n").unwrap();
        let start = Instant::now();
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target.clone(),
                Scan {
                    keys: vec![key],
                    active_at_start: BTreeSet::new(),
                    result: Ok(vec![remote, local]),
                },
                start,
            )
            .unwrap();
        assert!(matches!(
            tracker.reservations[&remote_id].kind,
            Kind::Container { cgroup: None, .. }
        ));
        assert!(matches!(
            tracker.reservations[&local_id].kind,
            Kind::Container {
                cgroup: Some(_),
                ..
            }
        ));
        // A replacement root offers no evidence about the previous root.
        fs::rename(&docker_root, docker_root.with_extension("prior")).unwrap();
        fs::create_dir(&docker_root).unwrap();
        for (elapsed, warned) in [
            (Duration::ZERO, false),
            (DOCKER_UNAVAILABLE_WARNING - Duration::from_secs(1), false),
            (DOCKER_UNAVAILABLE_WARNING, true),
            (Duration::from_secs(86_400), true),
        ] {
            tracker
                .reconcile(
                    &mut store,
                    &mut admission,
                    target.clone(),
                    Scan {
                        keys: vec![
                            local_id.clone(),
                            remote_id.clone(),
                            connected.clone(),
                            launcher.clone(),
                        ],
                        active_at_start: BTreeSet::from([launcher.clone()]),
                        result: Err(anyhow::anyhow!("Docker unavailable")),
                    },
                    start + elapsed,
                )
                .unwrap();
            assert_eq!(tracker.unavailable[&target].warned, warned);
        }
        assert_eq!(
            reservations(&mut admission),
            BTreeMap::from([(remote_id, 59), (local_id, 59)])
        );
        let status = &tracker.unreachable_endpoints()[0];
        assert_eq!((status.kept_reservations, status.kept_bytes), (4, 142));
        assert!(chrono::DateTime::parse_from_rfc3339(&status.unreachable_since).is_ok());
        assert_eq!(store.docker_reservations().unwrap().len(), 4);
    }

    #[test]
    fn missing_docker_keeps_provisional_memory_until_inventory() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = directory.path().join("cgroups");
        let target = endpoint();
        let discovery = Discovery {
            endpoint: target.clone(),
            selector: Selector::Project {
                name: "fixture".into(),
                previously_running: BTreeSet::from(["d".repeat(64)]),
            },
        };
        let key = tracker.watch(&mut store, &discovery, 59, None).unwrap();
        tracker.handoff(&mut admission, &key);
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target.clone(),
                Scan {
                    keys: vec![key.clone()],
                    active_at_start: BTreeSet::new(),
                    result: Err(anyhow::anyhow!("Docker unavailable")),
                },
                Instant::now(),
            )
            .unwrap();
        assert_eq!(
            reservations(&mut admission),
            BTreeMap::from([(key.clone(), 59)])
        );
        let unmatched = tracker.watch(&mut store, &discovery, 17, None).unwrap();
        tracker.handoff(&mut admission, &unmatched);
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target.clone(),
                Scan {
                    keys: vec![unmatched.clone()],
                    active_at_start: BTreeSet::new(),
                    result: Ok(vec![fake_container('c', "", "other")]),
                },
                Instant::now(),
            )
            .unwrap();
        assert_eq!(
            reservations(&mut admission),
            BTreeMap::from([(key.clone(), 59)])
        );
        assert!(!store
            .docker_reservations()
            .unwrap()
            .contains_key(&unmatched));
        let first = fake_container('a', "", "fixture");
        let second = fake_container('b', "", "fixture");
        let expected = BTreeMap::from([
            (format!("docker:{}", first.id), 59),
            (format!("docker:{}", second.id), 59),
        ]);
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target.clone(),
                Scan {
                    keys: vec![key],
                    active_at_start: BTreeSet::new(),
                    result: Ok(vec![
                        first,
                        second,
                        fake_container('c', "", "other"),
                        fake_container('d', "", "fixture"),
                    ]),
                },
                Instant::now(),
            )
            .unwrap();
        assert_eq!(reservations(&mut admission), expected);
        let key = tracker.watch(&mut store, &discovery, 39, None).unwrap();
        tracker.handoff(&mut admission, &key);
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                target,
                Scan {
                    keys: vec![key],
                    active_at_start: BTreeSet::new(),
                    result: Ok(vec![
                        fake_container('a', "", "fixture"),
                        fake_container('b', "", "fixture"),
                    ]),
                },
                Instant::now(),
            )
            .unwrap();
        assert_eq!(reservations(&mut admission), expected);
    }

    #[test]
    fn missing_from_successful_inventory_keeps_row_while_local_cgroup_live() {
        let directory = tempfile::tempdir().unwrap();
        let socket_a = directory.path().join("a.sock");
        let _listener_a = std::os::unix::net::UnixListener::bind(&socket_a).unwrap();
        let socket_b = directory.path().join("b.sock");
        let _listener_b = std::os::unix::net::UnixListener::bind(&socket_b).unwrap();
        let alias = directory.path().join("alias.sock");
        std::os::unix::fs::symlink(&socket_a, &alias).unwrap();
        let via_alias = Endpoint {
            flags: vec![format!("--host=unix://{}", alias.display())],
            env: BTreeMap::new(),
        };
        let cid = "a".repeat(64);
        let id = format!("docker:{cid}");
        let cgroup_root = directory.path().join("cgroups");
        let group = cgroup_root
            .join("system.slice")
            .join(format!("docker-{cid}.scope"));
        fs::create_dir_all(&group).unwrap();
        fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();
        fs::write(group.join("memory.current"), "17\n").unwrap();
        let recorded = ContainerCgroup::observe(group.clone()).unwrap();
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        store
            .update_docker(
                &[],
                &BTreeMap::from([(
                    id.clone(),
                    Reservation {
                        bytes: 50,
                        endpoint: via_alias.clone(),
                        kind: Kind::Container {
                            running: true,
                            usage: Some(10),
                            cgroup: Some(recorded),
                            released_at: None,
                        },
                    },
                )]),
            )
            .unwrap();
        // While Vivarium was stopped the alias was retargeted at a second
        // daemon, so recovery pins the row to that second daemon's socket.
        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&socket_b, &alias).unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = cgroup_root;
        let pinned = tracker.reservations[&id].endpoint.clone();
        assert_ne!(pinned, via_alias);
        assert_eq!(
            reservations(&mut admission),
            BTreeMap::from([(id.clone(), 50)])
        );

        // The second daemon's successful inventory is empty, but the
        // container's local cgroup is still live: keep reserving, with
        // usage refreshed from the cgroup like the outage arm does.
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                pinned.clone(),
                Scan {
                    keys: vec![id.clone()],
                    active_at_start: BTreeSet::new(),
                    result: Ok(Vec::new()),
                },
                Instant::now(),
            )
            .unwrap();
        assert_eq!(
            reservations(&mut admission),
            BTreeMap::from([(id.clone(), 33)])
        );
        assert!(matches!(
            store.docker_reservations().unwrap()[&id].kind,
            Kind::Container {
                running: true,
                usage: Some(17),
                cgroup: Some(_),
                released_at: None,
            }
        ));

        // Once the cgroup disappears the row must not be kept forever.
        fs::remove_dir_all(&group).unwrap();
        tracker
            .reconcile(
                &mut store,
                &mut admission,
                pinned,
                Scan {
                    keys: vec![id.clone()],
                    active_at_start: BTreeSet::new(),
                    result: Ok(Vec::new()),
                },
                Instant::now(),
            )
            .unwrap();
        assert!(reservations(&mut admission).is_empty());
        assert!(store.docker_reservations().unwrap().is_empty());
    }

    #[test]
    fn missing_from_successful_inventory_removes_row_when_cgroup_absent() {
        let directory = tempfile::tempdir().unwrap();
        let socket_a = directory.path().join("a.sock");
        let _listener_a = std::os::unix::net::UnixListener::bind(&socket_a).unwrap();
        let socket_b = directory.path().join("b.sock");
        let _listener_b = std::os::unix::net::UnixListener::bind(&socket_b).unwrap();
        let alias = directory.path().join("alias.sock");
        std::os::unix::fs::symlink(&socket_a, &alias).unwrap();
        let via_alias = Endpoint {
            flags: vec![format!("--host=unix://{}", alias.display())],
            env: BTreeMap::new(),
        };
        let cid = "a".repeat(64);
        let id = format!("docker:{cid}");
        let cgroup_root = directory.path().join("cgroups");
        let group = cgroup_root
            .join("system.slice")
            .join(format!("docker-{cid}.scope"));
        fs::create_dir_all(&group).unwrap();
        fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();
        let recorded = ContainerCgroup::observe(group.clone()).unwrap();
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        store
            .update_docker(
                &[],
                &BTreeMap::from([(
                    id.clone(),
                    Reservation {
                        bytes: 50,
                        endpoint: via_alias.clone(),
                        kind: Kind::Container {
                            running: true,
                            usage: Some(10),
                            cgroup: Some(recorded),
                            released_at: None,
                        },
                    },
                )]),
            )
            .unwrap();
        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&socket_b, &alias).unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = cgroup_root;
        let pinned = tracker.reservations[&id].endpoint.clone();
        assert_ne!(pinned, via_alias);
        // The container really exited: its cgroup is gone.
        fs::remove_dir_all(&group).unwrap();

        tracker
            .reconcile(
                &mut store,
                &mut admission,
                pinned,
                Scan {
                    keys: vec![id.clone()],
                    active_at_start: BTreeSet::new(),
                    result: Ok(Vec::new()),
                },
                Instant::now(),
            )
            .unwrap();
        assert!(reservations(&mut admission).is_empty());
        assert!(store.docker_reservations().unwrap().is_empty());
    }

    struct ObservedFixture {
        store: Store,
        admission: Admission,
        tracker: Tracker,
        id: String,
        row_endpoint: Endpoint,
        group: PathBuf,
        socket_b: PathBuf,
        _listeners: Vec<std::os::unix::net::UnixListener>,
        _directory: tempfile::TempDir,
    }

    impl ObservedFixture {
        fn empty_inventory(&mut self, repointed_socket: Option<PathBuf>) {
            self.tracker
                .reconcile_observation(
                    &mut self.store,
                    &mut self.admission,
                    self.row_endpoint.clone(),
                    repointed_socket,
                    Scan {
                        keys: vec![self.id.clone()],
                        active_at_start: BTreeSet::new(),
                        result: Ok(Vec::new()),
                    },
                )
                .unwrap();
        }
    }

    // A container with a fake local cgroup, first observed running through
    // the endpoint built by `make_endpoint`. `initial_socket` is the socket
    // the observation resolves that endpoint to, as the probe thread would
    // report it for a named context.
    fn observed_fixture(
        populated: &str,
        make_endpoint: impl Fn(&Path) -> Endpoint,
        initial_socket: impl Fn(&Path) -> Option<PathBuf>,
    ) -> ObservedFixture {
        let directory = tempfile::tempdir().unwrap();
        let socket_a = directory.path().join("a.sock");
        let listener_a = std::os::unix::net::UnixListener::bind(&socket_a).unwrap();
        let socket_b_path = directory.path().join("b.sock");
        let listener_b = std::os::unix::net::UnixListener::bind(&socket_b_path).unwrap();
        let socket_b = socket_b_path.canonicalize().unwrap();
        let endpoint = make_endpoint(&socket_a);
        let cid = "a".repeat(64);
        let cgroup_root = directory.path().join("cgroups");
        let group = cgroup_root
            .join("system.slice")
            .join(format!("docker-{cid}.scope"));
        fs::create_dir_all(&group).unwrap();
        fs::write(
            group.join("cgroup.events"),
            format!("populated {populated}\n"),
        )
        .unwrap();
        fs::write(group.join("memory.current"), "17\n").unwrap();
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        let mut admission = Admission::new(Config::default().admission);
        let mut tracker = Tracker::recover(&mut store, &mut admission).unwrap();
        tracker.cgroup_root = cgroup_root;
        let discovery = Discovery {
            endpoint: endpoint.clone(),
            selector: Selector::Run,
        };
        let pending = tracker.watch(&mut store, &discovery, 50, None).unwrap();
        tracker.handoff(&mut admission, &pending);
        let container = fake_container('a', &pending, "");
        tracker
            .reconcile_observation(
                &mut store,
                &mut admission,
                endpoint,
                initial_socket(&socket_a),
                Scan {
                    keys: vec![pending],
                    active_at_start: BTreeSet::new(),
                    result: Ok(vec![container]),
                },
            )
            .unwrap();
        let id = format!("docker:{cid}");
        let row_endpoint = tracker.reservations[&id].endpoint.clone();
        ObservedFixture {
            store,
            admission,
            tracker,
            id,
            row_endpoint,
            group,
            socket_b,
            _listeners: vec![listener_a, listener_b],
            _directory: directory,
        }
    }

    #[test]
    fn missing_from_successful_inventory_keeps_named_context_row_while_local_cgroup_populated() {
        let mut fixture = observed_fixture(
            "1",
            |_| Endpoint {
                flags: vec!["--context=fixture".into()],
                env: BTreeMap::new(),
            },
            |socket| Some(socket.canonicalize().unwrap()),
        );
        // The container runs on a daemon reached through a named context
        // that resolves to a local socket, so its first observation must
        // capture the host cgroup as evidence.
        let rows = fixture.store.docker_reservations().unwrap();
        assert!(matches!(
            &rows[&fixture.id].kind,
            Kind::Container { cgroup: Some(evidence), .. } if evidence.path == fixture.group
        ));
        drop(rows);
        assert_eq!(
            reservations(&mut fixture.admission),
            BTreeMap::from([(fixture.id.clone(), 50)])
        );

        // The context is repointed at a second local daemon whose
        // successful inventory is empty, but the container's local cgroup
        // is still populated: keep reserving, refreshing usage from it.
        fixture.empty_inventory(Some(fixture.socket_b.clone()));
        assert_eq!(
            reservations(&mut fixture.admission),
            BTreeMap::from([(fixture.id.clone(), 33)])
        );
        let rows = fixture.store.docker_reservations().unwrap();
        assert!(matches!(
            &rows[&fixture.id].kind,
            Kind::Container {
                running: true,
                usage: Some(17),
                cgroup: Some(_),
                released_at: None,
            }
        ));
    }

    #[test]
    fn missing_from_successful_inventory_removes_named_context_row_when_cgroup_unpopulated() {
        let mut fixture = observed_fixture(
            "0",
            |_| Endpoint {
                flags: vec!["--context=fixture".into()],
                env: BTreeMap::new(),
            },
            |socket| Some(socket.canonicalize().unwrap()),
        );
        let rows = fixture.store.docker_reservations().unwrap();
        assert!(matches!(
            &rows[&fixture.id].kind,
            Kind::Container { cgroup: Some(evidence), .. } if evidence.path == fixture.group
        ));
        drop(rows);
        assert_eq!(
            reservations(&mut fixture.admission),
            BTreeMap::from([(fixture.id.clone(), 50)])
        );

        // As above, but the leftover cgroup directory is empty
        // (`populated 0`, as after `docker rm`): it is no evidence of a
        // live container, so the row must not be kept indefinitely.
        fixture.empty_inventory(Some(fixture.socket_b.clone()));
        assert!(reservations(&mut fixture.admission).is_empty());
        assert!(fixture.store.docker_reservations().unwrap().is_empty());
    }

    #[test]
    fn missing_from_successful_inventory_keeps_row_while_cgroup_events_unreadable() {
        // F9: unreadable cgroup.events is not end evidence — the
        // reservation keeps holding (only readable-empty releases).
        use std::os::unix::fs::PermissionsExt;
        let mut fixture = observed_fixture(
            "1",
            |_| Endpoint {
                flags: vec!["--context=fixture".into()],
                env: BTreeMap::new(),
            },
            |socket| Some(socket.canonicalize().unwrap()),
        );
        let events = fixture.group.join("cgroup.events");
        std::fs::set_permissions(&events, std::fs::Permissions::from_mode(0o000)).unwrap();
        fixture.empty_inventory(Some(fixture.socket_b.clone()));
        assert!(
            reservations(&mut fixture.admission).contains_key(&fixture.id),
            "unreadable populated evidence must keep the reservation"
        );
        std::fs::set_permissions(&events, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn missing_from_successful_inventory_removes_direct_row_when_cgroup_unpopulated() {
        let mut fixture = observed_fixture(
            "0",
            |socket| Endpoint {
                flags: vec![format!(
                    "--host=unix://{}",
                    socket.canonicalize().unwrap().display()
                )],
                env: BTreeMap::new(),
            },
            |_| None,
        );
        let rows = fixture.store.docker_reservations().unwrap();
        assert!(matches!(
            &rows[&fixture.id].kind,
            Kind::Container { cgroup: Some(evidence), .. } if evidence.path == fixture.group
        ));
        drop(rows);
        assert_eq!(
            reservations(&mut fixture.admission),
            BTreeMap::from([(fixture.id.clone(), 50)])
        );

        // A direct socket cannot be repointed, so this empty inventory is
        // the owning daemon's; the unpopulated cgroup directory left
        // behind by the removed container must not hold the row.
        fixture.empty_inventory(None);
        assert!(reservations(&mut fixture.admission).is_empty());
        assert!(fixture.store.docker_reservations().unwrap().is_empty());
    }

    #[test]
    fn canonical_direct_endpoint_keeps_non_utf8_canonical_path() {
        use std::os::unix::ffi::OsStrExt;
        let directory = tempfile::tempdir().unwrap();
        let bad_dir = directory
            .path()
            .join(std::ffi::OsStr::from_bytes(b"bad-\xff"));
        fs::create_dir(&bad_dir).unwrap();
        let real = bad_dir.join("docker.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&real).unwrap();
        assert!(real.canonicalize().unwrap().to_str().is_none());
        let alias = directory.path().join("alias.sock");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let endpoint = Endpoint {
            flags: vec![format!("--host=unix://{}", alias.display())],
            env: BTreeMap::new(),
        };
        // The canonical target is not valid UTF-8: persisting its lossy
        // display would record a socket path that does not exist.
        assert_eq!(canonical_direct_endpoint(&endpoint), endpoint);
    }
}
