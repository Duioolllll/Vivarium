//! Restore/recover/checkout application.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use vivarium_core::{AgentId, PlatformError};

use crate::{checked_input, io_error, other, run_bounded, GIT_WORKTREE_TIMEOUT};

use super::{
    checked_worktree, checkpoint_refs, git, git_text, hold_checkpoint_lock, index_git, nul_fields,
    publish_checkpoint, ref_prefix, require_checkout_index, save, sync_path, text, Checkpoint,
    CheckpointRegistration, IndexLock, Managed, Scratch, Unregistered,
};

/// Restore a checkpoint in the agent worktree. Returns the number of the
/// checkpoint made immediately before the restore.
pub fn restore(
    worktree: &Path,
    agent: &AgentId,
    target: u64,
    copy_untracked: &[String],
) -> Result<u64, PlatformError> {
    restore_with_registration(worktree, agent, target, copy_untracked, |_| Ok(()))
}

/// Register the auto-snapshot while holding the worktree locks and before
/// making any changes to the working files or index.
pub fn restore_with_registration(
    worktree: &Path,
    agent: &AgentId,
    target: u64,
    copy_untracked: &[String],
    register: impl FnOnce(u64) -> Result<(), PlatformError>,
) -> Result<u64, PlatformError> {
    restore_inner(
        worktree,
        agent,
        target,
        copy_untracked,
        &Unregistered,
        register,
        None::<fn(RestoreUpdate<'_>) -> Result<(), PlatformError>>,
    )
    .map(|result| result.saved)
}

#[derive(Debug, Clone)]
pub struct RestorePlan {
    pub saved: u64,
    pub before: String,
    pub after: String,
    /// Recorded for journals with durable stage publication.
    pub after_index: Option<String>,
    /// Paths durably reported after checkout, including any staged changes preserved on retry.
    pub checkout_ready: Option<Vec<PathBuf>>,
}

pub enum RestoreUpdate<'a> {
    Prepared(&'a RestorePlan),
    CheckoutReady(&'a RestoreOutcome),
}

pub struct RestoreOutcome {
    pub saved: u64,
    pub preserved: Vec<PathBuf>,
}

pub fn restore_registered(
    worktree: &Path,
    agent: &AgentId,
    target: u64,
    copy_untracked: &[String],
    registration: &dyn CheckpointRegistration,
    journal: impl FnMut(RestoreUpdate<'_>) -> Result<(), PlatformError>,
) -> Result<RestoreOutcome, PlatformError> {
    restore_inner(
        worktree,
        agent,
        target,
        copy_untracked,
        registration,
        |_| Ok(()),
        Some(journal),
    )
}

pub(super) fn restore_inner(
    worktree: &Path,
    agent: &AgentId,
    target: u64,
    copy_untracked: &[String],
    registration: &dyn CheckpointRegistration,
    register: impl FnOnce(u64) -> Result<(), PlatformError>,
    journal: Option<impl FnMut(RestoreUpdate<'_>) -> Result<(), PlatformError>>,
) -> Result<RestoreOutcome, PlatformError> {
    let worktree = Managed::open(worktree, agent)?;
    let held_index = IndexLock::take(&worktree)?;
    let (target_tree, target_index) = checkpoint_trees(&worktree.path, agent, target)?;
    let reserved = registration.reserved()?;
    let prior = if let Some((number, commit)) = &reserved {
        let tree = text(git(&worktree.path).args([
            "rev-parse",
            "--verify",
            &format!("{commit}^{{tree}}"),
        ]))?;
        let refs = checkpoint_refs(&worktree.path, agent)?;
        match refs.get(number) {
            Some(oid) if oid == commit => {}
            Some(_) => return Err(other("reserved checkpoint ref has changed")),
            None => publish_checkpoint(&worktree.path, agent, &held_index, *number, commit)?,
        }
        registration.complete(*number)?;
        Checkpoint {
            number: *number,
            tree,
        }
    } else {
        save(&worktree, agent, copy_untracked, &held_index, registration)?
    };
    register(prior.number)?;
    let scratch = Scratch::new(&worktree.gitdir)?;
    let stage = scratch.0.join("staged");
    checked_worktree(index_git(&worktree.path, &stage).args(["read-tree", &target_index]))?;
    // Keep index.lock immutable. Recovery uses its ctime to distinguish it
    // from another Git process's lock even after an inode number is reused.
    sync_path(&stage)?;

    let update = scratch.0.join("update");
    if reserved.is_none() {
        checked_worktree(index_git(&worktree.path, &update).args(["read-tree", &prior.tree]))?;
        protect_untracked(&worktree.path, &update, &prior.tree, &target_tree)?;
        checked_worktree(index_git(&worktree.path, &update).args(["update-index", "--refresh"]))?;
        checked_worktree(index_git(&worktree.path, &update).args([
            "read-tree",
            "-n",
            "-m",
            "-u",
            &prior.tree,
            &target_tree,
        ]))?;
    }
    let plan = RestorePlan {
        saved: prior.number,
        before: prior.tree,
        after: target_tree,
        after_index: Some(target_index),
        checkout_ready: None,
    };
    if let Some(mut journal) = journal {
        let durable = worktree.restore_stage(plan.saved);
        fs::rename(&stage, &durable).map_err(|err| io_error(&durable, err))?;
        sync_path(&worktree.gitdir)?;
        journal(RestoreUpdate::Prepared(&plan))?;
        return finish_journaled_restore(
            &worktree,
            agent,
            held_index,
            &plan,
            Some(&durable),
            reserved.is_some(),
            |result| journal(RestoreUpdate::CheckoutReady(result)),
        );
    }

    update_worktree(
        &worktree,
        &held_index,
        &update,
        &plan.before,
        &plan.after,
        plan.saved,
    )?;
    if let Err(err) = held_index.install(&worktree, &stage) {
        let rollback = checked_worktree(index_git(&worktree.path, &update).args([
            "read-tree",
            "-m",
            "-u",
            &plan.after,
            &plan.before,
        ]));
        return Err(match rollback {
            Ok(_) => err,
            Err(rollback) => other(format!("{err}; restore rollback failed: {rollback}; pre-restore checkpoint cp-{} is retained", prior.number)),
        });
    }
    held_index.release()?;
    Ok(RestoreOutcome {
        saved: plan.saved,
        preserved: Vec::new(),
    })
}

/// Finish a journaled restore, tolerating a partially applied checkout.
pub fn recover_restore(
    worktree: &Path,
    agent: &AgentId,
    target: u64,
    plan: &RestorePlan,
    checkout_ready: impl FnOnce(&RestoreOutcome) -> Result<(), PlatformError>,
) -> Result<RestoreOutcome, PlatformError> {
    let worktree = Managed::open(worktree, agent)?;
    let held_index = IndexLock::take(&worktree)?;
    let stage = worktree.restore_stage(plan.saved);
    let has_stage = match fs::symlink_metadata(&stage) {
        Ok(meta) if meta.is_file() => true,
        Ok(_) => return Err(other("expected a staged restore index")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(io_error(&stage, err)),
    };
    if plan.checkout_ready.is_none() {
        if has_stage {
            if plan.after_index.is_none() {
                sync_path(&stage)?;
                sync_path(&worktree.gitdir)?;
            }
        } else {
            if plan.after_index.is_some() {
                return Err(other(
                    "staged restore index is missing before checkout was recorded",
                ));
            }
            // Legacy journals did not sync stage publication. A matching index
            // lets us safely finish the checkout, even when the stage was lost.
            verify_legacy_restore_index(&worktree, agent, target, plan)?;
        }
    }
    finish_journaled_restore(
        &worktree,
        agent,
        held_index,
        plan,
        has_stage.then_some(stage.as_path()),
        true,
        checkout_ready,
    )
}

pub(super) fn finish_journaled_restore(
    worktree: &Managed,
    agent: &AgentId,
    held_index: IndexLock,
    plan: &RestorePlan,
    stage: Option<&Path>,
    check_index: bool,
    record_checkout: impl FnOnce(&RestoreOutcome) -> Result<(), PlatformError>,
) -> Result<RestoreOutcome, PlatformError> {
    // Checkout only writes scratch indexes. A resumed restore may have
    // released index.lock since the pre-restore checkpoint captured the index.
    let index_changes = if check_index && stage.is_some() {
        restore_index_changes(worktree, agent, plan)?
    } else {
        Vec::new()
    };
    let preserve_index = !index_changes.is_empty();
    let mut preserved = if let Some(preserved) = &plan.checkout_ready {
        preserved.clone()
    } else {
        let scratch = Scratch::new(&worktree.gitdir)?;
        finish_checkout(worktree, &held_index, &scratch, plan)?
    };
    if preserve_index {
        preserved.extend(index_changes);
        preserved.sort_unstable();
        preserved.dedup();
    }
    let result = RestoreOutcome {
        saved: plan.saved,
        preserved,
    };
    if plan.checkout_ready.as_ref() != Some(&result.preserved) {
        record_checkout(&result)?;
    }
    if let Some(stage) = stage {
        if preserve_index {
            // The report must survive a restart after the stage is removed.
            fs::remove_file(stage).map_err(|err| io_error(stage, err))?;
        } else {
            held_index.install(worktree, stage)?;
        }
    }
    sync_path(&worktree.gitdir)?;
    held_index.release()?;
    Ok(result)
}

pub(super) fn restore_index_changes(
    worktree: &Managed,
    agent: &AgentId,
    plan: &RestorePlan,
) -> Result<Vec<PathBuf>, PlatformError> {
    let (before, before_index) = checkpoint_trees(&worktree.path, agent, plan.saved)?;
    if before != plan.before {
        return Err(other(
            "pre-restore checkpoint no longer matches the journal",
        ));
    }
    let output = checked_worktree(git(&worktree.path).env("GIT_OPTIONAL_LOCKS", "0").args([
        "diff-index",
        "--cached",
        "--name-only",
        "--no-renames",
        "--ignore-submodules=none",
        "-z",
        &before_index,
        "--",
    ]))?;
    Ok(nul_fields(&output.stdout)
        .map(|name| PathBuf::from(OsStr::from_bytes(name)))
        .collect())
}

pub(super) fn verify_legacy_restore_index(
    worktree: &Managed,
    agent: &AgentId,
    target: u64,
    plan: &RestorePlan,
) -> Result<(), PlatformError> {
    let (tree, staged_tree) = checkpoint_trees(&worktree.path, agent, target)?;
    if tree != plan.after {
        return Err(other("restore checkpoint no longer matches the journal"));
    }
    require_checkout_index(worktree)?;
    if !run_bounded(
        git(&worktree.path).env("GIT_OPTIONAL_LOCKS", "0").args([
            "diff-index",
            "--cached",
            "--quiet",
            "--ignore-submodules=none",
            &staged_tree,
            "--",
        ]),
        GIT_WORKTREE_TIMEOUT,
    )?
    .status
    .success()
    {
        return Err(other(
            "staged restore index is missing and the installed index does not match the checkpoint",
        ));
    }
    sync_path(&worktree.gitdir.join("index"))?;
    sync_path(&worktree.gitdir)
}

pub(super) fn checkpoint_trees(
    path: &Path,
    agent: &AgentId,
    target: u64,
) -> Result<(String, String), PlatformError> {
    let reference = format!("{}{target}", ref_prefix(agent));
    let commit =
        text(git(path).args(["rev-parse", "--verify", &format!("{reference}^{{commit}}")]))?;
    let tree = text(git(path).args(["rev-parse", "--verify", &format!("{commit}^{{tree}}")]))?;
    let index = text(git(path).args(["rev-parse", "--verify", &format!("{commit}^2^{{tree}}")]))?;
    Ok((tree, index))
}

pub(super) struct CheckoutTree {
    entries: BTreeMap<PathBuf, Vec<u8>>,
    dirty: BTreeSet<PathBuf>,
}

impl CheckoutTree {
    pub(super) fn inspect(path: &Path, index: &Path, tree: &str) -> Result<Self, PlatformError> {
        let output = checked_worktree(git(path).args(["ls-tree", "-r", "-z", tree]))?;
        let entries = nul_fields(&output.stdout)
            .map(|entry| {
                let name = entry
                    .splitn(2, |byte| *byte == b'\t')
                    .nth(1)
                    .ok_or_else(|| other("invalid git tree entry"))?;
                Ok((PathBuf::from(OsStr::from_bytes(name)), entry.to_vec()))
            })
            .collect::<Result<_, PlatformError>>()?;
        let mut command = index_git(path, index);
        command.args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.sparseCheckout=false",
        ]);
        checked_worktree(command.args(["read-tree", tree]))?;
        // Refresh a fresh index to compare contents using Git's filters and
        // mode rules. Status 1 denotes entries that need an update.
        let refresh = run_bounded(
            index_git(path, index).args([
                "-c",
                "core.fsmonitor=false",
                "update-index",
                "--refresh",
            ]),
            GIT_WORKTREE_TIMEOUT,
        )?;
        if !matches!(refresh.status.code(), Some(0 | 1)) {
            return Err(other(format!(
                "cannot refresh restore comparison: {}",
                String::from_utf8_lossy(&refresh.stderr)
            )));
        }
        let output = checked_worktree(index_git(path, index).args([
            "-c",
            "core.fsmonitor=false",
            "diff-files",
            "--name-only",
            "--ignore-submodules=dirty",
            "-z",
        ]))?;
        let dirty = nul_fields(&output.stdout)
            .map(|name| PathBuf::from(OsStr::from_bytes(name)))
            .collect();
        Ok(Self { entries, dirty })
    }

    pub(super) fn matches(&self, file: &Path, kind: CheckoutKind, directory_side: bool) -> bool {
        match (kind, self.entries.get(file)) {
            (CheckoutKind::Missing, None) => true,
            (CheckoutKind::Directory, None) => directory_side,
            (CheckoutKind::Directory, Some(entry)) if entry.starts_with(b"160000 ") => {
                !self.dirty.contains(file)
            }
            (CheckoutKind::File, Some(_)) => !self.dirty.contains(file),
            _ => false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CheckoutKind {
    Missing,
    Directory,
    File,
    Blocked,
}

pub(super) fn checkout_kind(
    path: &Path,
    file: &Path,
    group: &Path,
) -> Result<CheckoutKind, PlatformError> {
    let mut components = file
        .ancestors()
        .filter(|p| !p.as_os_str().is_empty())
        .collect::<Vec<_>>();
    while let Some(component) = components.pop() {
        let full = path.join(component);
        match fs::symlink_metadata(&full) {
            Ok(meta) if component == file && meta.is_dir() => return Ok(CheckoutKind::Directory),
            Ok(meta) if component == file && (meta.is_file() || meta.is_symlink()) => {
                return Ok(CheckoutKind::File);
            }
            Ok(meta) if meta.is_dir() => {}
            // A file or symlink at a changed ancestor can also be the
            // before or after side of a file/directory transition.
            Ok(_) if component == group && component != file => return Ok(CheckoutKind::Missing),
            Ok(_) => return Ok(CheckoutKind::Blocked),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(CheckoutKind::Missing),
            Err(err) => return Err(io_error(&full, err)),
        }
    }
    Ok(CheckoutKind::Blocked)
}

pub(super) fn finish_checkout(
    worktree: &Managed,
    lock: &IndexLock,
    scratch: &Scratch,
    plan: &RestorePlan,
) -> Result<Vec<PathBuf>, PlatformError> {
    let path = &worktree.path;
    let before_index = scratch.0.join("before");
    let before = CheckoutTree::inspect(path, &before_index, &plan.before)?;
    let after = CheckoutTree::inspect(path, &scratch.0.join("after"), &plan.after)?;
    let affected: BTreeSet<&Path> = before
        .entries
        .keys()
        .chain(after.entries.keys())
        .map(PathBuf::as_path)
        .filter(|file| before.entries.get(*file) != after.entries.get(*file))
        .collect();
    let mut groups: BTreeMap<&Path, Vec<&Path>> = BTreeMap::new();
    for file in &affected {
        let group = file
            .ancestors()
            .filter(|path| affected.contains(path))
            .last()
            .unwrap_or(file);
        groups.entry(group).or_default().push(file);
    }

    let mut preserved = Vec::new();
    let mut updates = Vec::new();
    let mut durable_paths = Vec::new();
    for (group, files) in groups {
        let directory_transition = files.len() > 1;
        let mut change = Vec::new();
        let mut conflicts = Vec::new();
        for &file in &files {
            let kind = checkout_kind(path, file, group)?;
            let directory_side = file == group && directory_transition;
            if after.matches(file, kind, directory_side) {
                continue;
            }
            if !before.matches(file, kind, directory_side) {
                conflicts.push(file.to_path_buf());
                continue;
            }
            if kind == CheckoutKind::Directory && directory_side {
                let untracked = checked_worktree(
                    index_git(path, &before_index)
                        .args(["--literal-pathspecs", "ls-files", "--others", "-z", "--"])
                        .arg(file),
                )?;
                conflicts.extend(
                    nul_fields(&untracked.stdout)
                        .map(|name| PathBuf::from(OsStr::from_bytes(name))),
                );
            }
            change.push(file);
        }
        if conflicts.is_empty() {
            updates.extend(change);
            durable_paths.extend(files);
        } else {
            preserved.extend(conflicts);
        }
    }

    if !updates.is_empty() {
        // Use a normal two-tree merge over just the safe paths. Git rechecks
        // those paths before writing, including untracked checkout collisions.
        let index = scratch.0.join("checkout");
        let old = checkout_tree(path, &index, &before, &updates)?;
        let new = checkout_tree(path, &scratch.0.join("target"), &after, &updates)?;
        checked_worktree(index_git(path, &index).args(["update-index", "--refresh"]))?;
        update_worktree(worktree, lock, &index, &old, &new, plan.saved)?;
    }
    sync_checkout(path, &durable_paths)?;
    Ok(preserved)
}

pub(super) fn sync_checkout(root: &Path, paths: &[&Path]) -> Result<(), PlatformError> {
    let paths: BTreeSet<_> = paths.iter().flat_map(|path| path.ancestors()).collect();
    let mut dirs = BTreeSet::new();
    for path in paths {
        if path.parent().is_some_and(|parent| !dirs.contains(parent)) {
            continue;
        }
        let full = root.join(path);
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.is_dir() => {
                dirs.insert(path);
            }
            Ok(meta) if meta.is_file() => {
                OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(&full)
                    .and_then(|file| file.sync_all())
                    .map_err(|err| io_error(&full, err))?;
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(io_error(&full, err)),
        }
    }
    for dir in dirs.into_iter().rev() {
        let full = root.join(dir);
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&full)
            .and_then(|file| file.sync_all())
            .map_err(|err| io_error(&full, err))?;
    }
    Ok(())
}

pub(super) fn checkout_tree(
    path: &Path,
    index: &Path,
    tree: &CheckoutTree,
    files: &[&Path],
) -> Result<String, PlatformError> {
    checked_worktree(index_git(path, index).args(["read-tree", "--empty"]))?;
    let input: Vec<_> = files
        .iter()
        .filter_map(|file| tree.entries.get(*file))
        .flat_map(|entry| entry.iter().copied().chain([0]))
        .collect();
    checked_input(
        index_git(path, index).args(["update-index", "-z", "--index-info"]),
        GIT_WORKTREE_TIMEOUT,
        &input,
    )?;
    git_text(checked_worktree(index_git(path, index).arg("write-tree"))?)
}

pub(super) fn update_worktree(
    worktree: &Managed,
    lock: &IndexLock,
    update: &Path,
    before: &str,
    after: &str,
    saved: u64,
) -> Result<(), PlatformError> {
    let mut command = index_git(&worktree.path, update);
    hold_checkpoint_lock(&mut command, &lock.checkpoints);
    checked_worktree(command.args(["read-tree", "-m", "-u", before, after])).map_err(|err| {
        other(format!(
            "{err}; pre-restore checkpoint cp-{saved} is retained"
        ))
    })?;
    Ok(())
}

pub(super) fn protect_untracked(
    path: &Path,
    index: &Path,
    current: &str,
    target: &str,
) -> Result<(), PlatformError> {
    let output = checked_worktree(git(path).args([
        "diff-tree",
        "-r",
        "--no-renames",
        "--diff-filter=A",
        "--name-only",
        "-z",
        current,
        target,
    ]))?;
    let current =
        checked_worktree(git(path).args(["ls-tree", "-r", "--name-only", "-z", current]))?;
    let tracked: BTreeSet<_> = nul_fields(&current.stdout).collect();
    for file in nul_fields(&output.stdout) {
        let relative = Path::new(OsStr::from_bytes(file));
        // Walk top-down so an untracked symlink cannot redirect the lookup.
        let mut parents: Vec<_> = relative
            .ancestors()
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        parents.reverse();
        for candidate in parents {
            let full = path.join(candidate);
            match fs::symlink_metadata(&full) {
                Ok(meta) if meta.is_dir() && candidate != relative => continue,
                Ok(meta) if meta.is_dir() => {
                    let others = checked_worktree(
                        index_git(path, index)
                            .args(["--literal-pathspecs", "ls-files", "--others", "-z", "--"])
                            .arg(candidate),
                    )?;
                    if nul_fields(&others.stdout).all(|file| tracked.contains(file)) {
                        break;
                    }
                }
                Ok(_) if tracked.contains(candidate.as_os_str().as_bytes()) => break,
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => break,
                Err(err) => return Err(io_error(&full, err)),
            }
            return Err(other(format!(
                "restore would overwrite untracked path {}",
                candidate.display()
            )));
        }
    }
    Ok(())
}
