use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use vivarium_core::gate::BuildCgroup;
use vivarium_core::AgentId;
use vivarium_daemon::docker::{Discovery, DiscoveryResult, Injection};
use vivarium_daemon::{gate_wait_limit, Client, Paths, RpcError, GATE_TEMPFAIL};
use vivarium_sys::cgroup;

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Decision {
    Preparing,
    Granted {
        build: Option<BuildCgroup>,
        docker_label: Option<Injection>,
        #[serde(default)]
        docker_tracked: bool,
        #[serde(default)]
        docker_untrackable: bool,
    },
    Waiting {
        position: usize,
    },
    TimedOut {
        stderr: String,
    },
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
    let (docker, docker_untrackable) = match Discovery::from_command(&program, &argv, &cwd) {
        DiscoveryResult::Ready(discovery) => (Some(discovery), false),
        DiscoveryResult::Untrackable => (None, true),
        DiscoveryResult::Other => (None, false),
    };
    let params = json!({
            "class":"build",
            "argv":argv,
            "cwd":cwd,
            "agent":agent,
            "launcher":std::process::id(),
            "docker":docker,
            "docker_untrackable":docker_untrackable,
    });
    let limit = gate_wait_limit(paths, &cwd)?;
    let since = Instant::now();
    let mut backoff = Duration::from_millis(50);
    let (mut client, mut decision) = loop {
        let mut client = Client::connect(&paths.socket)?;
        match client.call("gate.acquire", params.clone()) {
            Ok(decision) => break (client, decision),
            Err(error) if server_busy(&error) => {
                if !back_off(since, limit, &mut backoff) {
                    eprintln!(
                        "vivarium: the daemon stayed busy. Run the same command again to retry."
                    );
                    return Ok(GATE_TEMPFAIL);
                }
            }
            Err(error) => return Err(error),
        }
    };
    let mut position = None;
    let (build, docker_label, docker_tracked) = loop {
        match decision {
            Decision::Preparing => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Decision::Granted {
                build,
                docker_label,
                docker_tracked,
                docker_untrackable,
            } => {
                if docker_untrackable {
                    eprintln!("vivarium: Docker container IDs could not be determined. The gate reservation covers the Docker command.");
                }
                break (build, docker_label, docker_tracked);
            }
            Decision::Waiting { position: next } => {
                if position != Some(next) {
                    eprintln!("vivarium: waiting for a build slot (currently #{next}).");
                    position = Some(next);
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Decision::TimedOut { stderr } => {
                eprintln!("{stderr}");
                return Ok(GATE_TEMPFAIL);
            }
        }
        backoff = Duration::from_millis(50);
        decision = loop {
            match client.call("gate.poll", json!({})) {
                Ok(decision) => break decision,
                Err(error) if server_busy(&error) => {
                    if !back_off(since, limit, &mut backoff) {
                        if let Some(position) = position {
                            eprintln!("vivarium: the daemon stayed busy. Run the same command again to keep your place in line (currently #{position}).");
                        } else {
                            eprintln!("vivarium: the daemon stayed busy. Run the same command again to retry.");
                        }
                        return Ok(GATE_TEMPFAIL);
                    }
                }
                Err(error) => return Err(error),
            }
        };
    };

    let mut child = Command::new(&program);
    if let Some(docker) = docker.filter(|_| docker_tracked) {
        docker.pin_context(&mut child);
    }
    if let Some(injection) = docker_label {
        if !(1..=command.len()).contains(&injection.index) {
            bail!("the daemon returned an invalid Docker label position");
        }
        child.args(&command[1..injection.index]);
        for label in injection.labels {
            child.arg("--label").arg(label);
        }
        child.args(&command[injection.index..]);
    } else {
        child.args(&command[1..]);
    }
    let group = match &build {
        Some(build) => {
            cgroup::place_build(&mut child, build).context("cannot join the owned build cgroup")?;
            None
        }
        None => Some(track_process_group()?),
    };
    let child = child.spawn().context("cannot start the gated command")?;
    if build.is_some()
        && client
            .call::<Value>("gate.started", json!({"pid":child.id()}))
            .is_err()
    {
        eprintln!("vivarium: cannot record the build command PID with the daemon");
    }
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
    if let Some(group) = group {
        wait_for_process_group(group)?;
    }
    let micros = |time: libc::timeval| (time.tv_sec as u64) * 1_000_000 + time.tv_usec as u64;
    let finish = json!({
            "build": build.as_ref().map(|build| &build.path),
            "sample": {
                "peak_bytes": usage.ru_maxrss.max(0) as u64 * 1024,
                "cpu_usec": micros(usage.ru_utime) + micros(usage.ru_stime),
                "memory_source": "wait4",
                "cpu_source": "wait4",
            },
    });
    let mut result = client.call::<Value>("gate.finish", finish.clone());
    if result.is_err() && build.is_some() {
        result = Client::connect(&paths.socket)
            .and_then(|mut client| client.call("gate.finish", finish));
    }
    if result.is_err() {
        eprintln!("vivarium: cannot record command usage with the daemon");
    }
    let status = ExitStatus::from_raw(status);
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)))
}

