use std::fs::{self, DirBuilder, File, FileTimes, Permissions};
use std::io::Write;
use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Barrier;
use std::time::{SystemTime, UNIX_EPOCH};

use vivarium_core::AgentId;
use vivarium_sys::worktree;

struct Repo(PathBuf);

impl Repo {
    fn new() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vsy-git-{}-{now}", std::process::id()));
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let repo = Self(dir);
        let path = &repo.0;
        git(path, &["init", "--template=", "-b", "primary"], None);
        let tracked = git(path, &["hash-object", "-w", "--stdin"], Some(b"base\n"));
        let ignore = git(path, &["hash-object", "-w", "--stdin"], Some(b".env\n"));
        let tree = format!("100644 blob {ignore}\t.gitignore\n100644 blob {tracked}\ttracked\n");
        let tree = git(path, &["mktree"], Some(tree.as_bytes()));
        let commit = git(path, &["commit-tree", &tree, "-m", "fixture"], None);
        git(path, &["update-ref", "HEAD", &commit], None);
        git(path, &["read-tree", "-u", "--reset", "HEAD"], None);
        repo
    }

    fn exclude(&self) -> PathBuf {
        self.0.join(".git/info/exclude")
    }

    fn write_exclude(&self, bytes: &[u8]) -> PathBuf {
        let path = self.exclude();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(cwd: &Path, args: &[&str], input: Option<&[u8]>) -> String {
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .args(["-c", "core.excludesFile=/dev/null"])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test");
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().unwrap();
    if let Some(input) = input {
        child.stdin.take().unwrap().write_all(input).unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

const MANAGED_EXCLUDE: &[u8] = b"\
# >>> vivarium (managed) >>>\n\
/.vivarium/worktrees/\n\
/.vivarium/lock\n\
/.vivarium/codex-notify-*.toml\n\
/.vivarium/codex-notify-*.tmp\n\
# <<< vivarium (managed) <<<\n";

#[test]
fn excludes_only_internal_paths_and_skips_rewriting_a_current_block() {
    let repo = Repo::new();
    let root = &repo.0;
    let exclude = repo.exclude();
    assert!(!exclude.parent().unwrap().exists());
    let agent = AgentId("exclude".into());
    let worktree = worktree::create(root, &agent, &[]).unwrap();
    assert!(worktree.join("tracked").is_file());
    assert_eq!(fs::read(&exclude).unwrap(), MANAGED_EXCLUDE);
    for name in [
        "lock",
        "codex-notify-exclude.toml",
        "codex-notify-exclude.tmp",
    ] {
        fs::write(root.join(".vivarium").join(name), "internal").unwrap();
    }
    fs::write(root.join(".vivarium/vivarium.toml"), "# user config").unwrap();
    let nested = root.join("nested/.vivarium");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("lock"), "unrelated file").unwrap();
    let status = git(
        root,
        &["status", "--porcelain", "--untracked-files=all"],
        None,
    );
    assert_eq!(
        status,
        "?? .vivarium/vivarium.toml\n?? nested/.vivarium/lock"
    );
    git(root, &["add", ".vivarium/vivarium.toml"], None);
    assert_eq!(fs::read(root.join(".gitignore")).unwrap(), b".env\n");

    // Backdate the file so a rewrite cannot slip through timestamp granularity.
    File::open(&exclude)
        .unwrap()
        .set_times(FileTimes::new().set_modified(UNIX_EPOCH))
        .unwrap();
    let before = fs::metadata(&exclude).unwrap();
    assert_eq!(worktree::create(root, &agent, &[]).unwrap(), worktree);
    let after = fs::metadata(&exclude).unwrap();
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    assert_eq!(after.ino(), before.ino());
    assert_eq!(fs::read(&exclude).unwrap(), MANAGED_EXCLUDE);
}

#[test]
fn preserves_user_bytes_and_a_missing_trailing_newline() {
    let repo = Repo::new();
    let bom = b"\xef\xbb\xbf";
    let user_lines = b"# keep \xff exactly\r\n/private/  \r\nlast-rule";
    let exclude = repo.write_exclude(&[bom.as_slice(), user_lines].concat());
    worktree::create(&repo.0, &AgentId("insert".into()), &[]).unwrap();
    assert_eq!(
        fs::read(&exclude).unwrap(),
        [bom.as_slice(), MANAGED_EXCLUDE, user_lines].concat()
    );
}

#[test]
fn replaces_only_the_stale_managed_block() {
    let repo = Repo::new();
    let prefix = b"# user prefix\r\n/local/\r\n";
    let stale = b"# >>> vivarium (managed) >>>\r\n/.vivarium/\r\n# <<< vivarium (managed) <<<\r\n";
    let suffix = b"# user suffix\nkeep-me";
    let exclude = repo.write_exclude(&[prefix.as_slice(), stale, suffix].concat());
    fs::set_permissions(&exclude, Permissions::from_mode(0o640)).unwrap();

    worktree::create(&repo.0, &AgentId("refresh".into()), &[]).unwrap();
    assert_eq!(
        fs::read(&exclude).unwrap(),
        [prefix.as_slice(), MANAGED_EXCLUDE, suffix].concat()
    );
    assert_eq!(fs::metadata(&exclude).unwrap().mode() & 0o777, 0o640);
}

#[test]
fn refuses_ambiguous_managed_markers_and_continues_worktree_creation() {
    let repo = Repo::new();
    let malformed = b"# >>> vivarium (managed) >>>\n/user-line";
    let exclude = repo.write_exclude(malformed);
    let path = worktree::create(&repo.0, &AgentId("malformed".into()), &[]).unwrap();
    assert!(path.join("tracked").is_file());
    assert_eq!(fs::read(&exclude).unwrap(), malformed);
}

#[test]
fn updates_the_common_exclude_from_a_linked_worktree() {
    let repo = Repo::new();
    let linked = tempfile::tempdir().unwrap();
    let root = linked.path();
    git(
        &repo.0,
        &["worktree", "add", "--detach", root.to_str().unwrap()],
        None,
    );
    let gitdir = git(root, &["rev-parse", "--absolute-git-dir"], None);
    worktree::create(root, &AgentId("linked".into()), &[]).unwrap();
    assert_eq!(fs::read(repo.exclude()).unwrap(), MANAGED_EXCLUDE);
    assert!(!Path::new(&gitdir).join("info/exclude").exists());
    assert!(git(root, &["status", "--porcelain", "-uall"], None).is_empty());
}

#[test]
fn refuses_a_symlinked_exclude_and_continues_worktree_creation() {
    let repo = Repo::new();
    let target = repo.0.join("user-owned");
    fs::write(&target, b"unchanged").unwrap();
    let exclude = repo.exclude();
    fs::create_dir(exclude.parent().unwrap()).unwrap();
    symlink(&target, &exclude).unwrap();

    let path = worktree::create(&repo.0, &AgentId("symlink".into()), &[]).unwrap();
    assert!(path.join("tracked").is_file());
    assert_eq!(fs::read_link(&exclude).unwrap(), target);
    assert_eq!(fs::read(&target).unwrap(), b"unchanged");
}

#[test]
fn concurrent_worktree_creations_leave_one_managed_block() {
    let repo = Repo::new();
    let user_lines = b"# my rules\n/personal";
    let exclude = repo.write_exclude(user_lines);
    let barrier = Barrier::new(4);
    std::thread::scope(|scope| {
        for index in 0..4 {
            let root = &repo.0;
            let barrier = &barrier;
            scope.spawn(move || {
                let agent = AgentId(format!("concurrent-{index}"));
                barrier.wait();
                let path = worktree::create(root, &agent, &[]).unwrap();
                assert!(path.join("tracked").is_file());
            });
        }
    });
    assert_eq!(
        fs::read(&exclude).unwrap(),
        [MANAGED_EXCLUDE, user_lines].concat()
    );
}

#[test]
fn adopts_existing_deterministic_worktree_without_overwriting_files() {
    let repo = Repo::new();
    let agent = AgentId("adopt".into());
    let paths = vec![".env".into()];
    fs::write(repo.0.join(".env"), "original config").unwrap();
    let path = worktree::create(&repo.0, &agent, &paths).unwrap();
    fs::write(path.join(".env"), "agent config").unwrap();
    fs::write(path.join("tracked"), "agent edit").unwrap();

    assert_eq!(worktree::create(&repo.0, &agent, &paths).unwrap(), path);
    assert_eq!(
        fs::read_to_string(path.join(".env")).unwrap(),
        "agent config"
    );
    assert_eq!(
        fs::read_to_string(path.join("tracked")).unwrap(),
        "agent edit"
    );
}

#[test]
fn failed_copy_preserves_checkout_and_retry_finishes_setup() {
    let repo = Repo::new();
    let root = &repo.0;
    let agent = AgentId("interrupted".into());
    fs::write(root.join(".gitattributes"), "tracked filter=fixture\n").unwrap();
    git(root, &["add", ".gitattributes"], None);
    git(root, &["commit", "-m", "configure checkout filter"], None);
    git(
        root,
        &[
            "config",
            "filter.fixture.smudge",
            "echo 'written during checkout' > editor-note; : > blocked; cat",
        ],
        None,
    );
    fs::create_dir(root.join("blocked")).unwrap();
    fs::write(root.join("blocked/file"), "missing copy").unwrap();
    fs::write(root.join(".env"), "original").unwrap();
    let paths = vec![".env".into(), "blocked/file".into()];

    let path = root.join(".vivarium/worktrees/interrupted");
    let error = worktree::create(root, &agent, &paths).unwrap_err();
    assert!(
        error.to_string().contains("could not complete setup"),
        "{error}"
    );
    let gitdir = git(&path, &["rev-parse", "--absolute-git-dir"], None);
    let marker = Path::new(&gitdir).join("vivarium-setup.json");
    assert!(!marker.exists());
    assert!(worktree::verify_for_agent(root, &agent, &path)
        .unwrap_err()
        .to_string()
        .contains("setup is incomplete"));
    assert_eq!(
        fs::read_to_string(path.join("editor-note")).unwrap(),
        "written during checkout\n"
    );
    assert_eq!(fs::read_to_string(path.join(".env")).unwrap(), "original");

    fs::remove_file(path.join("blocked")).unwrap();
    fs::write(path.join(".env"), "agent edit").unwrap();
    assert_eq!(worktree::create(root, &agent, &paths).unwrap(), path);
    assert_eq!(fs::read_to_string(path.join(".env")).unwrap(), "agent edit");
    assert_eq!(
        fs::read_to_string(path.join("blocked/file")).unwrap(),
        "missing copy"
    );
    assert!(marker.is_file());
    worktree::verify_for_agent(root, &agent, &path).unwrap();
}

#[test]
fn persisted_worktree_without_marker_is_adopted_only_for_legacy_rows() {
    let repo = Repo::new();
    let root = &repo.0;
    let agent = AgentId("legacy".into());
    let path = worktree::create(root, &agent, &[]).unwrap();
    let gitdir = git(&path, &["rev-parse", "--absolute-git-dir"], None);
    let marker = Path::new(&gitdir).join("vivarium-setup.json");
    // Worktrees created before the setup marker existed have none.
    fs::remove_file(&marker).unwrap();
    assert!(worktree::verify_for_agent(root, &agent, &path).is_err());
    assert!(worktree::verify_persisted(root, &agent, &path, true).is_err());
    assert!(!marker.exists());
    worktree::verify_persisted(root, &agent, &path, false).unwrap();
    assert!(marker.is_file());
    worktree::verify_for_agent(root, &agent, &path).unwrap();
    // A mismatched path still fails closed even for persisted worktrees.
    let other = AgentId("other".into());
    assert!(worktree::verify_persisted(root, &other, &path, false).is_err());
}

#[test]
fn registered_worktree_without_checkout_cannot_complete_setup() {
    let repo = Repo::new();
    let root = &repo.0;
    let agent = AgentId("no-checkout".into());
    let path = root.join(".vivarium/worktrees/no-checkout");
    git(
        root,
        &[
            "worktree",
            "add",
            "--no-checkout",
            "-b",
            "vivarium/no-checkout",
            path.to_str().unwrap(),
        ],
        None,
    );
    let gitdir = git(&path, &["rev-parse", "--absolute-git-dir"], None);
    let marker = Path::new(&gitdir).join("vivarium-setup.json");
    fs::write(root.join(".env"), "original").unwrap();

    let assert_incomplete = || {
        let error = worktree::create(root, &agent, &[".env".into()]).unwrap_err();
        assert!(
            error.to_string().contains("tracked checkout is incomplete"),
            "{error}"
        );
        assert!(path.is_dir());
        assert!(!path.join(".env").exists());
        assert!(!marker.exists());
    };
    assert_incomplete();
    git(&path, &["read-tree", "HEAD"], None);
    assert_incomplete();

    git(&path, &["read-tree", "-u", "--reset", "HEAD"], None);
    assert_eq!(
        worktree::create(root, &agent, &[".env".into()]).unwrap(),
        path
    );
    assert!(marker.is_file());
    assert_eq!(fs::read_to_string(path.join(".env")).unwrap(), "original");
}

#[test]
fn resumes_setup_after_git_worktree_add() {
    let repo = Repo::new();
    let root = &repo.0;
    let agent = AgentId("setup".into());
    let path = root.join(".vivarium/worktrees/setup");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "vivarium/setup",
            path.to_str().unwrap(),
        ],
        None,
    );
    fs::write(root.join(".env"), "original").unwrap();
    fs::write(root.join("extra"), "copy me").unwrap();
    symlink("absent", path.join(".env")).unwrap();

    assert_eq!(
        worktree::create(root, &agent, &[".env".into(), "extra".into()]).unwrap(),
        path
    );
    assert_eq!(
        fs::read_link(path.join(".env")).unwrap(),
        Path::new("absent")
    );
    assert_eq!(fs::read_to_string(path.join("extra")).unwrap(), "copy me");
    worktree::verify_for_agent(root, &agent, &path).unwrap();
}

