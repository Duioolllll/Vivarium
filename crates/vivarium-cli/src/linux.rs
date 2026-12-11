use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use vivarium_core::admission::{Admission, AdmissionBounds};
use vivarium_core::config::{AdmissionConfig, Config};
use vivarium_core::gate::{BuildCgroup, BuildUsage};
use vivarium_core::{AgentId, Metric, OwnershipRecord, Platform, PlatformError};
use vivarium_daemon::{Backend, Client, Launch, Paths};
use vivarium_sys::worktree::{CheckpointRegistration, RestoreOutcome, RestoreUpdate};
use vivarium_sys::{worktree, LinuxPlatform};

pub struct Linux(LinuxPlatform);

impl Linux {
    pub fn new(runtime: &Path, slice: &str) -> Result<Self> {
        Ok(Self(
            LinuxPlatform::new_with_slice(runtime.join("p"), slice)
                .context("cannot initialize the Linux platform")?,
        ))
    }
}

impl Backend for Linux {
    fn platform(&self) -> &dyn Platform {
        &self.0
    }

    fn create_worktree(
        &self,
        repo: &Path,
        id: &AgentId,
        copy: &[String],
    ) -> Result<std::path::PathBuf> {
        Ok(worktree::create(repo, id, copy)?)
    }

    fn verify_worktree(
        &self,
        repo: &Path,
        id: &AgentId,
        path: &Path,
        setup_required: bool,
    ) -> Result<()> {
        Ok(worktree::verify_persisted(repo, id, path, setup_required)?)
    }

    fn snapshot(
        &self,
        record: &OwnershipRecord,
        copy: &[String],
        registration: &dyn CheckpointRegistration,
    ) -> Result<u64> {
        Ok(worktree::snapshot_registered(
            &record.worktree,
            &record.agent,
            copy,
            registration,
        )?)
    }

    fn restore(
        &self,
        worktree_path: &Path,
        id: &AgentId,
        cp: u64,
        copy: &[String],
        registration: &dyn CheckpointRegistration,
        mut journal: impl FnMut(RestoreUpdate<'_>) -> Result<()>,
    ) -> Result<RestoreOutcome> {
        Ok(worktree::restore_registered(
            worktree_path,
            id,
            cp,
            copy,
            registration,
            |update| journal(update).map_err(|err| PlatformError::Other(err.to_string())),
        )?)
    }

    fn exec_refusal(&self, pid: u32, program: &str) -> Option<&'static str> {
        vivarium_sys::cgroup::standalone_refusal_code(pid, program)
    }

    fn exec_workload_ended(
        &self,
        root_pid: Option<u32>,
        root_start_ticks: Option<u64>,
        boot_id: Option<&str>,
        cgroup: Option<&str>,
    ) -> bool {
        exec_ended_linux(root_pid, root_start_ticks, boot_id, cgroup)
    }

    fn launch(
        &self,
        spec: &Launch<'_>,
        persist: impl FnOnce(&OwnershipRecord) -> Result<()>,
    ) -> Result<OwnershipRecord> {
        Ok(self.0.launch_agent_with_registration(
            spec.id,
            spec.worktree,
            spec.argv,
            Some(spec.shim_dir),
            spec.limits,
            |record| {
                persist(record)
                    .map_err(|_| PlatformError::Other("ownership registration failed".into()))
            },
        )?)
    }

    fn verify(&self, record: &OwnershipRecord) -> Result<()> {
        Ok(self.0.check_ownership(record)?)
    }

    fn prepare_build(
        &self,
        record: &OwnershipRecord,
        launcher: u32,
    ) -> Result<Option<BuildCgroup>> {
        Ok(self.0.prepare_build(record, launcher)?)
    }

    fn build_usage(&self, build: &BuildCgroup) -> Result<BuildUsage> {
        Ok(self.0.build_usage(build)?)
    }

    fn remove_build(&self, build: &BuildCgroup) -> Result<bool> {
        Ok(self.0.remove_build(build)?)
    }

