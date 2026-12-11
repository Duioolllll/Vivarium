//! Checkpoint create/publish and the registration trait.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use vivarium_core::{AgentId, PlatformError};

use crate::{checked_input, io_error, other, GIT_WORKTREE_TIMEOUT};

use super::{
    checked_worktree, git, git_text, index_git, listed_untracked, nul_fields, text, IndexLock,
    Managed, Scratch,
};

/// The daemon reserves a number and records the expected object before Git
/// publishes the ref. Both callbacks run under the checkpoint lock.
pub trait CheckpointRegistration {
    fn reserved(&self) -> Result<Option<(u64, String)>, PlatformError> {
        Ok(None)
    }

    fn prepare(&self, minimum: u64, commit: &str) -> Result<u64, PlatformError>;
    fn complete(&self, number: u64) -> Result<(), PlatformError>;
}

pub(super) struct Unregistered;

impl CheckpointRegistration for Unregistered {
    fn prepare(&self, minimum: u64, _: &str) -> Result<u64, PlatformError> {
        Ok(minimum)
    }

    fn complete(&self, _: u64) -> Result<(), PlatformError> {
        Ok(())
    }
}

/// Reconcile database rows with refs while excluding checkpoint publishers.
pub fn reconcile_checkpoints(
    worktree: &Path,
    agent: &AgentId,
    reconcile: impl FnOnce(&BTreeMap<u64, String>) -> Result<(), PlatformError>,
) -> Result<(), PlatformError> {
    let worktree = Managed::open(worktree, agent)?;
    let _lock = worktree.lock_checkpoints()?;
    let refs = checkpoint_refs(&worktree.path, agent)?;
    reconcile(&refs)
}

pub(super) fn checkpoint_refs(
    path: &Path,
    agent: &AgentId,
) -> Result<BTreeMap<u64, String>, PlatformError> {
    let prefix = ref_prefix(agent);
    let output = text(git(path).args([
        "for-each-ref",
        "--format=%(refname)%00%(objectname)%00%(symref)%00%(objecttype)%00%(committeremail)%00%(subject)",
        &format!("refs/vivarium/{agent}/"),
    ]))?;
    Ok(output
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(6, '\0');
            let suffix = fields.next()?.strip_prefix(&prefix)?;
            let number: u64 = suffix.parse().ok()?;
            let commit = fields.next()?;
            // Older Vivarium versions also used this namespace and commit identity.
            if number != 0
                && number.to_string() == suffix
                && fields.next()?.is_empty()
                && fields.next()? == "commit"
                && fields.next()? == "<vivarium@localhost>"
                && fields.next()? == "Vivarium checkpoint"
            {
                Some((number, commit.to_owned()))
            } else {
                None
            }
        })
        .collect())
}

