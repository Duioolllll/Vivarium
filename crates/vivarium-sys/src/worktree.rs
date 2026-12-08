//! Git worktrees and checkpoints for Vivarium agents.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use vivarium_core::{AgentId, PlatformError};

use crate::{checked, io_error, lock, other, random_hex, validate_id};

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
    let common =
        output_path(git(&root).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]))?;
    let _guard = lock(&common.join("vivarium-worktrees.lock"))?;
    let status = git(&root)
        .args(["show-ref", "--verify", "--quiet", &branch_ref])
        .status()
        .map_err(|e| io_error(&root, e))?;
    match status.code() {
        Some(1) => {}
        Some(0) => return Err(other(format!("branch {branch} already exists"))),
        _ => return Err(other(format!("could not check branch {branch}: {status}"))),
    }
    let paths = listed_untracked(&root, copy_untracked)?;
    let parent = ensure_dirs(&root, Path::new(".vivarium/worktrees"))?;
    let path = parent.join(&agent.0);
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            return Err(other(format!(
                "worktree already exists at {}",
                path.display()
            )))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(io_error(&path, err)),
    }
    checked(
        git(&root)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "worktree",
                "add",
                "-b",
                &branch,
                "--",
            ])
            .arg(&path)
            .arg(&base),
    )?;
    if let Err(error) = paths
        .iter()
        .try_for_each(|rel| copy_file(&root, &path, rel))
    {
        checked(
            git(&root)
                .args(["worktree", "remove", "--force", "--"])
                .arg(&path),
        )
        .and_then(|_| checked(git(&root).args(["update-ref", "-d", &branch_ref, &base])))
        .map_err(|cleanup| other(format!("{error}; worktree cleanup failed: {cleanup}")))?;
        return Err(error);
    }
    Ok(path)
}

/// Save the working files, the staged tree and listed untracked files. Returns
/// the checkpoint number. The agent's index and both branch tips are preserved.
pub fn snapshot(
    worktree: &Path,
    agent: &AgentId,
    copy_untracked: &[String],
) -> Result<u64, PlatformError> {
    let worktree = Managed::open(worktree, agent)?;
    let _guard = lock(&worktree.gitdir.join("vivarium-checkpoints.lock"))?;
    with_index_lock(&worktree, || {
        save(&worktree, agent, copy_untracked).map(|cp| cp.number)
    })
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
    let worktree = Managed::open(worktree, agent)?;
    let _guard = lock(&worktree.gitdir.join("vivarium-checkpoints.lock"))?;
    let reference = format!("{}{target}", ref_prefix(agent));
    let commit = text(git(&worktree.path).args([
        "rev-parse",
        "--verify",
        &format!("{reference}^{{commit}}"),
    ]))?;
    let target_tree =
        text(git(&worktree.path).args(["rev-parse", "--verify", &format!("{commit}^{{tree}}")]))?;
    let target_index =
        text(git(&worktree.path).args(["rev-parse", "--verify", &format!("{commit}^2^{{tree}}")]))?;
    let mut held_index = IndexLock::take(&worktree)?;
    let prior = save(&worktree, agent, copy_untracked)?;
    register(prior.number)?;
    let scratch = Scratch::new(&worktree.gitdir)?;
    let stage = scratch.0.join("staged");
    checked(index_git(&worktree.path, &stage).args(["read-tree", &target_index]))?;
    held_index.prepare(&stage)?;

    let update = scratch.0.join("update");
    checked(index_git(&worktree.path, &update).args(["read-tree", &prior.tree]))?;
    protect_untracked(&worktree.path, &update, &prior.tree, &target_tree)?;
    checked(index_git(&worktree.path, &update).args(["update-index", "--refresh"]))?;
    checked(index_git(&worktree.path, &update).args([
        "read-tree",
        "-n",
        "-m",
        "-u",
        &prior.tree,
        &target_tree,
    ]))?;
    checked(index_git(&worktree.path, &update).args([
        "read-tree",
        "-m",
        "-u",
        &prior.tree,
        &target_tree,
    ]))
    .map_err(|err| {
        other(format!(
            "{err}; pre-restore checkpoint cp-{} is retained",
            prior.number
        ))
    })?;
    if let Err(err) = held_index.install(&worktree) {
        let rollback = checked(index_git(&worktree.path, &update).args([
            "read-tree",
            "-m",
            "-u",
            &target_tree,
            &prior.tree,
        ]));
        return Err(match rollback {
            Ok(_) => err,
            Err(rollback) => other(format!("{err}; restore rollback failed: {rollback}; pre-restore checkpoint cp-{} is retained", prior.number)),
        });
    }
    Ok(prior.number)
}