    fn register(&self, record: &OwnershipRecord) -> Result<()> {
        Ok(self.0.register_current_ownership(record)?)
    }

    fn exited(&self, record: &OwnershipRecord) -> Result<bool> {
        Ok(self.0.agent_exited(record)?)
    }

    fn exit_code(&self, record: &OwnershipRecord) -> Metric<i32> {
        self.0
            .agent_exit_code(record)
            .unwrap_or(Metric::Unavailable)
    }

    fn swap_room(&self, record: &OwnershipRecord) -> Metric<u64> {
        self.0.swap_room(&record.agent)
    }

    fn clear_cpu_max(&self, record: &OwnershipRecord) -> Result<()> {
        Ok(self.0.clear_cpu_max(record)?)
    }

    fn set_io_weight(&self, record: &OwnershipRecord, value: Option<u32>) -> Result<()> {
        Ok(self.0.set_io_weight(record, value)?)
    }

    fn admission_usage(&self, record: &OwnershipRecord) -> Metric<u64> {
        self.0
            .admission_usage(record)
            .unwrap_or(Metric::Unavailable)
    }

    fn kill_cgroup(&self, group: &str) -> Result<()> {
        Ok(vivarium_sys::cgroup::kill_cgroup(group)?)
    }

    fn capture_pane(&self, record: &OwnershipRecord) -> Result<String> {
        Ok(self.0.capture_pane(record, 24)?)
    }

    fn attach(&self, record: &OwnershipRecord, term: &str) -> Command {
        let mut command = Command::new("tmux");
        command
            .args([
                "-S",
                &record.tmux_socket,
                "attach-session",
                "-t",
                &record.tmux_session,
            ])
            .env_remove("TMUX")
            .env("TERM", term);
        command
    }
}

/// Positive-evidence end check (F9/D7), Linux implementation:
/// release only on genuinely empty/absent scope cgroup with the
/// recorded pid gone/mismatched; unreadable populated evidence
/// keeps holding. Lives here (cli boundary) so the daemon trait
/// default can stay fail-closed without touching /proc itself.
fn exec_ended_linux(
    root_pid: Option<u32>,
    root_start_ticks: Option<u64>,
    boot_id: Option<&str>,
    cgroup: Option<&str>,
) -> bool {
    use vivarium_sys::cgroup::PopulatedState;
    let cgroup_ended = |group: Option<&str>| match group {
        Some(group) => matches!(
            vivarium_sys::cgroup::populated_state_of(group),
            PopulatedState::Empty | PopulatedState::Absent
        ),
        None => true,
    };
    let Some(pid) = root_pid else {
        return cgroup_ended(cgroup);
    };
    let boot_now = vivarium_sys::ownership::boot_id().unwrap_or_default();
    if boot_id.is_some_and(|boot| boot != boot_now) {
        return true;
    }
    let alive = vivarium_sys::procfs::evidence(pid)
        .ok()
        .flatten()
        .is_some_and(|evidence| Some(evidence.process.start_ticks) == root_start_ticks);
    if alive {
        return false;
    }
    cgroup_ended(cgroup)
}

pub(crate) enum DoctorProbe {
    Standard,
    SocketOnly,
    VerifyDaemon(std::os::unix::net::UnixStream),
}

pub(crate) const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

pub(crate) struct DoctorReport {
    pub caps: vivarium_core::Capabilities,
    pub admission_memory: Result<AdmissionBounds>,
    pub min_available_bytes: Option<i128>,
    pub git: bool,
    pub tmux: bool,
    pub repo: bool,
    pub socket: Option<bool>,
    pub daemon_verified: bool,
    pub(crate) degraded_agents: Vec<AgentId>,
}

#[derive(serde::Deserialize)]
struct DaemonDoctor {
    #[serde(default)]
    pub(crate) degraded_agents: Vec<AgentId>,
    admission: Option<AdmissionBounds>,
}

