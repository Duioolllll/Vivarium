//! Git worktrees and checkpoints for Vivarium agents.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use vivarium_core::{AgentId, PlatformError};

use crate::{
    checked, checked_input, io_error, lock_with_timeout, other, ownership, procfs, random_hex,
    read_json, run_bounded, validate_id, write_json, GIT_METADATA_TIMEOUT, GIT_WORKTREE_TIMEOUT,
};

mod exclude;

const INDEX_LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const INDEX_LOCK_RETRY: Duration = Duration::from_millis(25);
const WORKTREE_LOCK_TIMEOUT: Duration = Duration::from_secs(60);
const CHECKPOINT_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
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

/// The daemon reserves a number and records the expected object before Git
/// publishes the ref. Both callbacks run under the checkpoint lock.
pub trait CheckpointRegistration {
    fn reserved(&self) -> Result<Option<(u64, String)>, PlatformError> {
        Ok(None)
    }

    fn prepare(&self, minimum: u64, commit: &str) -> Result<u64, PlatformError>;
    fn complete(&self, number: u64) -> Result<(), PlatformError>;
}

struct Unregistered;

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

fn checkpoint_refs(path: &Path, agent: &AgentId) -> Result<BTreeMap<u64, String>, PlatformError> {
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
fn hold_checkpoint_lock(command: &mut Command, lock: &File) {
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

fn restore_inner(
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

fn finish_journaled_restore(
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

fn restore_index_changes(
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

fn verify_legacy_restore_index(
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

fn checkpoint_trees(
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

struct CheckoutTree {
    entries: BTreeMap<PathBuf, Vec<u8>>,
    dirty: BTreeSet<PathBuf>,
}

impl CheckoutTree {
    fn inspect(path: &Path, index: &Path, tree: &str) -> Result<Self, PlatformError> {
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

    fn matches(&self, file: &Path, kind: CheckoutKind, directory_side: bool) -> bool {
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
enum CheckoutKind {
    Missing,
    Directory,
    File,
    Blocked,
}

fn checkout_kind(path: &Path, file: &Path, group: &Path) -> Result<CheckoutKind, PlatformError> {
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

fn finish_checkout(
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

fn sync_checkout(root: &Path, paths: &[&Path]) -> Result<(), PlatformError> {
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

fn checkout_tree(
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

fn update_worktree(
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

fn protect_untracked(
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

struct Managed {
    path: PathBuf,
    gitdir: PathBuf,
}

impl Managed {
    fn restore_stage(&self, saved: u64) -> PathBuf {
        self.gitdir.join(format!("vivarium-restore-{saved}.index"))
    }

    fn lock_checkpoints(&self) -> Result<File, PlatformError> {
        lock_with_timeout(
            &self.gitdir.join("vivarium-checkpoints.lock"),
            CHECKPOINT_LOCK_TIMEOUT,
        )
    }

    fn open(path: &Path, agent: &AgentId) -> Result<Self, PlatformError> {
        validate_id(agent)?;
        let path = fs::canonicalize(path).map_err(|e| io_error(path, e))?;
        if !path.ends_with(Path::new(".vivarium/worktrees").join(&agent.0))
            || output_path(git(&path).args(["rev-parse", "--show-toplevel"]))? != path
            || text(git(&path).args(["symbolic-ref", "HEAD"]))?
                != format!("refs/heads/vivarium/{agent}")
        {
            return Err(other("expected the agent's Vivarium worktree and branch"));
        }
        let gitdir = output_path(git(&path).args(["rev-parse", "--absolute-git-dir"]))?;
        let dot_git = path.join(".git");
        if !fs::symlink_metadata(&dot_git).is_ok_and(|meta| meta.is_file()) || gitdir == dot_git {
            return Err(other("expected a linked worktree"));
        }
        Ok(Self { path, gitdir })
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(parent: &Path) -> Result<Self, PlatformError> {
        let path = parent.join(format!("vivarium-tmp-{}", random_hex()?));
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| io_error(&path, e))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct IndexLock {
    path: PathBuf,
    marker: PathBuf,
    staged: PathBuf,
    file: File,
    release_on_drop: bool,
    checkpoints: File,
}

#[derive(Deserialize, Serialize)]
struct IndexOwner {
    pid: u32,
    start_ticks: u64,
    boot_id: String,
    lock: LockIdentity,
    #[serde(default)]
    staging_id: Option<String>,
}

#[derive(Deserialize, PartialEq, Serialize)]
struct LockIdentity {
    dev: u64,
    ino: u64,
    ctime_ns: i128,
}

impl From<&fs::Metadata> for LockIdentity {
    fn from(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
        }
    }
}

impl IndexLock {
    fn take(worktree: &Managed) -> Result<Self, PlatformError> {
        Self::take_with_timeout(worktree, INDEX_LOCK_TIMEOUT)
    }

    fn take_with_timeout(worktree: &Managed, timeout: Duration) -> Result<Self, PlatformError> {
        let checkpoints = worktree.lock_checkpoints()?;
        let path = worktree.gitdir.join("index.lock");
        let marker = worktree.gitdir.join("vivarium-index.owner");
        let boot_id = ownership::boot_id()?;
        recover_index_lock(&path, &marker, &boot_id)?;
        let contended = || {
            other(format!(
                "index lock at {} may belong to another git process",
                path.display()
            ))
        };
        // A live or unreadable owner record must not be overwritten.
        match fs::symlink_metadata(&marker) {
            Ok(_) => return Err(contended()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(io_error(&marker, err)),
        }
        let pid = std::process::id();
        let start_ticks = procfs::process(pid)?
            .ok_or_else(|| other("cannot identify the checkpoint process"))?
            .start_ticks;
        let (file, staged) = stage_index_lock(&marker, pid, start_ticks, boot_id)?;
        let started = Instant::now();
        let publish = loop {
            // A hard link publishes the recorded inode without replacing Git's lock.
            match fs::hard_link(&staged, &path) {
                Ok(()) => break Ok(()),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    let remaining = timeout.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        break Err(contended());
                    }
                    std::thread::sleep(remaining.min(INDEX_LOCK_RETRY));
                }
                Err(err) => break Err(io_error(&path, err)),
            }
        };
        if let Err(err) = publish {
            finish_index_unlock(&marker, Some(&staged))?;
            return Err(err);
        }
        Ok(Self {
            path,
            marker,
            staged,
            file,
            release_on_drop: true,
            checkpoints,
        })
    }

    fn verify_path(&self) -> Result<(), PlatformError> {
        let held = self.file.metadata().map_err(|e| io_error(&self.path, e))?;
        match fs::symlink_metadata(&self.path) {
            Ok(meta) if meta.is_file() && LockIdentity::from(&held) == (&meta).into() => Ok(()),
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(io_error(&self.path, err)),
            _ => Err(other(format!(
                "index lock at {} was removed or replaced",
                self.path.display()
            ))),
        }
    }

    fn install(&self, worktree: &Managed, staged: &Path) -> Result<(), PlatformError> {
        self.verify_path()?;
        let index = worktree.gitdir.join("index");
        fs::rename(staged, &index).map_err(|e| io_error(&index, e))
    }

    fn remove(&self) -> Result<(), PlatformError> {
        self.verify_path()?;
        fs::remove_file(&self.path).map_err(|e| io_error(&self.path, e))?;
        finish_index_unlock(&self.marker, Some(&self.staged))
    }

    fn release(mut self) -> Result<(), PlatformError> {
        self.release_on_drop = false;
        self.remove()
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        if self.release_on_drop {
            let _ = self.remove();
        }
    }
}

fn sync_path(path: &Path) -> Result<(), PlatformError> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|err| io_error(path, err))
}

fn staged_index_path(marker: &Path, id: &str) -> PathBuf {
    marker.with_file_name(format!("vivarium-index-{id}.stage"))
}

fn stage_index_lock(
    marker: &Path,
    pid: u32,
    start_ticks: u64,
    boot_id: String,
) -> Result<(File, PathBuf), PlatformError> {
    let id = random_hex()?;
    let staged = staged_index_path(marker, &id);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)
        .map_err(|err| io_error(&staged, err))?;
    let record = (|| {
        file.sync_all().map_err(|err| io_error(&staged, err))?;
        let metadata = file.metadata().map_err(|err| io_error(&staged, err))?;
        write_json(
            marker,
            &IndexOwner {
                pid,
                start_ticks,
                boot_id,
                lock: (&metadata).into(),
                staging_id: Some(id),
            },
        )
    })();
    if let Err(err) = record {
        let _ = finish_index_unlock(marker, Some(&staged));
        return Err(err);
    }
    Ok((file, staged))
}

fn finish_index_unlock(marker: &Path, staged: Option<&Path>) -> Result<(), PlatformError> {
    let dir = marker.parent().expect("marker in git directory");
    // Make removal of the lock durable before removing its recovery record.
    sync_path(dir)?;
    if let Some(staged) = staged {
        match fs::remove_file(staged) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(io_error(staged, err)),
        }
    }
    match fs::remove_file(marker) {
        Ok(()) => sync_path(dir),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io_error(marker, err)),
    }
}

// The checkpoint flock must be held while checking the marker and lock.
fn recover_index_lock(path: &Path, marker: &Path, boot_id: &str) -> Result<(), PlatformError> {
    let owner: IndexOwner = match read_json(marker) {
        Ok(owner) => owner,
        Err(PlatformError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(());
        }
        // An unreadable identity cannot prove that the lock is ours.
        Err(PlatformError::Other(_)) => return Ok(()),
        Err(err) => return Err(err),
    };
    if owner.boot_id == boot_id
        && procfs::process(owner.pid)?
            .is_some_and(|p| p.start_ticks == owner.start_ticks && p.live())
    {
        return Ok(());
    }
    let staged = if let Some(id) = owner.staging_id.as_deref() {
        if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(other("invalid staged index lock identity"));
        }
        let staged = staged_index_path(marker, id);
        match fs::symlink_metadata(&staged) {
            Ok(meta)
                if meta.is_file()
                    && meta.dev() == owner.lock.dev
                    && meta.ino() == owner.lock.ino =>
            {
                Some((staged, LockIdentity::from(&meta)))
            }
            Ok(_) => None,
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(io_error(&staged, err)),
        }
    } else {
        None
    };
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            let identity = LockIdentity::from(&meta);
            // Linking changes ctime. The retained private link keeps the recorded
            // inode allocated and provides its current identity for comparison.
            let expected = if owner.staging_id.is_none() {
                Some(&owner.lock)
            } else {
                staged.as_ref().map(|(_, identity)| identity)
            };
            if meta.is_file() && expected == Some(&identity) {
                fs::remove_file(path).map_err(|err| io_error(path, err))?;
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(io_error(path, err)),
    }
    finish_index_unlock(marker, staged.as_ref().map(|(path, _)| path.as_path()))
}

struct Checkpoint {
    number: u64,
    tree: String,
}

fn save(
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

fn publish_checkpoint(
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

fn commit_tree(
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

fn ref_prefix(agent: &AgentId) -> String {
    format!("refs/vivarium/{agent}/cp-")
}

fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_PREFIX",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn index_git(dir: &Path, index: &Path) -> Command {
    let mut cmd = git(dir);
    cmd.env("GIT_INDEX_FILE", index);
    cmd
}

fn text(cmd: &mut Command) -> Result<String, PlatformError> {
    git_text(checked(cmd, GIT_METADATA_TIMEOUT)?)
}

fn git_text(output: Output) -> Result<String, PlatformError> {
    String::from_utf8(output.stdout)
        .map(|text| text.trim().to_owned())
        .map_err(other)
}

fn output_path(cmd: &mut Command) -> Result<PathBuf, PlatformError> {
    let output = checked(cmd, GIT_METADATA_TIMEOUT)?;
    let path = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
    Ok(PathBuf::from(OsStr::from_bytes(path)))
}

fn checked_worktree(cmd: &mut Command) -> Result<Output, PlatformError> {
    checked(cmd, GIT_WORKTREE_TIMEOUT)
}

fn listed_untracked(root: &Path, paths: &[String]) -> Result<Vec<PathBuf>, PlatformError> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    for path in paths {
        safe_relative(Path::new(path))?;
    }
    let bytes = checked_worktree(
        git(root)
            .args(["--literal-pathspecs", "ls-files", "--others", "-z", "--"])
            .args(paths),
    )?
    .stdout;
    nul_fields(&bytes)
        .map(|bytes| {
            let path = PathBuf::from(OsStr::from_bytes(bytes));
            safe_relative(&path)?;
            let full = root.join(&path);
            let meta = fs::symlink_metadata(&full).map_err(|err| io_error(&full, err))?;
            if !meta.is_file() && !meta.file_type().is_symlink() {
                return Err(other(format!(
                    "unsupported untracked file {}",
                    path.display()
                )));
            }
            let parent = full
                .parent()
                .ok_or_else(|| other("untracked file has no parent"))?;
            if parent.canonicalize().map_err(|e| io_error(parent, e))? != parent {
                return Err(other(format!(
                    "untracked path crosses a symlink: {}",
                    path.display()
                )));
            }
            Ok(path)
        })
        .collect()
}

fn nul_fields(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
}

fn safe_relative(path: &Path) -> Result<(), PlatformError> {
    if path.as_os_str().is_empty() || path.components().any(|piece| {
        !matches!(piece, Component::Normal(name) if name != ".git" && name != ".vivarium")
    }) {
        return Err(other(format!("invalid untracked path {}", path.display())));
    }
    Ok(())
}

fn ensure_dirs(root: &Path, relative: &Path) -> Result<PathBuf, PlatformError> {
    let mut current = root.to_owned();
    for name in relative.components() {
        current.push(name);
        match fs::create_dir(&current) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                if !fs::symlink_metadata(&current)
                    .map_err(|e| io_error(&current, e))?
                    .is_dir()
                {
                    return Err(other(format!(
                        "expected directory at {}",
                        current.display()
                    )));
                }
            }
            Err(err) => return Err(io_error(&current, err)),
        }
    }
    Ok(current)
}

fn copy_file(root: &Path, worktree: &Path, relative: &Path) -> Result<(), PlatformError> {
    let src = root.join(relative);
    let dst = worktree.join(relative);
    let parent = relative
        .parent()
        .ok_or_else(|| other("missing untracked parent"))?;
    let dir = ensure_dirs(worktree, parent)?;
    match fs::symlink_metadata(&dst) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            match copy_missing_file(&src, &dst, worktree) {
                Ok(()) => {}
                // An editor can create the path after the existence check.
                Err(PlatformError::Io { path, source })
                    if path == dst && source.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(err) => return Err(io_error(&dst, err)),
    }
    for parent in dir.ancestors() {
        sync_path(parent)?;
        if parent == worktree {
            break;
        }
    }
    Ok(())
}

fn copy_missing_file(src: &Path, dst: &Path, worktree: &Path) -> Result<(), PlatformError> {
    let metadata = fs::symlink_metadata(src).map_err(|e| io_error(src, e))?;
    if metadata.file_type().is_symlink() {
        let target = fs::read_link(src).map_err(|e| io_error(src, e))?;
        return symlink(target, dst).map_err(|e| io_error(dst, e));
    }
    let mut src_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(src)
        .map_err(|e| io_error(src, e))?;
    let metadata = src_file.metadata().map_err(|e| io_error(src, e))?;
    if !metadata.is_file() {
        return Err(other(format!(
            "unsupported untracked file {}",
            src.display()
        )));
    }
    // Stage outside the checkout. Publish only a complete file, without
    // replacing a destination created by the agent in the meantime.
    let scratch = Scratch::new(worktree.parent().expect("linked worktree has a parent"))?;
    let staged = scratch.0.join("untracked");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)
        .map_err(|e| io_error(&staged, e))?;
    io::copy(&mut src_file, &mut file)
        .and_then(|_| file.set_permissions(metadata.permissions()))
        .and_then(|()| file.sync_all())
        .map_err(|e| io_error(&staged, e))?;
    fs::hard_link(staged, dst).map_err(|e| io_error(dst, e))
}

#[cfg(test)]
mod tests {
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