#[test]
fn rejects_replaced_worktree_with_the_original_git_registration() {
    let repo = Repo::new();
    let root = &repo.0;
    let agent = AgentId("replaced".into());
    let path = worktree::create(root, &agent, &[]).unwrap();
    let original = path.with_extension("original");
    fs::rename(&path, &original).unwrap();
    fs::create_dir(&path).unwrap();
    fs::copy(original.join(".git"), path.join(".git")).unwrap();
    fs::write(path.join("editor-note"), "replacement file").unwrap();

    assert_eq!(
        git(&path, &["symbolic-ref", "HEAD"], None),
        "refs/heads/vivarium/replaced"
    );
    let error = worktree::verify_for_agent(root, &agent, &path).unwrap_err();
    assert!(
        error.to_string().contains("worktree identity mismatch"),
        "{error}"
    );
    assert!(worktree::create(root, &agent, &[]).is_err());
    assert_eq!(
        fs::read_to_string(path.join("editor-note")).unwrap(),
        "replacement file"
    );
    assert_eq!(
        fs::read_to_string(original.join("tracked")).unwrap(),
        "base\n"
    );
}

#[test]
fn recreates_missing_unregistered_worktree_from_existing_branch() {
    let repo = Repo::new();
    let agent = AgentId("branch-only".into());
    let path = worktree::create(&repo.0, &agent, &[]).unwrap();
    git(
        &repo.0,
        &["worktree", "remove", path.to_str().unwrap()],
        None,
    );
    let branch = "refs/heads/vivarium/branch-only";
    let tip = git(&repo.0, &["rev-parse", branch], None);

    assert!(!path.exists());
    assert_eq!(worktree::create(&repo.0, &agent, &[]).unwrap(), path);
    assert_eq!(git(&path, &["symbolic-ref", "HEAD"], None), branch);
    assert_eq!(git(&path, &["rev-parse", "HEAD"], None), tip);
    assert_eq!(fs::read_to_string(path.join("tracked")).unwrap(), "base\n");
}

