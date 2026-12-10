mod config_cmd;
mod exec_cmd;
mod gate;
mod init;
mod linux;
mod run_cmd;
mod top;

use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{json, Value};
use vivarium_core::{AgentId, Priority};
use vivarium_daemon::{matches_shim, AgentView, Client, Daemon, Paths, RpcError};

#[derive(Parser)]
#[command(
    name = "vivarium",
    version,
    about = "Resource scheduler for coding agents"
)]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Run the per-user scheduler daemon
    Daemon,
    /// Start an agent once admission allows it
    Run {
        agent: String,
        #[arg(long, value_enum)]
        prio: Option<Prio>,
        /// Admission reservation (bare numbers are MiB)
        #[arg(long, value_parser = vivarium_core::config::parse_memory_size)]
        memory_reserve: Option<u64>,
        /// Cgroup memory limit (bare numbers are MiB)
        #[arg(long, value_parser = vivarium_core::config::parse_memory_size)]
        memory_max: Option<u64>,
        /// CPU quota in cores or as a percentage of one core
        #[arg(long, value_parser = vivarium_core::config::parse_cpu_cores)]
        cpu_max: Option<f64>,
        /// Relative cgroup CPU weight
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=10_000))]
        cpu_weight: Option<u32>,
        /// Launch mode: terminal (tmux, default), stdio or pty
        /// (DaemonSpawn under admission)
        #[arg(long, value_enum)]
        mode: Option<RunMode>,
        /// Workload command for stdio/pty modes (provider cmd when omitted)
        #[arg(last = true, num_args = 1.., allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
    /// Run a command in place under admission (same PID, no tmux)
    Exec {
        /// Configured agent (provider) name for admission
        #[arg(long)]
        agent: String,
        /// External worktree the command runs in
        #[arg(long)]
        worktree: PathBuf,
        #[arg(last = true, required = true, num_args = 1.., allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
    /// List agents
    Ls,
    /// Live view of resources and state
    Top,
    /// Attach to an agent's terminal
    Attach { id: String },
    /// Run a command once a build token and memory are available
    Gate {
        #[arg(long, value_enum)]
        class: GateClass,
        #[arg(last = true, required = true, num_args = 1.., allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Report an event from an agent hook
    Event {
        #[arg(long, env = "VIVARIUM_AGENT_ID")]
        agent: String,
        kind: String,
        payload: Option<String>,
    },
    /// Print the event stream as JSONL
    Events {
        #[arg(long, required = true)]
        follow: bool,
    },
    /// Stop an agent and all its descendants
    Stop { id: String },
    /// Resume on the current worktree
    Resume { id: String },
    /// Archive the current state, then restore a checkpoint
    Restore {
        id: String,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        cp: u64,
    },
    /// Check resource control support and required tools on this host
    Doctor,
    /// Set up Vivarium for this machine
    Init(init::Args),
    /// Show the effective config or edit the global config
    Config {
        #[arg(long)]
        edit: bool,
    },
    #[command(name = "__shim", hide = true)]
    Shim {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        agent: String,
        #[arg(long)]
        name: String,
        #[arg(last = true, required = true, num_args = 1.., allow_hyphen_values = true)]
        command: Vec<String>,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Prio {
    Interactive,
    Background,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum RunMode {
    Terminal,
    Stdio,
    Pty,
}

impl From<Prio> for Priority {
    fn from(value: Prio) -> Self {
        match value {
            Prio::Interactive => Self::Interactive,
            Prio::Background => Self::Background,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum GateClass {
    Build,
}

fn main() {
    if let Some(result) = exec_cmd::scope_check_entrypoint() {
        match result {
            Ok(0) => return,
            Ok(code) => std::process::exit(code),
            Err(error) => {
                eprintln!("vivarium: {error:#}");
                std::process::exit(1);
            }
        }
    }
    if let Some(result) = vivarium_sys::pane_entrypoint() {
        if result.is_err() {
            eprintln!("vivarium: cannot prepare the agent environment");
            std::process::exit(1);
        }
        return;
    }
    match execute(Cli::parse().command) {
        Ok(0) => {}
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("vivarium: {error:#}");
            std::process::exit(1);
        }
    }
}

fn execute(action: Action) -> Result<i32> {
    // Exec handles probe argv with no daemon/env at all, and admitted
    // argv through its own 75/78 exits; never reaches generic paths.
    if let Action::Exec {
        agent,
        worktree,
        command,
    } = action
    {
        return exec_cmd::run(agent, worktree, command);
    }
    let action = match action {
        Action::Init(args) => return init::run(args),
        Action::Config { edit } => return config_cmd::run(edit),
        action => action,
    };
    if let Action::Doctor = action {
        linux::doctor()?;
        return Ok(0);
    }
    if let Action::Shim {
        config,
        agent,
        name,
        command,
    } = action
    {
        let mut argv = command.clone();
        argv[0] = name;
        if matches_shim(&config, &argv)? {
            return gate::execute(&Paths::from_env()?, argv, &command, Some(AgentId(agent)));
        }
        return Err(Command::new(&command[0]).args(&command[1..]).exec().into());
    }
    let paths = Paths::from_env()?;
    if matches!(action, Action::Daemon) {
        paths.prepare()?;
        let slice = vivarium_daemon::configured_slice(&paths.config)?;
        Daemon::new(linux::Linux::new(&paths.runtime, &slice)?, paths).serve()?;
        return Ok(0);
    }
    if let Action::Gate {
        class: GateClass::Build,
        command,
    } = action
    {
        let agent = std::env::var("VIVARIUM_AGENT_ID").ok().map(AgentId);
        return gate::execute(&paths, command.clone(), &command, agent);
    }
    match action {
        Action::Run {
            agent,
            prio: _,
            memory_reserve: _,
            memory_max: _,
            cpu_max: _,
            cpu_weight: _,
            mode,
            command,
        } if matches!(mode, Some(RunMode::Stdio | RunMode::Pty)) => {
            let mode = if mode == Some(RunMode::Pty) {
                "pty"
            } else {
                "stdio"
            };
            return run_cmd::run(agent, mode, command);
        }
        Action::Run {
            agent,
            prio,
            memory_reserve,
            memory_max,
            cpu_max,
            cpu_weight,
            mode: _,
            command,
        } => {
            if !command.is_empty() {
                bail!("a trailing command requires --mode stdio or --mode pty");
            }
            print_agent(&lifecycle_call(
                &paths.socket,
                "run",
                json!({
                    "agent": agent,
                    "priority": prio.map(Priority::from),
                    "memory_reserve_bytes": memory_reserve,
                    "memory_max_bytes": memory_max,
                    "cpu_max": cpu_max,
                    "cpu_weight": cpu_weight,
                    "repo": std::env::current_dir()?,
                }),
            )?)
        }
        Action::Resume { id } => {
            print_agent(&lifecycle_call(&paths.socket, "resume", json!({"id":id}))?)
        }
        Action::Stop { id } => {
            print_agent(&stop_call(&paths.socket, &id, Duration::from_secs(10))?)
        }
        Action::Restore { id, cp } => {
            let result: Value = lifecycle_call(&paths.socket, "restore", json!({"id":id,"cp":cp}))?;
            println!(
                "restored cp-{cp}. Previous state archived as cp-{}",
                result["saved"]
            );
            if let Some(paths) = result["preserved"].as_array() {
                for path in paths {
                    eprintln!("Preserved local changes in {path}");
                }
            }
        }
        action => return execute_rpc(action, Client::connect(&paths.socket)?),
    }
    Ok(0)
}

fn execute_rpc(action: Action, mut client: Client) -> Result<i32> {
    match action {
        Action::Ls => {
            let entries: Vec<AgentView> = client.call("ls", json!({}))?;
            println!(
                "{:<12}  {:<12}  {:<12}  {:<12}  {:<12}  REASON",
                "ID", "AGENT", "STATE", "PRIORITY", "OUTCOME"
            );
            for entry in &entries {
                print_agent(entry);
            }
        }
        Action::Top => top::run(&mut client)?,
        Action::Attach { id } => {
            let tty = terminal_name()?;
            let term = std::env::var("TERM").unwrap_or_else(|_| "xterm".into());
            let response: Value = client.call("attach", json!({"id":id,"tty":tty,"term":term}))?;
            let code = response["exit_code"]
                .as_i64()
                .context("cannot read the terminal exit status")?;
            return Ok(i32::try_from(code)?);
        }
        Action::Event {
            agent,
            kind,
            payload,
        } => {
            let kind = if kind == "codex-notify" {
                let payload = payload.context("Codex notify event is empty")?;
                let payload: Value =
                    serde_json::from_str(&payload).context("malformed Codex notify event")?;
                let Some(kind) = payload["type"].as_str() else {
                    return Ok(0);
                };
                if kind != "agent-turn-complete" {
                    return Ok(0);
                }
                kind.to_owned()
            } else {
                kind
            };
            client.call::<Value>("event", json!({"id":agent,"kind":kind}))?;
        }
        Action::Events { follow: true } => {
            client.call::<Value>("events.follow", json!({}))?;
            let mut stdout = io::stdout().lock();
            while let Some(event) = client.next_event()? {
                serde_json::to_writer(&mut stdout, &event)?;
                stdout.write_all(b"\n")?;
                stdout.flush()?;
            }
        }
        _ => unreachable!("command handled before opening RPC client"),
    }
    Ok(0)
}

fn stop_call(socket: &Path, id: &str, limit: Duration) -> Result<AgentView> {
    let since = Instant::now();
    let mut delay = Duration::from_millis(50);
    loop {
        match Client::connect(socket) {
            Ok(mut client) => match client.call("stop", json!({"id":id})) {
                Err(err)
                    if err
                        .downcast_ref::<RpcError>()
                        .is_some_and(RpcError::is_busy) => {}
                result => return result,
            },
            Err(err)
                if err.downcast_ref::<io::Error>().is_some_and(|err| {
                    matches!(
                        err.kind(),
                        io::ErrorKind::ConnectionRefused | io::ErrorKind::WouldBlock
                    )
                }) => {}
            Err(err) => return Err(err),
        }
        if !back_off(since, limit, &mut delay) {
            bail!("could not send stop for agent {id}: the Vivarium daemon stayed busy or refused connections for {limit:?}");
        }
    }
}

fn back_off(since: Instant, limit: Duration, delay: &mut Duration) -> bool {
    let remaining = limit.saturating_sub(since.elapsed());
    if remaining.is_zero() {
        return false;
    }
    std::thread::sleep((*delay).min(remaining));
    *delay = (*delay * 2).min(Duration::from_millis(800));
    since.elapsed() < limit
}

fn lifecycle_call<T: serde::de::DeserializeOwned>(
    socket: &Path,
    method: &str,
    mut params: Value,
) -> Result<T> {
    let mut bytes = vivarium_sys::random_bytes(16)
        .map_err(|_| anyhow::anyhow!("cannot generate a request ID"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let request_id = format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    );
    params["request_id"] = json!(request_id);

    let id = params.get("id").and_then(Value::as_str);
    let mut delays = [Duration::from_millis(250), Duration::from_millis(750)].into_iter();
    let result = loop {
        let result =
            Client::connect(socket).and_then(|mut client| client.call(method, params.clone()));
        if !result.as_ref().is_err_and(retry_lifecycle) {
            break result;
        }
        let Some(delay) = delays.next() else {
            break result;
        };
        std::thread::sleep(delay);
    };
    result.map_err(|err| {
        let timed_out = err
            .downcast_ref::<RpcError>()
            .is_some_and(RpcError::is_timeout)
            || err
                .downcast_ref::<io::Error>()
                .is_some_and(|err| err.kind() == io::ErrorKind::TimedOut);
        match (timed_out, id) {
            (true, Some(id)) => anyhow::anyhow!("agent {id}: {err}"),
            _ => err,
        }
    })
}

fn retry_lifecycle(err: &anyhow::Error) -> bool {
    err.downcast_ref::<RpcError>()
        .is_some_and(|err| err.is_busy() || err.is_timeout())
        || err.downcast_ref::<io::Error>().is_some_and(|err| {
            matches!(
                err.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::NotFound
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::WouldBlock
            )
        })
}

fn print_agent(agent: &AgentView) {
    let reason = agent_status(agent, agent.reason.as_deref().unwrap_or("—"));
    println!(
        "{:<12}  {:<12}  {:<12}  {:<12}  {:<12}  {}",
        agent.id.0,
        agent.agent,
        // Derived Debug ignores width, so format first and pad the string.
        format!("{:?}", agent.state),
        format!("{:?}", agent.priority),
        agent.outcome.map_or("—", |outcome| outcome.as_str()),
        reason
    );
}

fn agent_status(agent: &AgentView, reason: &str) -> String {
    if agent.lingering_build_count == 0 {
        return reason.to_owned();
    }
    let memory = agent
        .lingering_build_memory_mb
        .map_or_else(|| "memory unavailable".into(), |mb| format!("{mb} MB"));
    format!(
        "{reason} | Lingering builds {} ({memory})",
        agent.lingering_build_count
    )
}

fn terminal_name() -> Result<String> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("attach needs an interactive terminal");
    }
    let mut name = [0u8; 256];
    // SAFETY: name is a writable buffer of the supplied length.
    let status =
        unsafe { libc::ttyname_r(libc::STDIN_FILENO, name.as_mut_ptr().cast(), name.len()) };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status))
            .context("cannot determine the current terminal");
    }
    let path = std::ffi::CStr::from_bytes_until_nul(&name)?.to_str()?;
    Ok(path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_retries_busy_refusals_until_the_budget_is_exhausted() {
        use std::net::Shutdown;
        use std::os::unix::net::{UnixListener, UnixStream};

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("rpc.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let mut refusals = 0;
            loop {
                let (mut stream, _) = listener.accept().unwrap();
                if finished.try_recv().is_ok() {
                    return refusals;
                }
                writeln!(
                    stream,
                    r#"{{"jsonrpc":"2.0","id":null,"error":{{"code":-32001,"message":"busy"}}}}"#
                )
                .unwrap();
                stream.shutdown(Shutdown::Write).unwrap();
                io::copy(&mut stream, &mut io::sink()).unwrap();
                refusals += 1;
            }
        });
        let limit = Duration::from_millis(250);
        let started = Instant::now();
        let result = stop_call(&socket, "a1", limit);
        let elapsed = started.elapsed();
        done.send(()).unwrap();
        let _wake = UnixStream::connect(&socket).unwrap();
        assert!(server.join().unwrap() > 1);
        assert!(elapsed >= limit);
        assert!(elapsed < Duration::from_secs(2));
        assert_eq!(
            result.unwrap_err().to_string(),
            "could not send stop for agent a1: the Vivarium daemon stayed busy or refused connections for 250ms"
        );
    }

    #[test]
    fn lifecycle_retry_reuses_request_id_after_losing_the_reply() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("rpc.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let read_request = |stream| {
                let mut frame = String::new();
                BufReader::new(stream).read_line(&mut frame).unwrap();
                serde_json::from_str::<Value>(&frame).unwrap()
            };
            let (stream, _) = listener.accept().unwrap();
            let first = read_request(&stream);
            stream.shutdown(std::net::Shutdown::Both).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            let second = read_request(&stream);
            assert!(first["params"]["request_id"].is_string());
            assert_eq!(first["params"], second["params"]);
            writeln!(
                stream,
                "{}",
                json!({
                    "jsonrpc": "2.0", "id": second["id"], "result": {"saved": 2}
                })
            )
            .unwrap();
        });
        let saved: Value =
            lifecycle_call(&socket, "restore", json!({"id": "agent", "cp": 1})).unwrap();
        assert_eq!(saved, json!({"saved": 2}));
        server.join().unwrap();
    }

    #[test]
    fn run_preserves_absent_overrides_and_parses_explicit_limits() {
        let cli = Cli::try_parse_from(["vivarium", "run", "codex"]).unwrap();
        assert!(matches!(
            cli.command,
            Action::Run {
                memory_reserve: None,
                memory_max: None,
                cpu_weight: None,
                cpu_max: None,
                prio: None,
                ..
            }
        ));
        let cli = Cli::try_parse_from([
            "vivarium",
            "run",
            "codex",
            "--memory-reserve",
            "2G",
            "--memory-max",
            "4GiB",
            "--cpu-max",
            "150%",
            "--cpu-weight",
            "1000",
            "--prio",
            "background",
        ])
        .unwrap();
        let Action::Run {
            memory_reserve,
            memory_max,
            cpu_weight,
            cpu_max,
            prio,
            ..
        } = cli.command
        else {
            panic!("expected run");
        };
        assert_eq!(memory_reserve, Some(2048 * vivarium_core::MIB));
        assert_eq!(memory_max, Some(4096 * vivarium_core::MIB));
        assert_eq!(cpu_weight, Some(1000));
        assert_eq!(cpu_max, Some(1.5));
        assert!(matches!(prio, Some(Prio::Background)));
        for (flag, value) in [
            ("--memory-reserve", "2T"),
            ("--memory-max", "0"),
            ("--cpu-max", "-2"),
            ("--cpu-weight", "10001"),
        ] {
            assert!(Cli::try_parse_from(["vivarium", "run", "codex", flag, value]).is_err());
        }
    }

    #[test]
    fn parses_v01_commands() {
        for args in [
            &["daemon"][..],
            &["run", "codex", "--prio", "background"],
            &["ls"],
            &["top"],
            &["attach", "a3f2"],
            &[
                "gate",
                "--class",
                "build",
                "--",
                "cargo",
                "test",
                "--release",
            ],
            &[
                "event",
                "--agent",
                "a3f2",
                "codex-notify",
                r#"{"type":"agent-turn-complete"}"#,
            ],
            &["events", "--follow"],
            &["stop", "a3f2"],
            &["resume", "a3f2"],
            &["restore", "a3f2", "--cp", "1"],
            &["doctor"],
        ] {
            assert!(
                Cli::try_parse_from(std::iter::once("vivarium").chain(args.iter().copied()))
                    .is_ok(),
                "{args:?}"
            );
        }
        assert!(Cli::try_parse_from(["vivarium", "restore", "a3f2"]).is_err());
        assert!(Cli::try_parse_from(["vivarium", "restore", "a3f2", "--cp", "0"]).is_err());
        assert!(Cli::try_parse_from(["vivarium", "gate", "--class", "build"]).is_err());
        assert!(
            Cli::try_parse_from(["vivarium", "gate", "--class", "other", "--", "cargo"]).is_err()
        );
    }

    #[test]
    fn parses_exec_with_byte_argv() {
        use clap::Parser as _;
        use std::os::unix::ffi::OsStringExt;
        let cli = Cli::try_parse_from([
            "vivarium",
            "exec",
            "--agent",
            "codex",
            "--worktree",
            "/wt",
            "--",
            "/bin/echo",
            "-n",
            "",
            "a b",
        ])
        .unwrap();
        let Action::Exec {
            agent,
            worktree,
            command,
        } = cli.command
        else {
            panic!("expected exec");
        };
        assert_eq!(agent, "codex");
        assert_eq!(worktree, PathBuf::from("/wt"));
        assert_eq!(command.len(), 4);
        assert_eq!(command[3], "a b");
        // Non-UTF-8 after `--` survives as bytes.
        let args: Vec<OsString> = vec![
            "vivarium".into(),
            "exec".into(),
            "--agent".into(),
            "codex".into(),
            "--worktree".into(),
            "/wt".into(),
            "--".into(),
            "/bin/echo".into(),
            OsString::from_vec(vec![0xff, 0xfe]),
        ];
        let cli = Cli::try_parse_from(args).unwrap();
        let Action::Exec { command, .. } = cli.command else {
            panic!("expected exec");
        };
        assert_eq!(command[1].as_encoded_bytes(), &[0xff, 0xfe][..]);
        for missing in [
            &["vivarium", "exec", "--worktree", "/wt", "--", "x"][..],
            &["vivarium", "exec", "--agent", "codex", "--", "x"][..],
            &["vivarium", "exec", "--agent", "codex", "--worktree", "/wt"][..],
            &[
                "vivarium",
                "exec",
                "--agent",
                "codex",
                "--worktree",
                "/wt",
                "--",
            ][..],
        ] {
            assert!(Cli::try_parse_from(missing.iter().copied()).is_err());
        }
    }
}