fn local_admission_config() -> Result<AdmissionConfig> {
    let path = crate::init::save::config_path()?;
    // Metadata-checked read: a FIFO/symlink config must refuse
    // fast instead of blocking in read_to_string (onboarding test).
    let contents = crate::init::save::read_optional(&path)?;
    Ok(Config::from_toml(contents.as_deref(), None)?.admission)
}

/// Configured slice name from the trusted global config (D93); any
/// unreadable/invalid config falls back to the default for doctor.
fn local_slice_name() -> String {
    let Ok(path) = crate::init::save::config_path() else {
        return vivarium_core::config::DEFAULT_SLICE_NAME.to_owned();
    };
    let contents = crate::init::save::read_optional(&path).ok().flatten();
    Config::from_toml(contents.as_deref(), None)
        .map(|config| config.slice)
        .unwrap_or_else(|_| vivarium_core::config::DEFAULT_SLICE_NAME.to_owned())
}

pub(crate) fn doctor_report(probe: DoctorProbe) -> DoctorReport {
    use vivarium_sys::{run_bounded, GIT_METADATA_TIMEOUT, TMUX_TIMEOUT};

    let standard = matches!(probe, DoctorProbe::Standard);
    let slice = local_slice_name();
    let (caps, admission_memory) = if standard {
        vivarium_sys::doctor::report_with_slice(&slice)
    } else {
        vivarium_sys::doctor::report_with_timeout_and_slice(PROBE_TIMEOUT, &slice)
    };
    let git_timeout = if standard {
        GIT_METADATA_TIMEOUT
    } else {
        PROBE_TIMEOUT
    };
    let tmux_timeout = if standard {
        TMUX_TIMEOUT
    } else {
        PROBE_TIMEOUT
    };
    let tmux =
        run_bounded(Command::new("tmux").arg("-V"), tmux_timeout).is_ok_and(|o| o.status.success());
    let git = run_bounded(Command::new("git").arg("--version"), git_timeout)
        .is_ok_and(|o| o.status.success());
    let repo = git
        && !matches!(probe, DoctorProbe::SocketOnly)
        && run_bounded(
            Command::new("git").args(["rev-parse", "--is-inside-work-tree"]),
            git_timeout,
        )
        .is_ok_and(|output| output.status.success() && output.stdout == b"true\n");
    let min_available_bytes = admission_memory
        .as_ref()
        .ok()
        .map(|m| m.min_available_bytes());
    let admission_memory = (|| {
        let mut sample = admission_memory?;
        let config = if standard {
            local_admission_config()?
        } else {
            AdmissionConfig::default()
        };
        let admission = Admission::new(config);
        if admission.uses_memory_psi() {
            sample.memory_psi = vivarium_sys::procfs::host_psi(vivarium_core::PsiResource::Memory);
        }
        Ok(admission.check_memory(&sample, None).into_bounds())
    })();
    let mut report = DoctorReport {
        caps,
        admission_memory,
        min_available_bytes,
        git,
        tmux,
        repo,
        socket: None,
        daemon_verified: false,
        degraded_agents: Vec::new(),
    };
    if let Ok(paths) = Paths::from_env() {
        let client = match probe {
            DoctorProbe::Standard => Client::connect(&paths.socket),
            DoctorProbe::VerifyDaemon(stream) => Client::for_health_check(stream, PROBE_TIMEOUT),
            DoctorProbe::SocketOnly => {
                report.socket = Some(connect_daemon(&paths.socket).is_ok());
                return report;
            }
        };
        report.socket = Some(client.is_ok());
        if let Ok(mut client) = client {
            if let Ok(status) = client.call::<DaemonDoctor>("doctor", serde_json::json!({})) {
                report.daemon_verified = true;
                report.degraded_agents = status.degraded_agents;
                if let Some(admission) = status.admission {
                    report.admission_memory = Ok(admission);
                }
            }
        }
    }
    report
}