#[test]
fn rejects_existing_branch_checked_out_at_another_path() {
    let repo = Repo::new();
    let agent = AgentId("mismatch".into());
    let other = repo.0.join("newline\npath");
    git(
        &repo.0,
        &[
            "worktree",
            "add",
            "-b",
            "vivarium/mismatch",
            other.to_str().unwrap(),
        ],
        None,
    );
    let expected = repo.0.join(".vivarium/worktrees/mismatch");
    let error = worktree::create(&repo.0, &agent, &[])
        .unwrap_err()
        .to_string();
    assert!(error.contains("conflicting Git registrations"), "{error}");
    assert!(!expected.exists());
    assert_eq!(
        git(&other, &["symbolic-ref", "HEAD"], None),
        "refs/heads/vivarium/mismatch"
    );
}

#[test]
fn rejects_existing_branch_at_a_different_tip() {
    let repo = Repo::new();
    let agent = AgentId("diverged".into());
    git(&repo.0, &["branch", "vivarium/diverged"], None);
    git(
        &repo.0,
        &["commit", "--allow-empty", "-m", "advance the base"],
        None,
    );
    let error = worktree::create(&repo.0, &agent, &[])
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("differs from the repository base"),
        "{error}"
    );
    assert!(!repo.0.join(".vivarium/worktrees/diverged").exists());
}

