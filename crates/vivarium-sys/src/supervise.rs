//! Supervisor exit-status file (SP-4, ARCH §2.4/§3, MASTER_SPEC R-6/S-1).
//!
//! When the pane supervisor reaps its workload it writes this file into the
//! agent's private runtime directory, before the legacy `exited` marker. The
//! daemon's recovery paths reach it through `LinuxPlatform::agent_exit_code`
//! (monitor sweep and launch completion both call `Backend::exit_code`):
//! the file is trusted only when generation, boot_id and the root
//! pid/start-ticks all match the launch receipt tied to the DB record, and
//! it is removed once consumed. A missing file is exactly the v0.1 path
//! (the `exited` raw-status file); a mismatched, stale or corrupt file is
//! ignored with a diagnostic and never trusted for a kill or a completion.

use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use vivarium_core::PlatformError;

use crate::{io_error, other};

/// File name of the supervisor status file inside the agent runtime dir.
pub const STATUS_FILE: &str = "supervisor-status.json";
/// Daemon-to-platform generation handoff file: the daemon writes the
/// persisted launch generation here (inside the slot dir it already owns)
/// after `register_launch`, and the platform copies it into the GO file for
/// the supervisor and then deletes it.
pub const GENERATION_HANDOFF: &str = "generation-handoff";
const MAX_STATUS_BYTES: u64 = 64 * 1024;

/// The supervisor's exit record for one workload run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorStatus {
    /// Launch generation (persisted launch seq when the daemon handed it
    /// over, otherwise the slot generation minted at prepare time).
    pub generation: u64,
    /// Boot id the run was recorded under.
    pub boot_id: String,
    /// Pane (root) PID: `OwnershipRecord.root_pid` in the DB.
    pub root_pid: u32,
    /// /proc start ticks of the root/pane process.
    pub root_start_ticks: u64,
    /// Workload child PID spawned by the supervisor.
    pub workload_pid: u32,
    /// /proc start ticks of the workload child, when captured.
    pub workload_start_ticks: Option<u64>,
    /// Exit code when the workload exited normally.
    pub exit_code: Option<i32>,
    /// Terminating signal when the workload was signalled.
    pub signal: Option<i32>,
    /// Raw wait status, kept so the v0.1 conversion (exit code, or
    /// 128 + signal) stays byte-identical.
    pub raw_status: i32,
    /// Epoch seconds when the supervisor recorded the exit.
    pub ended_at: i64,
}

impl SupervisorStatus {
    /// Metric value the daemon records for this exit (v0.1 conversion).
    pub fn metric(&self) -> Option<i32> {
        match (self.exit_code, self.signal) {
            (Some(code), None) => Some(code),
            (None, Some(signal)) => Some(128 + signal),
            _ => None,
        }
    }
}

/// Identity a status file must match before it is trusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedIdentity {
    pub generation: u64,
    pub boot_id: String,
    pub root_pid: u32,
    pub root_start_ticks: u64,
    pub workload_pid: Option<u32>,
    pub workload_start_ticks: Option<u64>,
}

/// Result of reading the status file. Never an error: recovery must not
/// block on this file (missing/stale/corrupt all fall back to v0.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusRead {
    Matched(Box<SupervisorStatus>),
    Missing,
    Ignored(String),
}

pub fn status_path(dir: &Path) -> PathBuf {
    dir.join(STATUS_FILE)
}

pub fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Build a status record from a raw wait status and the run identity.
pub fn from_wait_status(
    generation: u64,
    boot_id: String,
    root_pid: u32,
    root_start_ticks: u64,
    workload_pid: u32,
    workload_start_ticks: Option<u64>,
    raw_status: i32,
    ended_at: i64,
) -> SupervisorStatus {
    let (exit_code, signal) = if libc::WIFEXITED(raw_status) {
        (Some(libc::WEXITSTATUS(raw_status)), None)
    } else if libc::WIFSIGNALED(raw_status) {
        (None, Some(libc::WTERMSIG(raw_status)))
    } else {
        (None, None)
    };
    SupervisorStatus {
        generation,
        boot_id,
        root_pid,
        root_start_ticks,
        workload_pid,
        workload_start_ticks,
        exit_code,
        signal,
        raw_status,
        ended_at,
    }
}

/// Write the status file atomically (tmp file in the same dir, fsync,
/// rename; 0600 via `crate::atomic_write`). Refuses to replace a symlink.
pub fn write_status(dir: &Path, status: &SupervisorStatus) -> Result<(), PlatformError> {
    let path = status_path(dir);
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        if metadata.file_type().is_symlink() {
            return Err(other(format!(
                "refusing symlinked supervisor status at {}",
                path.display()
            )));
        }
    }
    let bytes = serde_json::to_vec(status).map_err(other)?;
    crate::atomic_write(&path, &bytes)
}

