//! `LaunchBackend` + `PlatformBackend` assembly for Linux.

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use vivarium_core::{Limits, Metric, PlatformError};

use crate::{io_error, other, unavailable};

use super::{
    DomainId, LaunchBackend, LaunchKind, LaunchedWorkload, LinuxBackend, PlacementProber,
    PlatformBackend, ProcessCatalog, ResourceDomainBackend, SpawnRequest, TerminalBackend,
    domain_abs, identity_of, pinned_domain,
};

impl LaunchBackend for LinuxBackend {
    fn spawn(&self, req: &SpawnRequest) -> Result<LaunchedWorkload, PlatformError> {
        match req.kind {
            LaunchKind::Terminal => {
                if !req.env.is_empty() {
                    return Err(unavailable(
                        "terminal session env is not supported by this backend",
                    ));
                }
                let record = self.launch_agent_with_registration(
                    &req.agent,
                    &req.cwd,
                    &req.command,
                    None,
                    &Limits::default(),
                    |_| Ok(()),
                )?;
                let identity = identity_of(record.root_pid)?
                    .ok_or_else(|| other("terminal workload exited during spawn"))?;
                Ok(LaunchedWorkload {
                    identity,
                    domain: DomainId(record.cgroup.clone()),
                })
            }
            LaunchKind::DaemonSpawn => {
                if !req.owner_nonce_hex.is_empty() {
                    return Err(unavailable(
                        "daemon spawn does not accept an owner nonce",
                    ));
                }
                if req.command.first().is_some_and(String::is_empty) || req.command.is_empty() {
                    return Err(other("empty workload command"));
                }
                let abs = domain_abs(&req.domain)?;
                let dir = pinned_domain(&abs)?;
                dir.verify_unchanged(&abs)?;
                let procs = dir.path().join("cgroup.procs");
                let mut command = Command::new(&req.command[0]);
                command
                    .args(&req.command[1..])
                    .current_dir(&req.cwd)
                    .envs(req.env.iter().map(|(k, v)| (k, v)));
                // SAFETY: the closure writes only this child's own pid
                // (written by the kernel as "0" for the fork child of
                // the spawning thread) to the pre-opened cgroup.procs
                // fd; it calls only async-signal-safe write(2).
                let procs_file = fs::OpenOptions::new()
                    .write(true)
                    .open(&procs)
                    .map_err(|e| io_error(&procs, e))?;
                unsafe {
                    use std::os::fd::AsRawFd;
                    command.pre_exec(move || {
                        if libc::write(procs_file.as_raw_fd(), b"0".as_ptr().cast(), 1) == 1 {
                            Ok(())
                        } else {
                            Err(std::io::Error::last_os_error())
                        }
                    });
                }
                let mut child = command
                    .spawn()
                    .map_err(|e| io_error(Path::new(&req.command[0]), e))?;
                let identity = match identity_of(child.id()) {
                    Ok(Some(identity)) => identity,
                    Ok(None) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(other("spawned workload exited immediately"));
                    }
                    Err(err) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(err);
                    }
                };
                Ok(LaunchedWorkload {
                    identity,
                    domain: req.domain.clone(),
                })
            }
            LaunchKind::InPlaceExec => {
                Err(unavailable("in-place exec is exec_in_place, not spawn"))
            }
            LaunchKind::None => Err(unavailable("launch kind none spawns nothing")),
        }
    }

    fn exec_in_place(&self, req: &SpawnRequest) -> Result<(), PlatformError> {
        if req.kind != LaunchKind::InPlaceExec {
            return Err(other(format!(
                "exec_in_place requires InPlaceExec kind, got {:?}",
                req.kind
            )));
        }
        if req.command.is_empty() {
            return Err(other("empty workload command"));
        }
        let abs = domain_abs(&req.domain)?;
        let dir = pinned_domain(&abs)?;
        dir.verify_unchanged(&abs)?;
        let procs = dir.path().join("cgroup.procs");
        fs::write(&procs, format!("{}", std::process::id())).map_err(|e| io_error(&procs, e))?;
        let mut command = Command::new(&req.command[0]);
        command
            .args(&req.command[1..])
            .current_dir(&req.cwd)
            .envs(req.env.iter().map(|(k, v)| (k, v)));
        let err = command.exec();
        Err(io_error(Path::new(&req.command[0]), err))
    }

    fn exited(&self, workload: &LaunchedWorkload) -> Result<bool, PlatformError> {
        if let Ok((_, slot)) = self.find_slot_by_root_pid(workload.identity.pid) {
            return self.agent_exited(&slot.record);
        }
        Ok(identity_of(workload.identity.pid)?.map_or(true, |current| {
            current.start_token != workload.identity.start_token
        }))
    }

    fn exit_code(&self, workload: &LaunchedWorkload) -> Metric<i32> {
        match self.find_slot_by_root_pid(workload.identity.pid) {
            Ok((_, slot)) => self
                .agent_exit_code(&slot.record)
                .unwrap_or(Metric::Unavailable),
            Err(_) => Metric::Unavailable,
        }
    }
}

impl PlatformBackend for LinuxBackend {
    fn resources(&self) -> &dyn ResourceDomainBackend {
        self
    }
    fn processes(&self) -> &dyn ProcessCatalog {
        self
    }
    fn placement(&self) -> &dyn PlacementProber {
        self
    }
    fn terminal(&self) -> &dyn TerminalBackend {
        self
    }
    fn launch(&self) -> &dyn LaunchBackend {
        self
    }
}