fn server_busy(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<RpcError>()
        .is_some_and(|error| error.message == "vivarium daemon is busy, retry")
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

fn track_process_group() -> Result<libc::pid_t> {
    // SAFETY: prctl only marks this process as a subreaper. getpgrp has no
    // arguments. Keeping the inherited group preserves terminal job control.
    unsafe {
        if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error()).context("cannot track the build process group");
        }
        Ok(libc::getpgrp())
    }
}

fn wait_for_process_group(group: libc::pid_t) -> Result<()> {
    loop {
        // SAFETY: the negative PGID limits waitpid to our own children in
        // that group, including orphans adopted via the subreaper flag.
        if unsafe { libc::waitpid(-group, std::ptr::null_mut(), 0) } >= 0 {
            continue;
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ECHILD) => return Ok(()),
            Some(libc::EINTR) => continue,
            _ => return Err(error).context("cannot wait for the build process group"),
        }
    }
}

fn unshimmed_program(paths: &Paths, program: &str) -> Result<PathBuf> {
    let shim_root = paths.runtime.join("shims").canonicalize().ok();
    let shim_root = shim_root.as_deref();
    if program.contains('/') {
        let candidate = PathBuf::from(program);
        if is_within_shim_root(&candidate, shim_root)
            || (candidate.is_file() && is_shim_script(&candidate))
        {
            bail!("cannot gate a Vivarium shim directly ({program})");
        }
        return Ok(candidate);
    }
    let paths_env = std::env::var_os("PATH").context("PATH is not set")?;
    for dir in std::env::split_paths(&paths_env) {
        let search_dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            &dir
        };
        if is_within_shim_root(search_dir, shim_root) {
            continue;
        }
        let candidate = dir.join(program);
        if fs::metadata(&candidate)
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            && !is_within_shim_root(&candidate, shim_root)
            && !is_shim_script(&candidate)
        {
            return Ok(candidate);
        }
    }
    bail!("executable not found ({program})");
}

fn is_within_shim_root(path: &Path, shim_root: Option<&Path>) -> bool {
    shim_root.is_some_and(|root| path.canonicalize().is_ok_and(|path| path.starts_with(root)))
}

fn is_shim_script(path: &Path) -> bool {
    let Ok(mut file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    // Match the invocation written by the daemon, even when the shim is copied
    // out of the runtime directory. Ordinary binaries only need a prefix read.
    const PREFIX: &[u8] = b"#!/bin/sh\nexec '";
    let mut header = [0; PREFIX.len()];
    if file.read_exact(&mut header).is_err() || header != PREFIX {
        return false;
    }
    let mut invocation = String::new();
    // A shell-quoted Linux path fits in 32 KiB even after escaping apostrophes.
    if file
        .take(32 * 1024)
        .read_to_string(&mut invocation)
        .is_err()
    {
        return false;
    }
    let mut rest = invocation.as_str();
    while let Some((_, after_quote)) = rest.split_once('\'') {
        if let Some(after_escape) = after_quote.strip_prefix("\"'\"'") {
            rest = after_escape;
        } else {
            return after_quote.starts_with(" __shim --config '");
        }
    }
    false
}
