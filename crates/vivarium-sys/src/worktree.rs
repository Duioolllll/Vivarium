//! Git worktrees and checkpoints for Vivarium agents.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use vivarium_core::{AgentId, PlatformError};

use crate::{
    checked, io_error, lock_with_timeout, other, read_json, run_bounded,
    validate_id, write_json, GIT_METADATA_TIMEOUT, GIT_WORKTREE_TIMEOUT,
};

#[cfg(test)]
use crate::{ownership, procfs};

mod exclude;

mod checkpoint;
mod copy;
mod index_lock;
mod restore;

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
use checkpoint::{
    Checkpoint, Unregistered, checkpoint_refs, hold_checkpoint_lock, publish_checkpoint,
    ref_prefix, save,
};
use index_lock::{IndexLock, Managed, sync_path};
#[cfg(test)]
use index_lock::{IndexOwner, recover_index_lock, stage_index_lock};

const WORKTREE_LOCK_TIMEOUT: Duration = Duration::from_secs(60);
const SETUP_MARKER: &str = "vivarium-setup.json";

pub fn create(
    repo: &Path,
    agent: &AgentId,
    copy_untracked: &[String],
) -> Result<PathBuf, PlatformError> {
    validate_id(agent)?;
    let root = output_path(git(repo).args(["rev-parse", "--show-toplevel"]))?;
    let base = text(git(&root).args(["rev-parse", "--verify", "HEAD^{commit}"]))?;
    let branch = format!("vivarium/{agent}");
    let branch_ref = format!("refs/heads/{branch}");
    let common = git_common_dir(&root)?;
    let _guard = lock_with_timeout(
        &common.join("vivarium-worktrees.lock"),
        WORKTREE_LOCK_TIMEOUT,
    )?;
    let status = run_bounded(
        git(&root).args(["show-ref", "--verify", "--quiet", &branch_ref]),
        GIT_METADATA_TIMEOUT,
    )?
    .status;
    let existing_branch = match status.code() {
        Some(1) => false,
        Some(0) => true,
        _ => return Err(other(format!("could not check branch {branch}: {status}"))),
    };
    if let Err(error) = exclude::update(&common) {
        eprintln!("vivarium: warning: could not update Git exclusions: {error}");
    }
    let parent = ensure_dirs(&root, Path::new(".vivarium/worktrees"))?;
    let path = parent.join(&agent.0);
    let registered = worktree_registered(&root, &path, &branch_ref)?;
    match fs::symlink_metadata(&path) {
        Ok(meta) if registered && meta.is_dir() => {
            let (managed, identity) = setup_identity(&path, agent, &branch_ref, &common)?;
            if !completed_setup(&managed, &identity)? {
                let files = listed_untracked(&root, copy_untracked)?;
                complete_setup(&root, &managed, &identity, &files)?;
            }
            return Ok(path);
        }
        Ok(_) => {
            return Err(other(format!(
                "worktree already exists at {}",
                path.display()
            )))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound && !registered => {}
        Err(err) => return Err(io_error(&path, err)),
    }
    let paths = listed_untracked(&root, copy_untracked)?;
    let mut add = git(&root);
    add.args(["-c", "core.hooksPath=/dev/null", "worktree", "add"]);
    if existing_branch {
        if text(git(&root).args(["rev-parse", "--verify", &branch_ref]))? != base {
            return Err(other(format!(
                "branch {branch} differs from the repository base {base}"
            )));
        }
        add.arg("--").arg(&path).arg(&branch);
    } else {
        add.args(["-b", &branch, "--"]).arg(&path).arg(&base);
    }
    checked_worktree(&mut add)?;
    let (managed, identity) = setup_identity(&path, agent, &branch_ref, &common)?;
    complete_setup(&root, &managed, &identity, &paths)?;
    Ok(path)
}

/// Check a persisted worktree's Git registration and completed setup identity.
pub fn verify_for_agent(repo: &Path, agent: &AgentId, path: &Path) -> Result<(), PlatformError> {
    verify_setup(repo, agent, path, false)
}

/// Verify a worktree that Vivarium's state database recorded as created.
/// Permit marker adoption only for a legacy row without a recorded requirement.
pub fn verify_persisted(
    repo: &Path,
    agent: &AgentId,
    path: &Path,
    setup_required: bool,
) -> Result<(), PlatformError> {
    verify_setup(repo, agent, path, !setup_required)
}

fn verify_setup(
    repo: &Path,
    agent: &AgentId,
    path: &Path,
    adopt_legacy: bool,
) -> Result<(), PlatformError> {
    validate_id(agent)?;
    let root = output_path(git(repo).args(["rev-parse", "--show-toplevel"]))?;
    let branch = format!("refs/heads/vivarium/{agent}");
    if path != root.join(".vivarium/worktrees").join(&agent.0)
        || !worktree_registered(&root, path, &branch)?
    {
        return Err(worktree_mismatch(path));
    }
    let (worktree, identity) = setup_identity(path, agent, &branch, &git_common_dir(&root)?)?;
    if !completed_setup(&worktree, &identity)? {
        if adopt_legacy {
            require_checkout_index(&worktree)?;
            return write_json(&worktree.gitdir.join(SETUP_MARKER), &identity);
        }
        return Err(other(format!(
            "worktree setup is incomplete at {}: missing {SETUP_MARKER}",
            path.display()
        )));
    }
    Ok(())
}

#[derive(Deserialize, PartialEq, Serialize)]
struct SetupIdentity {
    agent: AgentId,
    branch: String,
    path: OsString,
    dev: u64,
    ino: u64,
}

fn setup_identity(
    path: &Path,
    agent: &AgentId,
    branch: &str,
    common: &Path,
) -> Result<(Managed, SetupIdentity), PlatformError> {
    let meta = fs::symlink_metadata(path).map_err(|e| io_error(path, e))?;
    if !meta.is_dir() {
        return Err(worktree_mismatch(path));
    }
    let worktree = Managed::open(path, agent)?;
    if worktree.path != path
        || git_common_dir(path)? != common
        || worktree.gitdir.parent() != Some(common.join("worktrees").as_path())
    {
        return Err(worktree_mismatch(path));
    }
    let backlink = worktree.gitdir.join("gitdir");
    let target = fs::read(&backlink).map_err(|e| io_error(&backlink, e))?;
    let target = OsStr::from_bytes(target.strip_suffix(b"\n").unwrap_or(&target));
    let target = worktree.gitdir.join(target);
    if fs::canonicalize(&target).map_err(|e| io_error(&target, e))? != path.join(".git") {
        return Err(worktree_mismatch(path));
    }
    Ok((
        worktree,
        SetupIdentity {
            agent: agent.clone(),
            branch: branch.to_owned(),
            path: path.as_os_str().to_owned(),
            dev: meta.dev(),
            ino: meta.ino(),
        },
    ))
}

fn completed_setup(worktree: &Managed, identity: &SetupIdentity) -> Result<bool, PlatformError> {
    let marker = worktree.gitdir.join(SETUP_MARKER);
    match fs::symlink_metadata(&marker) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err(worktree_mismatch(&worktree.path)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(io_error(&marker, err)),
    }
    let recorded: SetupIdentity = read_json(&marker)?;
    if recorded != *identity {
        return Err(worktree_mismatch(&worktree.path));
    }
    verify_setup_directory(&worktree.path, identity)?;
    Ok(true)
}

fn require_checkout_index(worktree: &Managed) -> Result<(), PlatformError> {
    let index = worktree.gitdir.join("index");
    if !fs::symlink_metadata(&index).is_ok_and(|meta| meta.is_file()) {
        return Err(incomplete_checkout(worktree));
    }
    Ok(())
}

fn incomplete_checkout(worktree: &Managed) -> PlatformError {
    other(format!(
        "tracked checkout is incomplete or has changes at {}",
        worktree.path.display()
    ))
}

fn complete_setup(
    root: &Path,
    worktree: &Managed,
    identity: &SetupIdentity,
    paths: &[PathBuf],
) -> Result<(), PlatformError> {
    let result = (|| {
        require_checkout_index(worktree)?;
        let status = checked(
            git(&worktree.path)
                .args(["status", "--porcelain", "--untracked-files=no"])
                .env("GIT_OPTIONAL_LOCKS", "0"),
            GIT_WORKTREE_TIMEOUT,
        )?;
        if !status.stdout.is_empty() {
            return Err(incomplete_checkout(worktree));
        }
        for file in paths {
            copy_file(root, &worktree.path, file)?;
        }
        verify_setup_directory(&worktree.path, identity)?;
        write_json(&worktree.gitdir.join(SETUP_MARKER), identity)
    })();
    result.map_err(|err| {
        other(format!(
            "could not complete setup at {}: {err}",
            worktree.path.display()
        ))
    })
}

fn verify_setup_directory(path: &Path, identity: &SetupIdentity) -> Result<(), PlatformError> {
    let meta = fs::symlink_metadata(path).map_err(|e| io_error(path, e))?;
    if !meta.is_dir() || (meta.dev(), meta.ino()) != (identity.dev, identity.ino) {
        return Err(worktree_mismatch(path));
    }
    Ok(())
}

fn worktree_mismatch(path: &Path) -> PlatformError {
    other(format!("worktree identity mismatch at {}", path.display()))
}

fn git_common_dir(root: &Path) -> Result<PathBuf, PlatformError> {
    output_path(git(root).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]))
}

fn worktree_registered(root: &Path, path: &Path, branch: &str) -> Result<bool, PlatformError> {
    let output = checked(
        git(root).args(["worktree", "list", "--porcelain", "-z"]),
        GIT_METADATA_TIMEOUT,
    )?;
    let fields: Vec<_> = output.stdout.split(|&byte| byte == 0).collect();
    let expected_path = path.as_os_str().as_bytes();
    let expected_branch = format!("branch {branch}");
    let mut found = false;
    for entry in fields.split(|field| field.is_empty()) {
        let at_path = entry
            .first()
            .and_then(|line| line.strip_prefix(b"worktree "))
            == Some(expected_path);
        let on_branch = entry.contains(&expected_branch.as_bytes());
        if at_path || on_branch {
            if !at_path || !on_branch || found {
                return Err(other(format!(
                    "branch {branch} and worktree {} have conflicting Git registrations",
                    path.display()
                )));
            }
            found = true;
        }
    }
    Ok(found)
}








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