/// Read and validate the status file against `expected`. A matched file is
/// left in place; use [`consume_status`] to remove it after use.
pub fn read_status(dir: &Path, expected: &ExpectedIdentity) -> StatusRead {
    let path = status_path(dir);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return StatusRead::Missing,
        Err(e) => return StatusRead::Ignored(format!("supervisor status unreadable: {e}")),
    };
    if metadata.file_type().is_symlink() {
        return StatusRead::Ignored("supervisor status is a symlink".into());
    }
    if !metadata.is_file() {
        return StatusRead::Ignored("supervisor status is not a regular file".into());
    }
    if metadata.len() > MAX_STATUS_BYTES {
        return StatusRead::Ignored("supervisor status is too large".into());
    }
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return StatusRead::Missing,
        Err(e) => {
            return StatusRead::Ignored(format!(
                "supervisor status unreadable: {}",
                io_error(&path, e)
            ))
        }
    };
    let mut bytes = Vec::new();
    if let Err(e) = file.read_to_end(&mut bytes) {
        return StatusRead::Ignored(format!("supervisor status unreadable: {e}"));
    }
    let status: SupervisorStatus = match serde_json::from_slice(&bytes) {
        Ok(status) => status,
        Err(e) => return StatusRead::Ignored(format!("corrupt supervisor status: {e}")),
    };
    if let Err(diagnostic) = validate(&status, expected) {
        return StatusRead::Ignored(diagnostic);
    }
    StatusRead::Matched(Box::new(status))
}

/// Read a matched status file and remove it, so it is consumed exactly
/// once. Removal is best-effort: a leftover file stays identity-checked.
pub fn consume_status(dir: &Path, expected: &ExpectedIdentity) -> StatusRead {
    match read_status(dir, expected) {
        StatusRead::Matched(status) => {
            let _ = fs::remove_file(status_path(dir));
            StatusRead::Matched(status)
        }
        other => other,
    }
}

fn validate(status: &SupervisorStatus, expected: &ExpectedIdentity) -> Result<(), String> {
    if status.generation != expected.generation {
        return Err(format!(
            "supervisor status generation mismatch: file {} != row {}",
            status.generation, expected.generation
        ));
    }
    if status.boot_id != expected.boot_id {
        return Err("supervisor status boot_id mismatch".into());
    }
    if status.root_pid != expected.root_pid || status.root_start_ticks != expected.root_start_ticks
    {
        return Err("supervisor status root pid/start-ticks mismatch".into());
    }
    if let Some(pid) = expected.workload_pid {
        if status.workload_pid != pid {
            return Err("supervisor status workload pid mismatch".into());
        }
    }
    if let (Some(want), Some(got)) = (expected.workload_start_ticks, status.workload_start_ticks) {
        if want != got {
            return Err("supervisor status workload start-ticks mismatch".into());
        }
    }
    // The stored outcome must agree with the raw wait status; a forged or
    // torn record that disagrees is corrupt, never trusted.
    let rebuilt = from_wait_status(
        status.generation,
        status.boot_id.clone(),
        status.root_pid,
        status.root_start_ticks,
        status.workload_pid,
        status.workload_start_ticks,
        status.raw_status,
        status.ended_at,
    );
    if rebuilt.exit_code != status.exit_code || rebuilt.signal != status.signal {
        return Err("corrupt supervisor status: outcome disagrees with raw status".into());
    }
    if status.exit_code.is_none() && status.signal.is_none() {
        return Err("corrupt supervisor status: no exit code or signal".into());
    }
    Ok(())
}

