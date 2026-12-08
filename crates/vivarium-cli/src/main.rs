mod gate;
mod linux;
mod top;

use std::io::{self, IsTerminal, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{json, Value};
use vivarium_core::{AgentId, Priority};
use vivarium_daemon::{matches_shim, AgentView, Client, Daemon, Paths};

#[derive(Parser)]
#[command(name = "vivarium", version, about = "코딩 에이전트 리소스 스케줄러")]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// 사용자 스케줄러 데몬 실행
    Daemon,
    /// admission을 거쳐 에이전트 실행
    Run {
        agent: String,
        #[arg(long, value_enum, default_value = "interactive")]
        prio: Prio,
    },
    /// 에이전트 목록
    Ls,
    /// 실시간 리소스와 상태 보기
    Top,
    /// 에이전트 터미널에 접속
    Attach { id: String },
    /// 빌드 토큰과 메모리가 허용할 때 명령 실행
    Gate {
        #[arg(long, value_enum)]
        class: GateClass,
        #[arg(last = true, required = true, num_args = 1.., allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// 에이전트 훅 이벤트 전달
    Event {
        #[arg(long, env = "VIVARIUM_AGENT_ID")]
        agent: String,
        kind: String,
        payload: Option<String>,
    },
    /// 이벤트 스트림을 JSONL로 출력
    Events {
        #[arg(long, required = true)]
        follow: bool,
    },
    /// 에이전트와 후손 종료
    Stop { id: String },
    /// 현재 작업 트리에서 재개
    Resume { id: String },
    /// 현재 상태를 보관하고 체크포인트 복구
    Restore {
        id: String,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        cp: u64,
    },
    /// 호스트의 리소스 제어 및 도구 사용 가능 여부 점검
    Doctor,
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
    if let Some(result) = vivarium_sys::pane_entrypoint() {
        if result.is_err() {
            eprintln!("vivarium: 에이전트 실행 환경을 준비할 수 없습니다");
            std::process::exit(1);
        }
        return;
    }
    match execute(Cli::parse().command) {
        Ok(0) => {}
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("vivarium: {error}");
            std::process::exit(1);
        }
    }
}

fn execute(action: Action) -> Result<i32> {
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
        Daemon::new(linux::Linux::new(&paths.runtime)?, paths).serve()?;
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
    let mut client = Client::connect(&paths.socket)?;
    match action {
        Action::Run { agent, prio } => print_agent(&client.call(
            "run",
            json!({
                "agent": agent,
                "priority": Priority::from(prio),
                "repo": std::env::current_dir()?,
            }),
        )?),
        Action::Ls => {
            let entries: Vec<AgentView> = client.call("ls", json!({}))?;
            println!(
                "{:<12}  {:<12}  {:<12}  {:<12}  사유",
                "ID", "에이전트", "상태", "우선순위"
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
                .context("터미널 종료 상태를 읽을 수 없습니다")?;
            return Ok(i32::try_from(code)?);
        }
        Action::Event {
            agent,
            kind,
            payload,
        } => {
            let kind = if kind == "codex-notify" {
                let payload = payload.context("Codex notify 이벤트가 비어 있습니다")?;
                let payload: Value = serde_json::from_str(&payload)
                    .context("Codex notify 이벤트 형식이 잘못됐습니다")?;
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
        Action::Stop { id } => print_agent(&client.call("stop", json!({"id":id}))?),
        Action::Resume { id } => print_agent(&client.call("resume", json!({"id":id}))?),
        Action::Restore { id, cp } => {
            let result: Value = client.call("restore", json!({"id":id,"cp":cp}))?;
            println!(
                "cp-{cp} 복구 완료. 이전 상태 보관 번호 cp-{}",
                result["saved"]
            );
        }
        _ => unreachable!("command handled before opening RPC client"),
    }
    Ok(0)
}

fn print_agent(agent: &AgentView) {
    println!(
        "{:<12}  {:<12}  {:<12?}  {:<12?}  {}",
        agent.id.0,
        agent.agent,
        agent.state,
        agent.priority,
        agent.reason.as_deref().unwrap_or("—")
    );
}

fn terminal_name() -> Result<String> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("attach는 대화형 터미널에서 실행해 주세요");
    }
    let mut name = [0u8; 256];
    // SAFETY: name is a writable buffer of the supplied length.
    let status =
        unsafe { libc::ttyname_r(libc::STDIN_FILENO, name.as_mut_ptr().cast(), name.len()) };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status))
            .context("현재 터미널을 확인할 수 없습니다");
    }
    let path = std::ffi::CStr::from_bytes_until_nul(&name)?.to_str()?;
    Ok(path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
