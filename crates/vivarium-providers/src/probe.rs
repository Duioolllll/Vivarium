//! Shared bounded detection helpers for adapters with a known CLI shape.
//!
//! Locating mirrors the v0.1 probes exactly (init stat check in
//! `vivarium-cli/src/init/detect.rs:54-64`, daemon `executable()` in
//! `vivarium-daemon/src/integration.rs:309-315`): a path-like name is
//! checked directly, a bare name is searched in the given directories, and
//! only a regular file with an execute bit counts — locating never runs
//! the candidate.
//!
//! Version probing is the one deliberate extension over the v0.1 init
//! probes (which never execute anything): ARCHITECTURE §5 requires
//! `detect` to report a bounded version. It runs `<exe> --version` with a
//! hard deadline, kills the child on expiry, caps the output read, and
//! treats a non-zero exit, a timeout, or unparsable output as
//! `version = None` (the executable itself is still reported found).

use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::{Capability, CapabilityKey, CapabilitySet, DetectEnv};

/// Default budget for one `--version` probe. The installed Codex/OpenCode
/// CLIs answer in ~0.05-0.15 s locally (research/providers-a §1.2/§4.2);
/// this leaves wide headroom for a cold cache while staying bounded.
pub(crate) const DEFAULT_VERSION_TIMEOUT: Duration = Duration::from_secs(5);

/// Read at most this many bytes of version output.
const MAX_VERSION_OUTPUT: u64 = 64 * 1024;

/// True when `path` is a regular file with any execute bit (unix).
pub fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Locate `env.executable_name` without executing it. A name containing a
/// path separator (absolute or multi-component) is checked directly;
/// otherwise `env.path_dirs` are searched in order.
pub(crate) fn locate(env: &DetectEnv) -> Option<PathBuf> {
    locate_executable(Path::new(&env.executable_name), &env.path_dirs)
}

/// The one executable-location rule shared by every caller (providers
/// detect, daemon detection/identity, CLI init detection): a path-like
/// name (absolute or multi-component) is checked directly, a bare name
/// is searched in `path_dirs` in order, and only a regular file with an
/// execute bit counts. Locating never runs the candidate.
pub fn locate_executable(name: &Path, path_dirs: &[PathBuf]) -> Option<PathBuf> {
    if name.is_absolute() || name.components().count() > 1 {
        return is_executable_file(name).then(|| name.to_path_buf());
    }
    path_dirs
        .iter()
        .map(|dir| dir.join(name))
        .find(|path| is_executable_file(path))
}

/// Run `<exe> --version` bounded by `timeout`; return the parsed version.
/// Any failure (spawn error, non-zero exit, timeout, garbage output)
/// yields `None`.
pub(crate) fn probe_version(exe: &Path, timeout: Duration) -> Option<String> {
    probe_version_with(exe, timeout, parse_version)
}

