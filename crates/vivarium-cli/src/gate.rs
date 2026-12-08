use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Command, ExitStatus};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use vivarium_core::AgentId;
use vivarium_daemon::{Client, Paths, GATE_TEMPFAIL};

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Decision {
    Granted,
    Waiting { position: usize },
    TimedOut { stderr: String },
}

pub fn execute(
    paths: &Paths,
    mut argv: Vec<String>,
    command: &[String],
    agent: Option<AgentId>,
) -> Result<i32> {
    let cwd = std::env::current_dir()?;
    let program = cwd.join(unshimmed_program(paths, &command[0])?);
    argv[0] = program
        .to_str()
        .context("command path must be UTF-8")?
        .into();
    let mut client = Client::connect(&paths.socket)?;
    let mut decision = client.call(
        "gate.acquire",
        json!({
            "class":"build",
            "argv":argv,
            "cwd":cwd,
            "agent":agent,
        }),
    )?;
    let mut position = None;
    loop {
        match decision {
            Decision::Granted => break,
            Decision::Waiting { position: next } => {
                if position != Some(next) {
                    eprintln!("vivarium: waiting for a build slot (currently #{next}).");
                    position = Some(next);
                }
                std::thread::sleep(Duration::from_millis(200));
                decision = client.call("gate.poll", json!({}))?;
            }
            Decision::TimedOut { stderr } => {
                eprintln!("{stderr}");
                return Ok(GATE_TEMPFAIL);
            }
        }
    }

    let fd = client.raw_fd();
    let mut child = Command::new(&program);
    child.args(&command[1..]);
    // SAFETY: the closure calls only async-signal-safe fcntl. Inheriting the
    // socket keeps the reservation alive if the launcher dies during the build.
    unsafe {
        child.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = child.spawn().context("cannot start the gated command")?;
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    let mut status = 0;
    loop {
        // SAFETY: wait4 writes status and usage only within the valid storage
        // supplied here. The positive pid is a child owned by this process.
        if unsafe {
            libc::wait4(
                child.id() as libc::pid_t,
                &mut status,
                0,
                usage.as_mut_ptr(),
            )
        } >= 0
        {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error).context("cannot get the exit status of the gated command");
        }
    }
    // SAFETY: a successful wait4 initialized usage.
    let usage = unsafe { usage.assume_init() };
    let micros = |time: libc::timeval| (time.tv_sec as u64) * 1_000_000 + time.tv_usec as u64;
    let result = client.call::<Value>(
        "gate.finish",
        json!({
            "sample": {
                "peak_bytes": usage.ru_maxrss.max(0) as u64 * 1024,
                "cpu_usec": micros(usage.ru_utime) + micros(usage.ru_stime),
            },
        }),
    );
    if result.is_err() {
        eprintln!("vivarium: cannot record command usage with the daemon");
    }
    let status = ExitStatus::from_raw(status);
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)))
}

fn unshimmed_program(paths: &Paths, program: &str) -> Result<PathBuf> {
    if program.contains('/') {
        return Ok(PathBuf::from(program));
    }
    let paths_env = std::env::var_os("PATH").context("PATH is not set")?;
    let shim_root = paths.runtime.join("shims");
    for dir in std::env::split_paths(&paths_env) {
        if dir.starts_with(&shim_root) {
            continue;
        }
        let candidate = dir.join(program);
        if std::fs::metadata(&candidate)
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        {
            return Ok(candidate);
        }
    }
    bail!("executable not found ({program})");
}