// Git can outlive the daemon. Keep recovery excluded until the subprocess
// releases its inherited copy of the lock.
pub(super) fn hold_checkpoint_lock(command: &mut Command, lock: &File) {
    let fd = lock.as_raw_fd();
    // SAFETY: the hook only calls async-signal-safe fcntl on the live descriptor.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Save the working files, the staged tree and listed untracked files. Returns
/// the checkpoint number. The agent's index and both branch tips are preserved.
pub fn snapshot(
    worktree: &Path,
    agent: &AgentId,
    copy_untracked: &[String],
) -> Result<u64, PlatformError> {
    snapshot_registered(worktree, agent, copy_untracked, &Unregistered)
}

pub fn snapshot_registered(
    worktree: &Path,
    agent: &AgentId,
    copy_untracked: &[String],
    registration: &dyn CheckpointRegistration,
) -> Result<u64, PlatformError> {
    let worktree = Managed::open(worktree, agent)?;
    let index = IndexLock::take(&worktree)?;
    let checkpoint = save(&worktree, agent, copy_untracked, &index, registration)?;
    index.release()?;
    Ok(checkpoint.number)
}
pub(super) struct Checkpoint {
    pub(super) number: u64,
    pub(super) tree: String,
}

pub(super) fn save(
    worktree: &Managed,
    agent: &AgentId,
    copy_untracked: &[String],
    index_lock: &IndexLock,
    registration: &dyn CheckpointRegistration,
) -> Result<Checkpoint, PlatformError> {
    let path = &worktree.path;
    let head = text(git(path).args(["rev-parse", "--verify", "HEAD^{commit}"]))?;
    let scratch = Scratch::new(&worktree.gitdir)?;
    let index = scratch.0.join("index");
    match fs::copy(worktree.gitdir.join("index"), &index) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            checked_worktree(index_git(path, &index).args(["read-tree", &head]))?;
        }
        Err(err) => return Err(io_error(&index, err)),
    }
    let staged = git_text(checked_worktree(
        index_git(path, &index).args(["write-tree"]),
    )?)?;
    let staged_commit = commit_tree(path, &staged, &[&head], "Vivarium staged files")?;
    let tracked_index =
        checked_worktree(index_git(path, &index).args(["ls-files", "--cached", "-z"]))?.stdout;
    let tracked_head =
        checked_worktree(git(path).args(["ls-tree", "-r", "--name-only", "-z", &head]))?.stdout;
    let untracked = listed_untracked(path, copy_untracked)?;
    let mut paths: BTreeSet<Vec<u8>> = nul_fields(&tracked_index)
        .chain(nul_fields(&tracked_head))
        .map(<[u8]>::to_vec)
        .collect();
    paths.extend(
        untracked
            .iter()
            .map(|path| path.as_os_str().as_bytes().to_vec()),
    );
    let input: Vec<_> = paths
        .into_iter()
        .flat_map(|path| path.into_iter().chain([0]))
        .collect();
    let mut update = index_git(path, &index);
    update.args([
        "update-index",
        "--add",
        "--remove",
        "--replace",
        "-z",
        "--stdin",
    ]);
    checked_input(&mut update, GIT_WORKTREE_TIMEOUT, &input)?;
    let tree = git_text(checked_worktree(index_git(path, &index).arg("write-tree"))?)?;
    let commit = commit_tree(path, &tree, &[&head, &staged_commit], "Vivarium checkpoint")?;

    let prefix = ref_prefix(agent);
    let output = text(git(path).args([
        "for-each-ref",
        "--format=%(refname)",
        &format!("refs/vivarium/{agent}/"),
    ]))?;
    let minimum = output
        .lines()
        .filter_map(|refer| refer.strip_prefix(&prefix)?.parse::<u64>().ok())
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| other("checkpoint number overflow"))?;
    let number = registration.prepare(minimum, &commit)?;
    publish_checkpoint(path, agent, index_lock, number, &commit)?;
    registration.complete(number)?;
    Ok(Checkpoint { number, tree })
}

pub(super) fn publish_checkpoint(
    path: &Path,
    agent: &AgentId,
    index_lock: &IndexLock,
    number: u64,
    commit: &str,
) -> Result<(), PlatformError> {
    let reference = format!("{}{number}", ref_prefix(agent));
    let mut cmd = git(path);
    hold_checkpoint_lock(&mut cmd, &index_lock.checkpoints);
    checked_worktree(cmd.args(["update-ref", "--no-deref", &reference, commit, ""]))?;
    Ok(())
}

pub(super) fn commit_tree(
    path: &Path,
    tree: &str,
    parents: &[&str],
    message: &str,
) -> Result<String, PlatformError> {
    let mut cmd = git(path);
    cmd.env("GIT_AUTHOR_NAME", "Vivarium")
        .env("GIT_AUTHOR_EMAIL", "vivarium@localhost")
        .env("GIT_COMMITTER_NAME", "Vivarium")
        .env("GIT_COMMITTER_EMAIL", "vivarium@localhost")
        .args(["-c", "commit.gpgsign=false", "commit-tree", tree]);
    for parent in parents {
        cmd.args(["-p", parent]);
    }
    git_text(checked_worktree(cmd.args(["-m", message]))?)
}

pub(super) fn ref_prefix(agent: &AgentId) -> String {
    format!("refs/vivarium/{agent}/cp-")
}
