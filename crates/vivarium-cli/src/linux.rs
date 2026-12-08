use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use vivarium_core::gate::{BuildCgroup, BuildUsage};
use vivarium_core::{AgentId, Metric, OwnershipRecord, Platform, PlatformError};
use vivarium_daemon::{Backend, Client, Launch, Paths};
use vivarium_sys::{worktree, LinuxPlatform};

pub struct Linux(LinuxPlatform);

impl Linux {
    pub fn new(runtime: &Path) -> Result<Self> {
        Ok(Self(
            LinuxPlatform::new(runtime.join("p"))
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
        Ok(self.0.register_ownership(record.clone())?)
    }

    fn exited(&self, record: &OwnershipRecord) -> Result<bool> {
        Ok(self.0.agent_exited(record)?)
    }

    fn exit_code(&self, record: &OwnershipRecord) -> Metric<i32> {
        self.0
            .agent_exit_code(record)
            .unwrap_or(Metric::Unavailable)
    }

    fn snapshot(&self, record: &OwnershipRecord, copy: &[String]) -> Result<u64> {
        Ok(worktree::snapshot(&record.worktree, &record.agent, copy)?)
    }

    fn restore(
        &self,
        worktree: &Path,
        id: &AgentId,
        cp: u64,
        copy: &[String],
        persist: impl FnOnce(u64) -> Result<()>,
    ) -> Result<u64> {
        Ok(worktree::restore_with_registration(
            worktree,
            id,
            cp,
            copy,
            |saved| {
                persist(saved)
                    .map_err(|_| PlatformError::Other("checkpoint registration failed".into()))
            },
        )?)
    }

    fn swap_room(&self, record: &OwnershipRecord) -> Metric<u64> {
        self.0.swap_room(&record.agent)
    }

    fn clear_cpu_max(&self, record: &OwnershipRecord) -> Result<()> {
        Ok(self.0.clear_cpu_max(&record.agent)?)
    }

    fn set_io_weight(&self, record: &OwnershipRecord, value: Option<u32>) -> Result<()> {
        Ok(self.0.set_io_weight(&record.agent, value)?)
    }

    fn admission_usage(&self, record: &OwnershipRecord) -> Metric<u64> {
        self.0
            .admission_usage(record)
            .unwrap_or(Metric::Unavailable)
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

pub fn doctor() -> Result<()> {
    let (caps, admission_memory) = vivarium_sys::doctor::report();
    let installed = |name| {
        Command::new(name)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    let tool = |available| {
        if available {
            "available"
        } else {
            "unavailable"
        }
    };
    let tmux = Command::new("tmux")
        .arg("-V")
        .output()
        .is_ok_and(|o| o.status.success());
    let git = installed("git");
    let repo = git
        && Command::new("git")
            .args(["rev-parse", "--is-inside-work-tree"])
            .output()
            .is_ok_and(|output| output.status.success() && output.stdout == b"true\n");
    println!("cgroup v2               {}", tool(caps.cgroup2));
    println!(
        "delegated (mem/pids/cpu/io) {}/{}/{}/{}",
        caps.delegated_memory, caps.delegated_pids, caps.delegated_cpu, caps.delegated_io
    );
    println!("memory.reclaim          {}", tool(caps.memory_reclaim));
    println!("PSI                     {}", tool(caps.psi));
    match admission_memory {
        Ok(memory) => println!(
            "admission memory        {} bytes (bound by {})",
            memory.bytes, memory.bound
        ),
        Err(error) => println!("admission memory        unavailable ({error})"),
    }
    println!("tmux                    {}", tool(tmux));
    println!("git                     {}", tool(git));
    println!("inside git repo         {}", tool(repo));
    println!(
        "process control         {}",
        if caps.delegated_memory {
            "cgroup v2"
        } else {
            "process groups"
        }
    );
    if let Ok(paths) = Paths::from_env() {
        let client = Client::connect(&paths.socket);
        println!("daemon socket           {}", tool(client.is_ok()));
        if let Ok(mut client) = client {
            #[derive(serde::Deserialize)]
            struct Doctor {
                #[serde(default)]
                degraded_agents: Vec<AgentId>,
            }
            if let Ok(status) = client.call::<Doctor>("doctor", serde_json::json!({})) {
                for id in status.degraded_agents {
                    println!("agent {id}             delegated control degraded");
                }
            }
        }
    }
    Ok(())
}
