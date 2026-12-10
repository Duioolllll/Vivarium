//! `ProcessCatalog` for Linux: /proc process identity.

use std::fs;
use std::path::Path;

use vivarium_core::PlatformError;

use crate::{cgroup, other, ownership, procfs};

use super::{DomainId, LinuxBackend, ProcessCatalog, ProcessIdentity, ProcessSignal, domain_abs};

pub(super) fn identity_of(pid: u32) -> Result<Option<ProcessIdentity>, PlatformError> {
    let Some(evidence) = procfs::evidence(pid)? else {
        return Ok(None);
    };
    let uid = fs::read_to_string(Path::new("/proc").join(pid.to_string()).join("status"))
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                let rest = line.strip_prefix("Uid:")?;
                rest.split_whitespace().next()?.parse().ok()
            })
        });
    Ok(Some(ProcessIdentity {
        pid,
        boot_id: ownership::boot_id().unwrap_or_default(),
        start_token: evidence.process.start_ticks.to_string(),
        uid,
        exe: fs::read_link(Path::new("/proc").join(pid.to_string()).join("exe")).ok(),
        domain_rel: evidence.cgroup,
    }))
}

pub(super) fn signal_of(sig: ProcessSignal) -> i32 {
    match sig {
        ProcessSignal::Int => libc::SIGINT,
        ProcessSignal::Term => libc::SIGTERM,
        ProcessSignal::Kill => libc::SIGKILL,
        ProcessSignal::Stop => libc::SIGSTOP,
        ProcessSignal::Cont => libc::SIGCONT,
    }
}


impl ProcessCatalog for LinuxBackend {
    fn boot_id(&self) -> Result<String, PlatformError> {
        ownership::boot_id()
    }

    fn identity(&self, pid: u32) -> Result<Option<ProcessIdentity>, PlatformError> {
        identity_of(pid)
    }

    fn is_same_process(&self, id: &ProcessIdentity) -> Result<bool, PlatformError> {
        Ok(match identity_of(id.pid)? {
            Some(current) => {
                current.start_token == id.start_token
                    && current.boot_id == id.boot_id
                    && id.uid.map_or(true, |uid| current.uid == Some(uid))
            }
            None => false,
        })
    }

    fn descendants(&self, root_pid: u32) -> Result<Vec<ProcessIdentity>, PlatformError> {
        let mut identities = Vec::new();
        for process in procfs::tree(root_pid)? {
            if process.live() {
                if let Ok(Some(identity)) = identity_of(process.pid) {
                    identities.push(identity);
                }
            }
        }
        Ok(identities)
    }

    fn domain_pids(&self, domain: &DomainId) -> Result<Vec<u32>, PlatformError> {
        Ok(cgroup::members(&domain_abs(domain)?)?.into_iter().collect())
    }

    fn signal_process(
        &self,
        id: &ProcessIdentity,
        sig: ProcessSignal,
    ) -> Result<(), PlatformError> {
        if !self.is_same_process(id)? {
            return Err(other(format!(
                "process {} identity mismatch; not signalling",
                id.pid
            )));
        }
        // B7: signal through a pidfd pinned to the verified process
        // (no check-then-kill race on a reused pid number).
        let evidence = procfs::evidence(id.pid)
            .map_err(|e| other(format!("cannot verify process {}: {e}", id.pid)))?
            .ok_or_else(|| {
                other(format!(
                    "process {} identity mismatch; not signalling",
                    id.pid
                ))
            })?;
        crate::ownership::signal(&evidence, signal_of(sig))
    }
}

