//! Parse docker/compose argv into endpoint/selector/injection (pure).

use std::collections::{BTreeMap, BTreeSet, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::fs;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use vivarium_core::AgentId;

use super::{AGENT_LABEL, ENVIRONMENT, GATE_LABEL, scan};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Endpoint {
    pub(super) flags: Vec<String>,
    pub(super) env: BTreeMap<String, String>,
}

impl Endpoint {
    pub(super) fn diagnostic_id(&self) -> String {
        let mut hash = DefaultHasher::new();
        self.hash(&mut hash);
        format!("{:016x}", hash.finish())
    }

    pub(super) fn capture(flags: &[String], cwd: &Path) -> Self {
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

    pub(super) fn flag(&self, prefix: &str) -> Option<&str> {
        self.flags
            .iter()
            .rev()
            .find_map(|arg| arg.strip_prefix(prefix))
    }

    pub(super) fn env(&self, name: &str) -> Option<&str> {
        self.env
            .get(name)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    pub(super) fn host(&self) -> Option<&str> {
        self.flag("--host=").or_else(|| self.env("DOCKER_HOST"))
    }

    pub(super) fn context(&self) -> Option<&str> {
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

    pub(super) fn config_dir(&self) -> Option<PathBuf> {
        self.flag("--config=")
            .or_else(|| self.env("DOCKER_CONFIG"))
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".docker")))
    }

    pub(super) fn current_context(&self) -> Option<String> {
        let config = read_context_json(&self.config_dir()?.join("config.json"))?;
        config["currentContext"]
            .as_str()
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    }

    pub(super) fn named_context(&self) -> Option<String> {
        match self.context() {
            Some(context) => Some(context.to_owned()),
            None if self.host().is_none() => self.current_context(),
            None => None,
        }
        .filter(|context| context != "default")
    }

    // The host's cgroups can only provide evidence for a local Docker endpoint.
    pub(super) fn uses_local_cgroups(&self) -> bool {
        self.context().map_or(true, |context| context == "default")
            && unix_socket(self.host()).is_some()
    }

    pub(super) fn direct_socket(&self) -> Option<PathBuf> {
        if self.named_context().is_some() {
            return None;
        }
        canonical_unix_socket(self.host())
    }

    pub(super) fn context_socket(&self, program: &Path) -> Option<PathBuf> {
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

    pub(super) fn probe(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        for name in ENVIRONMENT {
            command.env_remove(name);
        }
        command.args(&self.flags).envs(&self.env);
        command
    }
}

pub(super) fn unix_socket(host: Option<&str>) -> Option<&Path> {
    match host {
        None | Some("unix://") => Some(Path::new("/var/run/docker.sock")),
        Some(host) => host.strip_prefix("unix://").map(Path::new),
    }
}

pub(super) fn canonical_unix_socket(host: Option<&str>) -> Option<PathBuf> {
    let path = unix_socket(host).filter(|path| path.is_absolute())?;
    fs::canonicalize(path).ok()
}

// Pin an explicitly addressed direct socket to its canonical path. The
// recorded host may name the socket through a symlink that can later be
// retargeted at another daemon; the canonical path cannot. Endpoints
// without an explicit socket path keep their recorded form.
pub(super) fn canonical_direct_endpoint(endpoint: &Endpoint) -> Endpoint {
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

pub(super) fn read_context_json(path: &Path) -> Option<serde_json::Value> {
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
    pub(super) endpoint: Endpoint,
    pub(super) selector: Selector,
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

pub(super) fn output(mut command: Command) -> Result<Vec<u8>> {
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