pub(crate) fn connect_daemon(path: &Path) -> Result<std::os::unix::net::UnixStream> {
    use rustix::net::{self, sockopt, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    let fd = net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    // Linux uses SO_SNDTIMEO as the AF_UNIX connect deadline when the backlog is full.
    sockopt::set_socket_timeout(&fd, sockopt::Timeout::Send, Some(PROBE_TIMEOUT))?;
    net::connect(&fd, &SocketAddrUnix::new(path)?)?;
    Ok(fd.into())
}

pub fn doctor() -> Result<()> {
    print!("{}", doctor_report(DoctorProbe::Standard));
    Ok(())
}

impl std::fmt::Display for DoctorReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tool = |available| {
            if available {
                "available"
            } else {
                "unavailable"
            }
        };
        let caps = &self.caps;
        writeln!(f, "cgroup v2               {}", tool(caps.cgroup2))?;
        writeln!(
            f,
            "delegated (mem/pids/cpu/io) {}/{}/{}/{}",
            caps.delegated_memory, caps.delegated_pids, caps.delegated_cpu, caps.delegated_io
        )?;
        writeln!(f, "memory.reclaim          {}", tool(caps.memory_reclaim))?;
        writeln!(f, "PSI                     {}", tool(caps.psi))?;
        match &self.admission_memory {
            Ok(memory)
                if memory.available.bound == vivarium_core::admission::MemoryBound::Unavailable =>
            {
                writeln!(f, "admission memory        unavailable")?;
            }
            Ok(memory) => {
                writeln!(
                    f,
                    "admission memory        {} bytes (bound by {})",
                    memory.available.bytes, memory.available.bound
                )?;
                writeln!(
                    f,
                    "admission total         {} bytes (bound by {})",
                    memory.total.bytes, memory.total.bound
                )?;
                if let Some(reason) = &memory.cgroup_fallback_reason {
                    writeln!(f, "admission fallback      {reason}")?;
                }
            }
            Err(error) => writeln!(f, "admission memory        unavailable ({error})")?,
        }
        writeln!(f, "tmux                    {}", tool(self.tmux))?;
        writeln!(f, "git                     {}", tool(self.git))?;
        writeln!(f, "inside git repo         {}", tool(self.repo))?;
        writeln!(
            f,
            "process control         {}",
            if caps.delegated_memory {
                "cgroup v2"
            } else {
                "process groups"
            }
        )?;
        if let Some(socket) = self.socket {
            writeln!(f, "daemon socket           {}", tool(socket))?;
        }
        for id in &self.degraded_agents {
            writeln!(f, "agent {id}             delegated control degraded")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vivarium_core::HostMemory;

    #[test]
    fn doctor_reports_the_source_of_both_memory_bounds() {
        let report = DoctorReport {
            caps: vivarium_core::Capabilities {
                cgroup2: true,
                psi: true,
                ..Default::default()
            },
            admission_memory: Ok(Admission::new(AdmissionConfig::default())
                .check_memory(
                    &HostMemory {
                        total: 16_384,
                        available: 8192,
                        swap_total: 0,
                        swap_free: 0,
                    }
                    .into(),
                    None,
                )
                .into_bounds()),
            min_available_bytes: Some(8192),
            git: true,
            tmux: false,
            repo: true,
            socket: Some(true),
            daemon_verified: true,
            degraded_agents: vec![AgentId("a3f2".into())],
        };
        assert_eq!(
            report.to_string(),
            concat!(
                "cgroup v2               available\n",
                "delegated (mem/pids/cpu/io) false/false/false/false\n",
                "memory.reclaim          unavailable\n",
                "PSI                     available\n",
                "admission memory        8192 bytes (bound by MemAvailable)\n",
                "admission total         16384 bytes (bound by MemTotal)\n",
                "tmux                    unavailable\n",
                "git                     available\n",
                "inside git repo         available\n",
                "process control         process groups\n",
                "daemon socket           available\n",
                "agent a3f2             delegated control degraded\n",
            )
        );
    }
}
