//! Git worktrees and checkpoints for Vivarium agents.

#[cfg(test)]
use std::fs;
#[cfg(test)]
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::time::Duration;

#[cfg(test)]
use crate::{read_json, write_json};

#[cfg(test)]
use crate::{ownership, procfs};

mod exclude;

mod checkpoint;
mod copy;
mod index_lock;
mod restore;
mod setup;

use copy::{
    Scratch, checked_worktree, copy_file, ensure_dirs, git, git_text, index_git,
    listed_untracked, nul_fields, output_path, text,
};
pub use checkpoint::{
    CheckpointRegistration, reconcile_checkpoints, snapshot, snapshot_registered,
};
pub use restore::{
    RestoreOutcome, RestorePlan, RestoreUpdate, recover_restore, restore, restore_registered,
    restore_with_registration,
};
pub use setup::{create, verify_for_agent, verify_persisted};
use setup::require_checkout_index;
use checkpoint::{
    Checkpoint, Unregistered, checkpoint_refs, hold_checkpoint_lock, publish_checkpoint,
    ref_prefix, save,
};
use index_lock::{IndexLock, Managed, sync_path};
#[cfg(test)]
use index_lock::{IndexOwner, recover_index_lock, stage_index_lock};










#[cfg(test)]
mod tests {
    use super::copy::safe_relative;
    use super::*;

    fn lock_fixture() -> (tempfile::TempDir, Managed, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let gitdir = dir.path().to_owned();
        let path = gitdir.join("index.lock");
        let marker = gitdir.join("vivarium-index.owner");
        let worktree = Managed {
            path: gitdir.clone(),
            gitdir,
        };
        fs::write(&path, "original index lock").unwrap();
        (dir, worktree, path, marker)
    }

    fn record_owner(path: &Path, marker: &Path, pid: u32, start_ticks: u64) {
        write_json(
            marker,
            &IndexOwner {
                pid,
                start_ticks,
                boot_id: ownership::boot_id().unwrap(),
                lock: (&fs::metadata(path).unwrap()).into(),
                staging_id: None,
            },
        )
        .unwrap();
    }