#[test]
fn preserves_registration_for_missing_worktree() {
    let repo = Repo::new();
    let agent = AgentId("missing".into());
    let path = worktree::create(&repo.0, &agent, &[]).unwrap();
    fs::remove_dir_all(&path).unwrap();
    let args = ["worktree", "list", "--porcelain"];
    let registered = git(&repo.0, &args, None);
    assert!(worktree::create(&repo.0, &agent, &[]).is_err());
    assert_eq!(git(&repo.0, &args, None), registered);
    assert!(!path.exists());
}

#[test]
fn checkpoint_preserves_staged_and_untracked_files_and_restore_snapshots_first() {
    let repo = Repo::new();
    let root = &repo.0;
    let original_head = git(root, &["rev-parse", "HEAD"], None);
    let index = fs::read(root.join(".git/index")).unwrap();
    fs::write(root.join("tracked"), "user working edit\n").unwrap();
    fs::write(root.join(".env"), "user env\n").unwrap();
    fs::write(root.join("unselected"), "user scratch\n").unwrap();
    fs::create_dir(root.join("config")).unwrap();
    fs::write(root.join("config/with space"), "included\n").unwrap();
    symlink("with space", root.join("config/link")).unwrap();

    let agent = AgentId("checkpoints".into());
    let listed = vec![".env".into(), "config".into()];
    let path = worktree::create(root, &agent, &listed).unwrap();
    assert_eq!(path, root.join(".vivarium/worktrees/checkpoints"));
    assert_eq!(fs::read_to_string(path.join("tracked")).unwrap(), "base\n");
    assert_eq!(fs::read_to_string(path.join(".env")).unwrap(), "user env\n");
    assert_eq!(
        fs::read_link(path.join("config/link")).unwrap(),
        Path::new("with space")
    );
    assert!(!path.join("unselected").exists());

    fs::write(path.join("tracked"), "staged state\n").unwrap();
    git(&path, &["update-index", "--", "tracked"], None);
    fs::write(path.join("tracked"), "unstaged state\n").unwrap();
    let agent_index = git(
        &path,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        None,
    );
    let staged_index = fs::read(&agent_index).unwrap();
    fs::write(path.join(".env"), "agent env one\n").unwrap();
    assert_eq!(worktree::snapshot(&path, &agent, &listed).unwrap(), 1);
    assert_eq!(fs::read(&agent_index).unwrap(), staged_index);

    fs::remove_file(path.join("tracked")).unwrap();
    fs::write(path.join(".env"), "agent env two\n").unwrap();
    fs::remove_file(path.join("config/link")).unwrap();
    fs::write(path.join("config/new"), "agent addition\n").unwrap();
    fs::write(path.join("unselected"), "agent scratch\n").unwrap();
    assert_eq!(worktree::restore(&path, &agent, 1, &listed).unwrap(), 2);
    assert_eq!(
        fs::read_to_string(path.join("tracked")).unwrap(),
        "unstaged state\n"
    );
    assert_eq!(git(&path, &["show", ":tracked"], None), "staged state");
    assert_eq!(
        fs::read_to_string(path.join(".env")).unwrap(),
        "agent env one\n"
    );
    assert_eq!(
        fs::read_link(path.join("config/link")).unwrap(),
        Path::new("with space")
    );
    assert!(!path.join("config/new").exists());
    assert_eq!(
        fs::read_to_string(path.join("unselected")).unwrap(),
        "agent scratch\n"
    );
    assert_eq!(
        git(
            &path,
            &["show", "refs/vivarium/checkpoints/cp-2:.env"],
            None
        ),
        "agent env two"
    );
    assert_eq!(worktree::restore(&path, &agent, 2, &listed).unwrap(), 3);
    assert!(!path.join("tracked").exists());
    assert_eq!(
        fs::read_to_string(path.join("config/new")).unwrap(),
        "agent addition\n"
    );

    assert_eq!(git(root, &["rev-parse", "HEAD"], None), original_head);
    assert_eq!(git(&path, &["rev-parse", "HEAD"], None), original_head);
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
    assert_eq!(
        fs::read_to_string(root.join("tracked")).unwrap(),
        "user working edit\n"
    );
    assert_eq!(fs::read_to_string(root.join(".env")).unwrap(), "user env\n");
}

