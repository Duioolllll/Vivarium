use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use vivarium_core::{
    config::{AgentConfig, Config},
    AgentId,
};

#[derive(Debug, Clone)]
pub struct Paths {
    pub socket: PathBuf,
    pub state: PathBuf,
    pub runtime: PathBuf,
    pub config: PathBuf,
}

impl Paths {
    pub fn from_env() -> Result<Self> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME is not set")?;
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .context("XDG_RUNTIME_DIR is not set")?;
        let state = std::env::var_os("XDG_STATE_HOME")
            .map_or_else(|| home.join(".local/state"), PathBuf::from);
        let config =
            std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from);
        Ok(Self {
            socket: runtime.join("vivarium.sock"),
            runtime: runtime.join("vivarium"),
            state: state.join("vivarium"),
            config: config.join("vivarium/vivarium.toml"),
        })
    }

    pub fn prepare(&self) -> Result<()> {
        private_dir(&self.state)?;
        private_dir(&self.runtime)?;
        Ok(())
    }
}

pub(crate) fn private_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let metadata = fs::symlink_metadata(path)?;
    // SAFETY: geteuid takes no arguments and reads the effective uid.
    let euid = unsafe { libc::geteuid() };
    if !metadata.is_dir() || metadata.uid() != euid || metadata.mode() & 0o077 != 0 {
        bail!(
            "check permissions on private directory ({})",
            path.display()
        );
    }
    Ok(())
}

fn optional_text(path: &Path) -> Result<Option<String>> {
    // O_NONBLOCK so opening a FIFO cannot block daemon start forever;
    // the regular-file check below then rejects it promptly. Symlinks
    // are followed (v0.1 read_to_string followed them; only the
    // repository config refuses a final symlink, see optional_repo_text).
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to read config ({})", path.display()))
        }
    };
    let metadata = file
        .metadata()
        .with_context(|| format!("failed to read config ({})", path.display()))?;
    if !metadata.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    let mut contents = String::new();
    (&file)
        .take(REPO_CONFIG_MAX_BYTES + 1)
        .read_to_string(&mut contents)
        .with_context(|| format!("failed to read config ({})", path.display()))?;
    if contents.len() as u64 > REPO_CONFIG_MAX_BYTES {
        bail!("{} exceeds the 1 MiB size limit", path.display());
    }
    Ok(Some(contents))
}

/// Matches `vivarium config`, which reads the repository file without following
/// a final symlink and only accepts a regular file of at most 1 MiB.
const REPO_CONFIG_MAX_BYTES: u64 = 1024 * 1024;

fn optional_repo_text(path: &Path) -> Result<Option<String>> {
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            bail!(
                "refusing symlinked repository config ({}); use a regular file",
                path.display()
            )
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to read config ({})", path.display()))
        }
    };
    let metadata = file
        .metadata()
        .with_context(|| format!("failed to read config ({})", path.display()))?;
    if !metadata.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    let mut contents = String::new();
    (&file)
        .take(REPO_CONFIG_MAX_BYTES + 1)
        .read_to_string(&mut contents)
        .with_context(|| format!("failed to read config ({})", path.display()))?;
    if contents.len() as u64 > REPO_CONFIG_MAX_BYTES {
        bail!("{} exceeds the 1 MiB size limit", path.display());
    }
    Ok(Some(contents))
}

/// Slice unit name from the trusted global config only (D93).
/// Repository config is never consulted here.
pub fn configured_slice(global: &Path) -> Result<String> {
    let text = optional_text(global)?;
    Ok(Config::from_toml(text.as_deref(), None)?.slice)
}

pub(crate) fn load_config(global: &Path, repo: Option<&Path>) -> Result<Config> {
    let global = optional_text(global)?;
    let local = repo
        .map(|path| optional_repo_text(&path.join(".vivarium/vivarium.toml")))
        .transpose()?
        .flatten();
    Ok(Config::from_toml(global.as_deref(), local.as_deref())?)
}