    fn assert_contended(worktree: &Managed, path: &Path, contents: &str) {
        let Err(error) = IndexLock::take_with_timeout(worktree, Duration::ZERO) else {
            panic!("acquired another process's index lock");
        };
        let error = error.to_string();
        assert!(error.contains(path.to_str().unwrap()), "{error}");
        assert!(
            error.contains("may belong to another git process"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(path).unwrap(), contents);
    }

    #[test]
    fn recovers_a_staged_lock_before_and_after_publication() {
        for publish in [false, true] {
            let (_dir, _worktree, path, marker) = lock_fixture();
            let boot_id = ownership::boot_id().unwrap();
            let (_file, staged) = stage_index_lock(&marker, u32::MAX, 0, boot_id.clone()).unwrap();
            if publish {
                fs::remove_file(&path).unwrap();
                fs::hard_link(&staged, &path).unwrap();
            }

            recover_index_lock(&path, &marker, &boot_id).unwrap();
            if publish {
                assert!(!path.exists());
            } else {
                assert_eq!(fs::read_to_string(&path).unwrap(), "original index lock");
            }
            assert!(!staged.exists());
            assert!(!marker.exists());
        }
    }

    #[test]
    fn keeps_published_lock_if_the_staged_link_is_missing() {
        let (_dir, _worktree, path, marker) = lock_fixture();
        let boot_id = ownership::boot_id().unwrap();
        let (_file, staged) = stage_index_lock(&marker, u32::MAX, 0, boot_id.clone()).unwrap();
        fs::remove_file(&path).unwrap();
        fs::hard_link(&staged, &path).unwrap();
        fs::remove_file(staged).unwrap();

        recover_index_lock(&path, &marker, &boot_id).unwrap();
        assert!(path.exists());
    }

    #[test]
    fn recovers_matching_lock_from_dead_owner() {
        let (_dir, worktree, path, marker) = lock_fixture();
        record_owner(&path, &marker, u32::MAX, 0);
        let lock = IndexLock::take_with_timeout(&worktree, Duration::ZERO).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        let owner: IndexOwner = read_json(&marker).unwrap();
        assert_eq!(owner.pid, std::process::id());
        drop(lock);
        assert!(!marker.exists());
        assert!(!path.exists());
    }

    #[test]
    fn preserves_lock_of_live_owner() {
        let (_dir, worktree, path, marker) = lock_fixture();
        let pid = std::process::id();
        let ticks = procfs::process(pid).unwrap().unwrap().start_ticks;
        record_owner(&path, &marker, pid, ticks);
        assert_contended(&worktree, &path, "original index lock");
        assert!(marker.exists());
    }

    #[test]
    fn clears_dead_marker_and_preserves_replacement_lock() {
        let (_dir, worktree, path, marker) = lock_fixture();
        record_owner(&path, &marker, u32::MAX, 0);
        // Keep the original inode allocated so the replacement cannot reuse it.
        fs::rename(&path, path.with_extension("previous")).unwrap();
        fs::write(&path, "replacement index lock").unwrap();
        assert_contended(&worktree, &path, "replacement index lock");
        assert!(!marker.exists());
    }

    #[test]
    fn preserves_unmarked_index_lock() {
        let (_dir, worktree, path, marker) = lock_fixture();
        assert_contended(&worktree, &path, "original index lock");
        assert!(!marker.exists());
    }

    #[test]
    fn refuses_to_install_or_unlink_a_replacement_index_lock() {
        let (_dir, worktree, path, marker) = lock_fixture();
        fs::remove_file(&path).unwrap();
        let lock = IndexLock::take_with_timeout(&worktree, Duration::ZERO).unwrap();
        let index = worktree.gitdir.join("index");
        let staged = worktree.gitdir.join("staged");
        fs::write(&index, "old index").unwrap();
        fs::write(&staged, "restored index").unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, "foreign lock").unwrap();

        let err = lock.install(&worktree, &staged).unwrap_err();
        assert!(err.to_string().contains("was removed or replaced"), "{err}");
        drop(lock);
        assert_eq!(fs::read_to_string(&path).unwrap(), "foreign lock");
        assert_eq!(fs::read_to_string(&index).unwrap(), "old index");
        assert_eq!(fs::read_to_string(&staged).unwrap(), "restored index");
        assert!(marker.exists());
    }

    #[test]
    fn recovers_lock_when_interrupted_while_staging_or_after_installing_index() {
        for installed in [false, true] {
            let (_dir, worktree, path, marker) = lock_fixture();
            record_owner(&path, &marker, u32::MAX, 0);
            let staged = worktree.gitdir.join("staged");
            fs::write(&staged, "restored index").unwrap();
            let index = worktree.gitdir.join("index");
            if installed {
                sync_path(&staged).unwrap();
                fs::rename(&staged, &index).unwrap();
            }

            recover_index_lock(&path, &marker, &ownership::boot_id().unwrap()).unwrap();
            assert!(!path.exists());
            assert!(!marker.exists());
            assert_eq!(index.exists(), installed);
        }
    }

    #[test]
    fn clears_marker_when_interrupted_after_unlinking_index_lock() {
        let (_dir, worktree, path, marker) = lock_fixture();
        record_owner(&path, &marker, u32::MAX, 0);
        fs::remove_file(&path).unwrap();
        recover_index_lock(&path, &marker, &ownership::boot_id().unwrap()).unwrap();
        assert!(!marker.exists());
        let lock = IndexLock::take_with_timeout(&worktree, Duration::ZERO).unwrap();
        lock.release().unwrap();
        assert!(!path.exists());
        assert!(!marker.exists());
    }

    #[test]
    fn rejects_escape_and_internal_copy_paths() {
        for path in [
            "",
            "/tmp/foo",
            "../foo",
            "some/../foo",
            ".git/config",
            ".vivarium/lock",
            "a/.git/config",
        ] {
            assert!(safe_relative(Path::new(path)).is_err(), "{path}");
        }
        assert!(safe_relative(Path::new("config/.env")).is_ok());
    }

    #[test]
    fn parses_nul_delimited_git_paths() {
        let paths: Vec<_> = nul_fields(b".env\0dir/a\nb\0dash name\0").collect();
        assert_eq!(paths, [b".env".as_slice(), b"dir/a\nb", b"dash name"]);
    }
}