/// Owner-only check used by tests and diagnostics (the dir itself is 0700,
/// the file is written 0600 by `atomic_write`).
#[allow(dead_code)]
fn owner_only(metadata: &fs::Metadata) -> bool {
    metadata.uid() == crate::uid() && metadata.mode() & 0o077 == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn sample(generation: u64) -> SupervisorStatus {
        // raw status for exit code 7.
        from_wait_status(
            generation,
            "boot-1".into(),
            100,
            5000,
            101,
            Some(5010),
            7 << 8,
            1_700_000_000,
        )
    }

    fn expected(generation: u64) -> ExpectedIdentity {
        ExpectedIdentity {
            generation,
            boot_id: "boot-1".into(),
            root_pid: 100,
            root_start_ticks: 5000,
            workload_pid: Some(101),
            workload_start_ticks: Some(5010),
        }
    }

    #[test]
    fn atomic_write_is_0600_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let status = sample(3);
        write_status(dir.path(), &status).unwrap();
        let metadata = fs::symlink_metadata(status_path(dir.path())).unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o600, "status file must be 0600");
        assert!(owner_only(&metadata));
        match read_status(dir.path(), &expected(3)) {
            StatusRead::Matched(read) => {
                assert_eq!(*read, status);
                assert_eq!(read.metric(), Some(7));
            }
            other => panic!("expected matched, got {other:?}"),
        }
    }

    #[test]
    fn symlink_is_refused_on_write_and_ignored_on_read() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.json");
        fs::write(&target, b"{}").unwrap();
        std::os::unix::fs::symlink(&target, status_path(dir.path())).unwrap();
        let err = write_status(dir.path(), &sample(1)).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        // The symlink target is untouched by the refused write.
        assert_eq!(fs::read(&target).unwrap(), b"{}");
        match read_status(dir.path(), &expected(1)) {
            StatusRead::Ignored(diag) => assert!(diag.contains("symlink"), "{diag}"),
            other => panic!("expected ignored symlink, got {other:?}"),
        }
    }

    #[test]
    fn matching_file_is_consumed_once() {
        let dir = tempfile::tempdir().unwrap();
        write_status(dir.path(), &sample(9)).unwrap();
        match consume_status(dir.path(), &expected(9)) {
            StatusRead::Matched(read) => assert_eq!(read.metric(), Some(7)),
            other => panic!("expected matched, got {other:?}"),
        }
        assert!(!status_path(dir.path()).exists(), "consumed file removed");
        // Duplicate completion (status file + reaper both report): the
        // second read is Missing, so the caller falls back to the v0.1
        // `exited` file exactly once instead of trusting a stale record.
        assert_eq!(
            consume_status(dir.path(), &expected(9)),
            StatusRead::Missing
        );
    }

    #[test]
    fn mismatched_generation_boot_id_and_ticks_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        write_status(dir.path(), &sample(5)).unwrap();

        // Stale generation from an earlier run of the same agent.
        match read_status(dir.path(), &expected(4)) {
            StatusRead::Ignored(diag) => assert!(diag.contains("generation"), "{diag}"),
            other => panic!("expected ignored stale generation, got {other:?}"),
        }
        let mut wrong_boot = expected(5);
        wrong_boot.boot_id = "boot-2".into();
        match read_status(dir.path(), &wrong_boot) {
            StatusRead::Ignored(diag) => assert!(diag.contains("boot_id"), "{diag}"),
            other => panic!("expected ignored boot mismatch, got {other:?}"),
        }
        let mut wrong_ticks = expected(5);
        wrong_ticks.root_start_ticks = 9999;
        match read_status(dir.path(), &wrong_ticks) {
            StatusRead::Ignored(diag) => {
                assert!(diag.contains("root pid/start-ticks"), "{diag}")
            }
            other => panic!("expected ignored ticks mismatch, got {other:?}"),
        }
        let mut wrong_workload_ticks = expected(5);
        wrong_workload_ticks.workload_start_ticks = Some(1);
        match read_status(dir.path(), &wrong_workload_ticks) {
            StatusRead::Ignored(diag) => assert!(diag.contains("workload"), "{diag}"),
            other => panic!("expected ignored workload ticks, got {other:?}"),
        }
        // Ignored files are not consumed.
        assert!(status_path(dir.path()).exists());
    }

    #[test]
    fn corrupt_and_missing_files_are_not_trusted() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_status(dir.path(), &expected(1)), StatusRead::Missing);

        fs::write(status_path(dir.path()), b"not json").unwrap();
        match read_status(dir.path(), &expected(1)) {
            StatusRead::Ignored(diag) => assert!(diag.contains("corrupt"), "{diag}"),
            other => panic!("expected ignored corrupt, got {other:?}"),
        }

        // Valid JSON whose outcome disagrees with its raw status is corrupt.
        let mut forged = sample(1);
        forged.exit_code = Some(0);
        let bytes = serde_json::to_vec(&forged).unwrap();
        fs::write(status_path(dir.path()), bytes).unwrap();
        match read_status(dir.path(), &expected(1)) {
            StatusRead::Ignored(diag) => assert!(diag.contains("corrupt"), "{diag}"),
            other => panic!("expected ignored forged, got {other:?}"),
        }
    }

    #[test]
    fn signal_exit_decodes_like_the_v01_metric() {
        // Raw wait status for death by SIGKILL (9) is the signal number.
        let status = from_wait_status(1, "boot".into(), 10, 20, 11, Some(21), 9, 42);
        assert_eq!(status.signal, Some(9));
        assert_eq!(status.exit_code, None);
        assert_eq!(status.metric(), Some(128 + 9));
    }
}