pub fn gate_wait_limit(paths: &Paths, cwd: &Path) -> Result<std::time::Duration> {
    let repo = crate::engine::repository(cwd).unwrap_or_else(|_| cwd.to_owned());
    let config = load_config(&paths.config, Some(&repo))?;
    Ok(std::time::Duration::from_secs(config.gate.build.max_wait_s))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

pub fn matches_shim(path: &Path, argv: &[String]) -> Result<bool> {
    let text = fs::read_to_string(path)?;
    let config = Config::from_toml(Some(&text), None)?;
    Ok(config.gate.build.matches(argv) || config.external.docker.reservation_bytes(argv).is_some())
}

pub(crate) fn prepare_command(
    runtime: &Path,
    worktree: &Path,
    agent: &AgentId,
    config: &Config,
    provider: &AgentConfig,
) -> Result<(PathBuf, Vec<String>)> {
    let cli = std::env::current_exe()?;
    let shim_dir =
        install_shims(runtime, agent, &cli, config).context("cannot install PATH shims")?;
    let mut argv = vec![provider.cmd.clone()];
    if provider.hooks.as_deref() == Some("codex-notify") {
        let setting =
            codex_notify(worktree, &cli, agent).context("cannot configure the Codex hook")?;
        argv.extend(["-c".into(), setting]);
    }
    Ok((shim_dir, argv))
}

fn install_shims(root: &Path, agent: &AgentId, cli: &Path, config: &Config) -> Result<PathBuf> {
    let dir = shim_dir(root, agent)?;
    private_dir(&dir)?;
    let config_path = dir.join(".matches.toml");
    fs::write(&config_path, toml::to_string(config)?)?;

    // A wildcard first word can match any executable present on PATH at launch.
    let programs: Vec<_> = config
        .gate
        .build
        .patterns
        .iter()
        .chain(&config.external.docker.patterns)
        .filter_map(|pattern| pattern.split_whitespace().next())
        .collect();
    let all_programs = programs.contains(&"*");
    let paths = std::env::var_os("PATH").unwrap_or_default();
    let mut commands = BTreeMap::new();
    for path in std::env::split_paths(&paths).filter(|path| path.is_absolute()) {
        let Ok(entries) = fs::read_dir(path) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_text) = name.to_str() else {
                continue;
            };
            if matches!(name_text, "vivarium" | ".matches.toml")
                || (!all_programs && !programs.contains(&name_text))
            {
                continue;
            }
            let candidate = entry.path();
            if fs::metadata(&candidate).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0) {
                commands.entry(name).or_insert(candidate);
            }
        }
    }

    let cli = text_path(cli)?;
    let config_path = text_path(&config_path)?;
    for (name, executable) in commands {
        let Ok(executable) = text_path(&executable) else {
            continue;
        };
        let Some(name_text) = name.to_str() else {
            continue;
        };
        let script = format!(
            "#!/bin/sh\nexec {} __shim --config {} --agent {} --name {} -- {} \"$@\"\n",
            shell_quote(&cli),
            shell_quote(&config_path),
            shell_quote(&agent.0),
            shell_quote(name_text),
            shell_quote(&executable),
        );
        let path = dir.join(name);
        let mut file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o700)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        file.write_all(script.as_bytes())?;
    }
    Ok(dir)
}

fn shim_dir(root: &Path, agent: &AgentId) -> Result<PathBuf> {
    let name = Path::new(&agent.0);
    if name.file_name() != Some(name.as_os_str()) {
        bail!("invalid agent ID");
    }
    Ok(root.join("shims").join(name))
}

pub(crate) const RETIRED_SHIMS: &str = "retired-shims";

/// Remove the active shim path before a later launch can reuse it. A worker
/// deletes retired directories without walking the active shim tree.
pub(crate) fn retire_shims(root: &Path, agent: &AgentId) -> Result<bool> {
    let dir = shim_dir(root, agent)?;
    let parent = root.join("shims");
    match fs::symlink_metadata(&parent) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => bail!("expected a directory at {}", parent.display()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    }
    let retired = root.join(RETIRED_SHIMS);
    private_dir(&retired)?;
    let mut nonce = [0u8; 16];
    getrandom::getrandom(&mut nonce).map_err(|_| anyhow!("cannot retire the shim directory"))?;
    let target = retired.join(format!("{:032x}", u128::from_le_bytes(nonce)));
    match fs::rename(dir, target) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn text_path(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("path must be UTF-8"))
}

