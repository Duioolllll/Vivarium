//! Worktree creation and setup verification.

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
    checked, io_error, lock_with_timeout, other, read_json, run_bounded, validate_id, write_json,
    GIT_METADATA_TIMEOUT, GIT_WORKTREE_TIMEOUT,
};

use super::{
    checked_worktree, copy_file, ensure_dirs, exclude, git, listed_untracked, output_path, text,
    Managed,
};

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

pub(super) fn verify_setup(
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
pub(super) struct SetupIdentity {
    agent: AgentId,
    branch: String,
    path: OsString,
    dev: u64,
    ino: u64,
}

pub(super) fn setup_identity(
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

pub(super) fn completed_setup(
    worktree: &Managed,
    identity: &SetupIdentity,
) -> Result<bool, PlatformError> {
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

pub(super) fn require_checkout_index(worktree: &Managed) -> Result<(), PlatformError> {
    let index = worktree.gitdir.join("index");
    if !fs::symlink_metadata(&index).is_ok_and(|meta| meta.is_file()) {
        return Err(incomplete_checkout(worktree));
    }
    Ok(())
}

pub(super) fn incomplete_checkout(worktree: &Managed) -> PlatformError {
    other(format!(
        "tracked checkout is incomplete or has changes at {}",
        worktree.path.display()
    ))
}

pub(super) fn complete_setup(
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

pub(super) fn verify_setup_directory(
    path: &Path,
    identity: &SetupIdentity,
) -> Result<(), PlatformError> {
    let meta = fs::symlink_metadata(path).map_err(|e| io_error(path, e))?;
    if !meta.is_dir() || (meta.dev(), meta.ino()) != (identity.dev, identity.ino) {
        return Err(worktree_mismatch(path));
    }
    Ok(())
}

pub(super) fn worktree_mismatch(path: &Path) -> PlatformError {
    other(format!("worktree identity mismatch at {}", path.display()))
}

pub(super) fn git_common_dir(root: &Path) -> Result<PathBuf, PlatformError> {
    output_path(git(root).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]))
}

pub(super) fn worktree_registered(
    root: &Path,
    path: &Path,
    branch: &str,
) -> Result<bool, PlatformError> {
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