struct RestoreRegistration;

impl worktree::CheckpointRegistration for RestoreRegistration {
    fn prepare(&self, minimum: u64, _: &str) -> Result<u64, vivarium_core::PlatformError> {
        Ok(minimum)
    }

    fn complete(&self, _: u64) -> Result<(), vivarium_core::PlatformError> {
        Ok(())
    }
}

#[test]
fn interrupted_restore_finishes_partial_checkout_and_consumes_staged_index_once() {
    let repo = Repo::new();
    let agent = AgentId("interrupted".into());
    let path = worktree::create(&repo.0, &agent, &[]).unwrap();
    let tracked = path.join("tracked");
    let env = path.join(".env");
    let added = path.join("added");
    let edited = path.join("edited");
    let nested = path.join("nested");
    let listed = [".env".to_owned(), "added".to_owned(), "nested".to_owned()];
    fs::write(&added, "target added file").unwrap();
    fs::write(&edited, "target tracked file").unwrap();
    fs::write(&nested, "target file").unwrap();
    git(&path, &["add", "edited"], None);
    fs::write(&tracked, "target index").unwrap();
    git(&path, &["add", "tracked"], None);
    fs::write(&tracked, "target working files").unwrap();
    fs::write(&env, "target env").unwrap();
    assert_eq!(worktree::snapshot(&path, &agent, &listed).unwrap(), 1);
    fs::write(&tracked, "before").unwrap();
    git(&path, &["add", "tracked"], None);
    fs::write(&env, "before env").unwrap();
    fs::remove_file(&added).unwrap();
    fs::write(&edited, "before edit").unwrap();
    fs::remove_file(&nested).unwrap();
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("child"), "before child").unwrap();

    let mut journal = None;
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        worktree::restore_registered(&path, &agent, 1, &listed, &RestoreRegistration, |update| {
            let worktree::RestoreUpdate::Prepared(plan) = update else {
                panic!("checkout should be interrupted before it is recorded");
            };
            journal = Some(plan.clone());
            fs::write(&tracked, "target working files").unwrap();
            fs::write(&added, "late untracked file").unwrap();
            fs::write(&edited, "late tracked edit").unwrap();
            panic!("crash after one working file was updated");
        })
        .unwrap();
    }));
    assert!(interrupted.is_err());
    let mut journal = journal.unwrap();
    assert_eq!(git(&path, &["show", ":tracked"], None), "before");
    assert_eq!(fs::read_to_string(&env).unwrap(), "before env");

    let gitdir = git(&path, &["rev-parse", "--absolute-git-dir"], None);
    let stage = Path::new(&gitdir).join(format!("vivarium-restore-{}.index", journal.saved));
    // Simulate a journal that survived while the staged index rename did not.
    let staged_index = fs::read(&stage).unwrap();
    fs::remove_file(&stage).unwrap();
    assert!(
        worktree::recover_restore(&path, &agent, 1, &journal, |_| panic!("stage is missing"))
            .is_err()
    );
    assert_eq!(git(&path, &["show", ":tracked"], None), "before");
    assert_eq!(fs::read_to_string(&env).unwrap(), "before env");
    fs::write(&stage, staged_index).unwrap();

    let mut recorded = None;
    assert!(
        worktree::recover_restore(&path, &agent, 1, &journal, |result| {
            assert!(stage.is_file());
            assert_eq!(git(&path, &["show", ":tracked"], None), "before");
            assert_eq!(fs::read_to_string(&env).unwrap(), "target env");
            recorded = Some(result.preserved.clone());
            Err(vivarium_core::PlatformError::Other(
                "interrupted after recording checkout".into(),
            ))
        })
        .is_err()
    );
    journal.checkout_ready = recorded;
    assert_eq!(
        journal.checkout_ready.as_deref().unwrap(),
        [PathBuf::from("added"), PathBuf::from("edited")]
    );
    assert!(stage.is_file());

    assert_eq!(fs::read_to_string(&added).unwrap(), "late untracked file");
    assert_eq!(fs::read_to_string(&edited).unwrap(), "late tracked edit");
    assert_eq!(fs::read_to_string(&nested).unwrap(), "target file");
    assert_eq!(
        fs::read_to_string(&tracked).unwrap(),
        "target working files"
    );
    assert_eq!(fs::read_to_string(&env).unwrap(), "target env");
    // An editor may write the old contents after checkout has finished.
    fs::write(&tracked, "before").unwrap();
    let installed = worktree::recover_restore(&path, &agent, 1, &journal, |_| {
        panic!("checkout is already recorded")
    })
    .unwrap();
    assert!(!stage.exists());
    assert_eq!(git(&path, &["show", ":tracked"], None), "target index");
    assert_eq!(fs::read_to_string(&tracked).unwrap(), "before");

    let replay = worktree::recover_restore(&path, &agent, 1, &journal, |_| {
        panic!("checkout is already recorded")
    })
    .unwrap();
    assert_eq!(fs::read_to_string(&tracked).unwrap(), "before");
    assert_eq!(replay.preserved, installed.preserved);
    assert_eq!(
        git(
            &path,
            &["for-each-ref", "--format=%(refname)", "refs/vivarium/"],
            None
        )
        .lines()
        .count(),
        2
    );
}