fn codex_notify(worktree: &Path, cli: &Path, agent: &AgentId) -> Result<String> {
    #[derive(Serialize)]
    struct Notify {
        notify: Vec<String>,
    }
    let dir = worktree.join(".vivarium");
    fs::create_dir_all(&dir)?;
    if fs::symlink_metadata(&dir)?.is_symlink() {
        bail!("hook config path is a symlink");
    }
    let path = dir.join(format!("codex-notify-{}.toml", agent.0));
    let temp = path.with_extension("tmp");
    match fs::remove_file(&temp) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let notify = Notify {
        notify: vec![
            text_path(cli)?,
            "event".into(),
            "--agent".into(),
            agent.0.clone(),
            "codex-notify".into(),
        ],
    };
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    file.write_all(toml::to_string(&notify)?.as_bytes())?;
    fs::rename(temp, path)?;
    // Codex ignores notify in the project config layer. Apply the saved value
    // explicitly to this invocation.
    let notify = notify.notify.into_iter().map(toml::Value::String).collect();
    Ok(format!("notify={}", toml::Value::Array(notify)))
}

pub(crate) fn executable(name: &OsStr) -> bool {
    // Shared locate rule (providers probe). Difference from the previous
    // join-search: a relative multi-component name is now checked
    // directly instead of under each PATH dir. All current callers pass
    // bare names ("tmux", "git"), where the semantics are identical.
    let dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).collect())
        .unwrap_or_default();
    vivarium_providers::locate_executable(Path::new(name), &dirs).is_some()
}

/// Resolve the configured executable before the per-agent PATH shims are added.
/// Repo-local executables have the same identity in equivalent linked checkouts.
pub(crate) fn binary_identity(
    cwd: &Path,
    program: &str,
) -> Option<vivarium_core::history::BinaryIdentity> {
    binary_identity_in(cwd, program, std::env::var_os("PATH").as_deref())
}

fn binary_identity_in(
    cwd: &Path,
    program: &str,
    search_path: Option<&OsStr>,
) -> Option<vivarium_core::history::BinaryIdentity> {
    let cwd = fs::canonicalize(cwd).ok()?;
    let resolve = |path: PathBuf, relative: bool| {
        let path = fs::canonicalize(path).ok()?;
        let metadata = fs::metadata(&path).ok()?;
        (metadata.is_file() && metadata.mode() & 0o111 != 0).then_some((path, metadata, relative))
    };
    let (path, metadata, relative) = if program.contains('/') {
        resolve(cwd.join(program), Path::new(program).is_relative())?
    } else {
        std::env::split_paths(search_path?).find_map(|directory| {
            resolve(cwd.join(&directory).join(program), directory.is_relative())
        })?
    };
    let size = metadata.len();
    let local = relative.then(|| path.strip_prefix(&cwd).ok()).flatten();
    let (path, mtime_secs, mtime_nanos, fingerprint) = match local {
        Some(relative) => (
            relative.to_owned(),
            0,
            0,
            Some(fingerprint(&path, &metadata)?),
        ),
        None => (path, metadata.mtime(), metadata.mtime_nsec(), None),
    };
    Some(vivarium_core::history::BinaryIdentity {
        path,
        size,
        mtime_secs,
        mtime_nanos,
        fingerprint,
    })
}

fn fingerprint(path: &Path, metadata: &fs::Metadata) -> Option<u64> {
    const MAX_SIZE: u64 = 64 * 1024 * 1024;
    const MAX_ENTRIES: usize = 256;
    type Key = (u64, u64, u64, i64, i64, i64, i64);
    static CACHE: LazyLock<Mutex<BTreeMap<Key, u64>>> = LazyLock::new(Mutex::default);
    let key = |m: &fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    };
    if metadata.len() > MAX_SIZE {
        return None;
    }
    let expected = key(metadata);
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || key(&opened) != expected {
        return None;
    }
    if let Some(hash) = CACHE.lock().ok()?.get(&expected).copied() {
        return Some(hash);
    }
    // FNV-1a is stable across process restarts and requires no extra dependency.
    let mut hash = vivarium_core::history::FNV1A64_INIT;
    let mut buffer = [0; 8192];
    let mut reader = (&mut file).take(MAX_SIZE + 1);
    let mut len = 0;
    loop {
        let count = reader.read(&mut buffer).ok()?;
        if count == 0 {
            break;
        }
        len += count as u64;
        hash = vivarium_core::history::fnv1a64_update(hash, &buffer[..count]);
    }
    if len != metadata.len() || key(&file.metadata().ok()?) != expected {
        return None;
    }
    let mut cache = CACHE.lock().ok()?;
    if cache.len() >= MAX_ENTRIES {
        cache.clear();
    }
    cache.insert(expected, hash);
    Some(hash)
}