/// Like [`probe_version`], but with a caller-supplied banner parser, for
/// CLIs whose `--version` shape the shared dotted-version grammar cannot
/// express (e.g. Copilot's sentence-final period, `1.0.123.`). The
/// bounding itself (deadline kill, output cap, non-zero exit) is shared,
/// so no adapter re-implements the timeout logic.
pub(crate) fn probe_version_with(
    exe: &Path,
    timeout: Duration,
    parse: fn(&str) -> Option<String>,
) -> Option<String> {
    let deadline = Instant::now() + timeout;
    let mut child = spawn_version(exe, deadline)?;
    let mut out = child.stdout.take()?;
    set_nonblocking(&out);
    let mut bytes: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    let mut eof = false;
    let status = loop {
        if !eof {
            match out.read(&mut buf) {
                Ok(0) => eof = true,
                Ok(count) => {
                    let room = (MAX_VERSION_OUTPUT as usize).saturating_sub(bytes.len());
                    bytes.extend_from_slice(&buf[..count.min(room)]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => {
                    kill_group(&mut child);
                    return None;
                }
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if eof {
                    break status;
                }
                // The child exited but a grandchild may still hold the
                // pipe open; keep draining only until the deadline.
            }
            Ok(None) => {}
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            kill_group(&mut child);
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    if !status.success() {
        return None;
    }
    parse(std::str::from_utf8(&bytes).ok()?)
}

/// Put the probe stdout pipe into nonblocking mode so the read loop can
/// enforce its deadline even when a grandchild holds the write end open.
#[cfg(unix)]
fn set_nonblocking(out: &std::process::ChildStdout) {
    // SAFETY: fd is a live pipe read end owned by `out`; fcntl only
    // toggles O_NONBLOCK on it.
    unsafe {
        let fd = out.as_raw_fd();
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

#[cfg(not(unix))]
fn set_nonblocking(_out: &std::process::ChildStdout) {}

/// Kill the probe child's whole process group (the child is spawned as
/// a group leader), so a grandchild keeping stdout open cannot outlive
/// the deadline. Falls back to killing just the child off-unix.
fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // SAFETY: negative pid targets the child's own process group,
        // whose leader pid is the (live or zombie) child. ESRCH when the
        // group is already gone is harmless.
        let _ = unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    }
    let _ = child.kill();
}

/// `ETXTBSY` (26 on Linux and the BSDs). `io::ErrorKind::ExecutableFileBusy`
/// needs Rust 1.83, above this crate's MSRV.
const ETXTBSY: i32 = 26;

/// Spawn `<exe> --version`. `exec` of a just-written file fails with
/// ETXTBSY while any process still holds a write descriptor to it — for
/// example a child another thread forked while the writer's descriptor
/// was open, in the window before that child's own `exec`. That error is
/// transient, so it is retried until `deadline`; any other spawn error
/// is final.
fn spawn_version(exe: &Path, deadline: Instant) -> Option<std::process::Child> {
    loop {
        let mut command = Command::new(exe);
        command
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(unix)]
        command.process_group(0);
        match command.spawn() {
            Ok(child) => return Some(child),
            Err(error)
                if error.raw_os_error() == Some(ETXTBSY) && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
}

/// Extract a dotted version (`0.172.0`, `2.3.2`) from CLI banner text such
/// as `codex-cli 0.172.0` or `opencode v2.3.2`. The first token that is an
/// optional `v` followed by digits-and-dots (with at least one dot) wins;
/// a leading `v` is stripped. Returns `None` when no token qualifies.
pub(crate) fn parse_version(text: &str) -> Option<String> {
    text.split_whitespace().find_map(|token| {
        let token = token.trim_end_matches(|ch: char| !(ch.is_ascii_digit() || ch == '.'));
        let token = token
            .strip_prefix('v')
            .or_else(|| token.strip_prefix('V'))
            .unwrap_or(token);
        let valid = !token.is_empty()
            && token.contains('.')
            && !token.starts_with('.')
            && !token.ends_with('.')
            && token
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
        valid.then(|| token.to_owned())
    })
}

/// Capability claims shared by the named adapters: L1 (generic runtime)
/// works for any executable that was found; every L2 item is documented
/// upstream (PROVIDER_COMPATIBILITY §3) but unverified here, so it stays
/// `unverified` (P-3) until a verification run proves it. When nothing was
/// found, everything is `unavailable` on this host.
pub(crate) fn l1_supported_l2_unverified(found: bool) -> CapabilitySet {
    let mut set = CapabilitySet::new();
    for key in CapabilityKey::ALL {
        let claim = if !found {
            Capability::Unavailable
        } else if key.is_l2() {
            Capability::Unverified
        } else {
            Capability::Supported
        };
        set.insert(key, claim);
    }
    set
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    /// Unique temp dir per call (same pattern as the lib.rs tests).
    fn tempdir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("vv-providers-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn version_probe_retries_a_busy_executable() {
        // A write descriptor still open on the script makes `exec` fail
        // with ETXTBSY (as when a concurrently forked child inherited the
        // writer's descriptor). The probe must retry that transient error
        // within its deadline instead of reporting no version.
        let dir = tempdir("busy");
        let exe = script(&dir, "busy-cli", "#!/bin/sh\necho 'busy-cli 1.2.3'\n");
        let writer = fs::OpenOptions::new().write(true).open(&exe).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(writer);
        });
        let version = probe_version(&exe, Duration::from_secs(5));
        release.join().unwrap();
        assert_eq!(version.as_deref(), Some("1.2.3"));
        // A busy file that never becomes free is still bounded.
        let writer = fs::OpenOptions::new().write(true).open(&exe).unwrap();
        let started = Instant::now();
        assert_eq!(probe_version(&exe, Duration::from_millis(100)), None);
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(writer);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn locate_searches_path_dirs_in_order_without_executing() {
        let dir = tempdir("locate");
        let exe = script(&dir, "codex", "#!/bin/sh\nexit 99\n");
        let env = DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "codex".into(),
        };
        assert_eq!(locate(&env), Some(exe.clone()));
        // A non-executable file and a directory do not count (v0.1 rule).
        fs::write(dir.join("claude"), "no exec bit").unwrap();
        fs::create_dir(dir.join("gemini")).unwrap();
        for name in ["claude", "gemini", "missing"] {
            let env = DetectEnv {
                path_dirs: vec![dir.clone()],
                executable_name: name.into(),
            };
            assert_eq!(locate(&env), None, "{name}");
        }
        // Path-like names are checked directly, PATH is not consulted.
        let env = DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: exe.to_string_lossy().into_owned(),
        };
        assert_eq!(locate(&env), Some(exe.clone()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn locate_executable_direct_semantics() {
        let dir = tempdir("locate-direct");
        let exe = script(&dir, "codex", "#!/bin/sh\nexit 99\n");
        let dirs = vec![dir.clone()];
        assert_eq!(
            locate_executable(Path::new("codex"), &dirs),
            Some(exe.clone())
        );
        assert_eq!(locate_executable(Path::new("missing"), &dirs), None);
        assert_eq!(
            locate_executable(&exe, &[]),
            Some(exe.clone()),
            "absolute path is checked directly, dirs ignored"
        );
        let missing_abs = dir.join("nope");
        assert_eq!(locate_executable(&missing_abs, &dirs), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_version_parses_banner_and_bounds_slow_binaries() {
        let dir = tempdir("version");
        let fast = script(&dir, "codex", "#!/bin/sh\necho 'codex-cli 0.172.0'\n");
        assert_eq!(
            probe_version(&fast, Duration::from_secs(5)).as_deref(),
            Some("0.172.0")
        );
        let slow = script(&dir, "slow", "#!/bin/sh\nexec sleep 30\n");
        let started = Instant::now();
        assert_eq!(probe_version(&slow, Duration::from_millis(100)), None);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "slow probe must be killed at the deadline, took {:?}",
            started.elapsed()
        );
        let garbage = script(&dir, "garbage", "#!/bin/sh\necho 'hello world'\n");
        assert_eq!(probe_version(&garbage, Duration::from_secs(5)), None);
        let failing = script(
            &dir,
            "failing",
            "#!/bin/sh\necho 'codex-cli 9.9.9'\nexit 3\n",
        );
        assert_eq!(probe_version(&failing, Duration::from_secs(5)), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_version_extracts_dotted_versions() {
        for (text, want) in [
            ("codex-cli 0.172.0\n", Some("0.172.0")),
            ("opencode v2.3.2", Some("2.3.2")),
            ("2.1.339 (Claude Code)", Some("2.1.339")),
            ("cargo 1.80.0 (abc123 2024-01-01)", Some("1.80.0")),
            ("tool version 1.2", Some("1.2")),
            ("hello world", None),
            ("", None),
            ("no digits at all", None),
            ("tool 2024", None),
            ("tool v1.", None),
        ] {
            assert_eq!(parse_version(text).as_deref(), want, "{text:?}");
        }
    }

    #[test]
    fn probe_version_with_uses_caller_parser_with_same_bounds() {
        fn strip_trailing_dot(text: &str) -> Option<String> {
            text.split_whitespace()
                .find_map(|t| t.trim_end_matches('.').strip_prefix("ver:"))
                .map(str::to_owned)
        }
        let dir = tempdir("version-with");
        let exe = script(&dir, "tool", "#!/bin/sh\necho 'tool ver:1.0.123.'\n");
        assert_eq!(
            probe_version_with(&exe, Duration::from_secs(5), strip_trailing_dot).as_deref(),
            Some("1.0.123")
        );
        // The shared parser still rejects the sentence-final period.
        assert_eq!(probe_version(&exe, Duration::from_secs(5)), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_version_bounds_grandchild_holding_stdout() {
        // The shell exits after printing, but its `sleep` grandchild
        // inherits stdout and holds the pipe open. The probe must still
        // return at its deadline (and kill the group), not block in read.
        let dir = tempdir("grandchild");
        let pidfile = dir.join("grandchild.pid");
        let exe = script(
            &dir,
            "holder",
            &format!(
                "#!/bin/sh\nsleep 3600 & echo $! > {} ; echo 'holder-cli 1.2.3'\n",
                pidfile.display()
            ),
        );
        let started = Instant::now();
        assert_eq!(probe_version(&exe, Duration::from_millis(300)), None);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "probe must stay bounded with a grandchild holding stdout, took {:?}",
            started.elapsed()
        );
        let pid: i32 = fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Path::new(&format!("/proc/{pid}")).exists() {
            assert!(
                Instant::now() < deadline,
                "grandchild {pid} must be killed with the probe group"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capability_helper_claims_no_l2_without_evidence() {
        let found = l1_supported_l2_unverified(true);
        assert!(found.l1_fully_supported());
        for key in CapabilityKey::ALL {
            let want = if key.is_l2() {
                Capability::Unverified
            } else {
                Capability::Supported
            };
            assert_eq!(found.get(key), want, "{}", key.as_str());
        }
        let missing = l1_supported_l2_unverified(false);
        assert!(!missing.l1_fully_supported());
        for key in CapabilityKey::ALL {
            assert_eq!(
                missing.get(key),
                Capability::Unavailable,
                "{}",
                key.as_str()
            );
        }
    }
}