#[test]
fn missing_restore_stage_cannot_succeed_on_index_content_match_alone() {
    let repo = Repo::new();
    let agent = AgentId("matching-index".into());
    let path = worktree::create(&repo.0, &agent, &[]).unwrap();
    let tracked = path.join("tracked");
    fs::write(&tracked, "target working files").unwrap();
    assert_eq!(worktree::snapshot(&path, &agent, &[]).unwrap(), 1);
    fs::write(&tracked, "before").unwrap();
    let mut journal = None;
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        worktree::restore_registered(&path, &agent, 1, &[], &RestoreRegistration, |update| {
            let worktree::RestoreUpdate::Prepared(plan) = update else {
                panic!("checkout should be interrupted before it is recorded");
            };
            journal = Some(plan.clone());
            panic!("crash before updating the checkout");
        })
        .unwrap();
    }));
    assert!(interrupted.is_err());
    let mut journal = journal.unwrap();
    assert_eq!(
        git(&path, &["write-tree"], None),
        *journal.after_index.as_ref().unwrap()
    );
    let gitdir = git(&path, &["rev-parse", "--absolute-git-dir"], None);
    fs::remove_file(Path::new(&gitdir).join(format!("vivarium-restore-{}.index", journal.saved)))
        .unwrap();

    assert!(worktree::recover_restore(&path, &agent, 1, &journal, |_| {
        panic!("equal index contents do not prove that checkout ran")
    })
    .is_err());
    assert_eq!(fs::read_to_string(&tracked).unwrap(), "before");

    // A legacy journal with an equal index has to actually finish checkout.
    journal.after_index = None;
    worktree::recover_restore(&path, &agent, 1, &journal, |_| {
        assert_eq!(
            fs::read_to_string(&tracked).unwrap(),
            "target working files"
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn restore_refuses_to_overwrite_an_unselected_file_and_keeps_autosnapshot() {
    let repo = Repo::new();
    let root = &repo.0;
    let agent = AgentId("collision".into());
    fs::write(root.join(".env"), "checkpoint version").unwrap();
    let list = vec![".env".into()];
    let path = worktree::create(root, &agent, &list).unwrap();
    assert_eq!(worktree::snapshot(&path, &agent, &list).unwrap(), 1);
    fs::write(path.join(".env"), "current version").unwrap();
    let mut saved = None;
    assert!(
        worktree::restore_with_registration(&path, &agent, 1, &[], |checkpoint| {
            saved = Some(checkpoint);
            Ok(())
        })
        .is_err()
    );
    assert_eq!(saved, Some(2));
    assert_eq!(
        fs::read_to_string(path.join(".env")).unwrap(),
        "current version"
    );
    git(
        &path,
        &["rev-parse", "--verify", "refs/vivarium/collision/cp-2"],
        None,
    );
}