#[cfg(test)]
mod tests {
    #[test]
    fn repository_config_must_be_a_regular_file_like_the_cli_reads() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("global.toml");
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join(".vivarium")).unwrap();
        let config = repo.join(".vivarium/vivarium.toml");
        let target = dir.path().join("elsewhere.toml");
        fs::write(&target, "[gate.build]\nmax_wait_s = 30\n").unwrap();

        std::os::unix::fs::symlink(&target, &config).unwrap();
        let error = load_config(&global, Some(&repo)).unwrap_err().to_string();
        assert!(
            error.contains("refusing symlinked repository config"),
            "{error}"
        );

        fs::remove_file(&config).unwrap();
        fs::create_dir(&config).unwrap();
        let error = load_config(&global, Some(&repo)).unwrap_err().to_string();
        assert!(error.contains("is not a regular file"), "{error}");

        fs::remove_dir(&config).unwrap();
        fs::write(&config, "x".repeat(1024 * 1024 + 1)).unwrap();
        let error = load_config(&global, Some(&repo)).unwrap_err().to_string();
        assert!(error.contains("1 MiB"), "{error}");

        fs::write(&config, "[gate.build]\nmax_wait_s = 30\n").unwrap();
        assert_eq!(
            load_config(&global, Some(&repo))
                .unwrap()
                .gate
                .build
                .max_wait_s,
            30
        );
        fs::remove_file(&config).unwrap();
        assert_eq!(
            load_config(&global, Some(&repo))
                .unwrap()
                .gate
                .build
                .max_wait_s,
            Config::default().gate.build.max_wait_s
        );
    }

    use super::*;

    #[test]
    fn fifo_global_config_fails_promptly() {
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("vivarium.toml");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let started = Instant::now();
        let error = configured_slice(&fifo).unwrap_err().to_string();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "FIFO global config must fail promptly, took {:?}",
            started.elapsed()
        );
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    fn symlinked_global_config_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.toml");
        fs::write(&target, "slice = \"vvtest-linked.slice\"\n").unwrap();
        let link = dir.path().join("vivarium.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(configured_slice(&link).unwrap(), "vvtest-linked.slice");
    }

    #[test]
    fn fingerprint_rejects_a_replaced_executable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent");
        fs::write(&path, "original").unwrap();
        let expected = fs::metadata(&path).unwrap();
        let original = dir.path().join("original");
        fs::rename(&path, &original).unwrap();
        std::os::unix::fs::symlink(&original, &path).unwrap();
        assert!(fingerprint(&path, &expected).is_none());

        fs::remove_file(&path).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success());
        let (send, recv) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _dir = dir;
            send.send(fingerprint(&path, &expected)).unwrap();
        });
        assert_eq!(
            recv.recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
            None
        );
    }

    #[test]
    fn unhashable_first_path_match_leaves_identity_unknown() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        fs::create_dir(&first).unwrap();
        let program = first.join("agent");
        let file = File::create(&program).unwrap();
        file.set_len(65 * 1024 * 1024).unwrap();
        file.set_permissions(fs::Permissions::from_mode(0o700))
            .unwrap();
        let second = dir.path().join("agent");
        fs::write(&second, "second").unwrap();
        fs::set_permissions(second, fs::Permissions::from_mode(0o700)).unwrap();

        let search_path = OsStr::new("first:.");
        assert!(binary_identity_in(dir.path(), "agent", Some(search_path)).is_none());
        assert!(binary_identity_in(dir.path(), "agent", Some(OsStr::new("."))).is_some());
    }

    #[test]
    fn repo_local_executable_identity_matches_across_checkouts() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let checkout = dir.path().join("checkout");
        for (root, seconds) in [(&repo, 1), (&checkout, 2)] {
            fs::create_dir(root).unwrap();
            let program = root.join("agent");
            fs::write(&program, "#!/bin/sh\necho first\n").unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
            File::open(program)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
        }

        let admission = binary_identity(&repo, "./agent").unwrap();
        let launch = binary_identity(&checkout, "./agent").unwrap();
        assert_eq!(admission, launch);
        assert_eq!(launch.path, Path::new("agent"));
        let program = checkout.join("agent");
        fs::write(&program, "#!/bin/sh\necho other\n").unwrap();
        let changed = binary_identity(&checkout, "./agent").unwrap();
        assert_eq!(changed.size, launch.size);
        assert_ne!(changed, launch);
    }
}