fn protect_untracked(
    path: &Path,
    index: &Path,
    current: &str,
    target: &str,
) -> Result<(), PlatformError> {
    let output = checked(git(path).args([
        "diff-tree",
        "-r",
        "--no-renames",
        "--diff-filter=A",
        "--name-only",
        "-z",
        current,
        target,
    ]))?;
    let current = checked(git(path).args(["ls-tree", "-r", "--name-only", "-z", current]))?;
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
                    let others = checked(
                        index_git(path, index)
                            .args(["--literal-pathspecs", "ls-files", "--others", "-z", "--"])
                            .arg(candidate),
                    )?;
                    if others.stdout.is_empty() {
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
        if !path.join(".git").is_file() || gitdir == path.join(".git") {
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
    file: File,
    installed: bool,
}

impl IndexLock {
    fn take(worktree: &Managed) -> Result<Self, PlatformError> {
        let path = worktree.gitdir.join("index.lock");
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| io_error(&path, e))?;
        Ok(Self {
            path,
            file,
            installed: false,
        })
    }

    fn prepare(&mut self, staged: &Path) -> Result<(), PlatformError> {
        let mut source = File::open(staged).map_err(|e| io_error(staged, e))?;
        io::copy(&mut source, &mut self.file)
            .and_then(|_| self.file.sync_all())
            .map_err(|e| io_error(&self.path, e))
    }

    fn install(&mut self, worktree: &Managed) -> Result<(), PlatformError> {
        fs::rename(&self.path, worktree.gitdir.join("index"))
            .map_err(|e| io_error(&self.path, e))?;
        self.installed = true;
        Ok(())
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        if !self.installed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn with_index_lock<T>(
    worktree: &Managed,
    operation: impl FnOnce() -> Result<T, PlatformError>,
) -> Result<T, PlatformError> {
    let _index = IndexLock::take(worktree)?;
    operation()
}

struct Checkpoint {
    number: u64,
    tree: String,
}

fn save(
    worktree: &Managed,
    agent: &AgentId,
    copy_untracked: &[String],
) -> Result<Checkpoint, PlatformError> {
    let path = &worktree.path;
    let head = text(git(path).args(["rev-parse", "--verify", "HEAD^{commit}"]))?;
    let scratch = Scratch::new(&worktree.gitdir)?;
    let index = scratch.0.join("index");
    match fs::copy(worktree.gitdir.join("index"), &index) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            checked(index_git(path, &index).args(["read-tree", &head]))?;
        }
        Err(err) => return Err(io_error(&index, err)),
    }
    let staged = text(index_git(path, &index).args(["write-tree"]))?;
    let staged_commit = commit_tree(path, &staged, &[&head], "Vivarium staged files")?;
    let tracked_index =
        checked(index_git(path, &index).args(["ls-files", "--cached", "-z"]))?.stdout;
    let tracked_head =
        checked(git(path).args(["ls-tree", "-r", "--name-only", "-z", &head]))?.stdout;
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
    checked_input(&mut update, &input)?;
    let tree = text(index_git(path, &index).arg("write-tree"))?;
    let commit = commit_tree(path, &tree, &[&head, &staged_commit], "Vivarium checkpoint")?;

    let prefix = ref_prefix(agent);
    let output = text(git(path).args([
        "for-each-ref",
        "--format=%(refname)",
        &format!("refs/vivarium/{agent}/"),
    ]))?;
    let number = output
        .lines()
        .filter_map(|refer| refer.strip_prefix(&prefix)?.parse::<u64>().ok())
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| other("checkpoint number overflow"))?;
    let reference = format!("{prefix}{number}");
    checked(git(path).args(["update-ref", &reference, &commit, ""]))?;
    Ok(Checkpoint { number, tree })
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
    text(cmd.args(["-m", message]))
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
    let output = checked(cmd)?;
    String::from_utf8(output.stdout)
        .map(|text| text.trim().to_owned())
        .map_err(other)
}

fn output_path(cmd: &mut Command) -> Result<PathBuf, PlatformError> {
    let output = checked(cmd)?;
    let path = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
    Ok(PathBuf::from(OsStr::from_bytes(path)))
}

fn checked_input(cmd: &mut Command, input: &[u8]) -> Result<Output, PlatformError> {
    let program = PathBuf::from(cmd.get_program());
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| io_error(&program, e))?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let (output, wrote) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        (
            child.wait_with_output(),
            writer.join().expect("Git input writer"),
        )
    });
    let output = output.map_err(|e| io_error(&program, e))?;
    if !output.status.success() {
        return Err(other(String::from_utf8_lossy(&output.stderr).trim()));
    }
    wrote.map_err(|e| io_error(&program, e))?;
    Ok(output)
}

fn listed_untracked(root: &Path, paths: &[String]) -> Result<Vec<PathBuf>, PlatformError> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    for path in paths {
        safe_relative(Path::new(path))?;
    }
    let bytes = checked(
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
    ensure_dirs(worktree, parent)?;
    let metadata = fs::symlink_metadata(&src).map_err(|e| io_error(&src, e))?;
    if metadata.file_type().is_symlink() {
        let target = fs::read_link(&src).map_err(|e| io_error(&src, e))?;
        symlink(target, &dst).map_err(|e| io_error(&dst, e))?;
    } else {
        let mut src_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&src)
            .map_err(|e| io_error(&src, e))?;
        let mut dst_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dst)
            .map_err(|e| io_error(&dst, e))?;
        dst_file
            .set_permissions(metadata.permissions())
            .and_then(|()| io::copy(&mut src_file, &mut dst_file))
            .map_err(|e| io_error(&dst, e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
