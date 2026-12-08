use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use vivarium_sys::run_bounded;

use super::save;
use crate::linux::{connect_daemon, PROBE_TIMEOUT};

const UNIT: &str = "vivarium.service";
pub(super) const UNIT_TEXT: &str = include_str!("../../systemd/vivarium.service");

pub(super) const MANUAL: &str =
    "Start the daemon manually with `vivarium daemon` in a terminal or tmux.\n\
For a background daemon, create ~/.local/state/vivarium if needed and run:\n\
  nohup vivarium daemon >~/.local/state/vivarium/daemon.log 2>&1 &\n\
Without cgroup delegation, Vivarium uses process groups without memory.max.";

pub(super) struct Systemd {
    runtime: Option<PathBuf>,
    timeout: Duration,
}

impl Systemd {
    pub fn new(interactive: bool) -> Self {
        Self {
            runtime: std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
            timeout: if interactive {
                Duration::from_secs(5)
            } else {
                Duration::from_millis(325)
            },
        }
    }

    fn systemctl(&self, args: &[&str], timeout: Duration) -> Result<Output> {
        Ok(run_bounded(
            Command::new("systemctl")
                .args(["--user", "--no-pager", "--no-ask-password"])
                .args(args),
            timeout,
        )?)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct State {
    enabled: bool,
    active: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Reload,
    EnableAndStart,
    Enable,
    Start,
    Stop,
    Disable,
}

trait ServiceManager {
    fn available(&self) -> bool;
    fn state(&self) -> Result<State>;
    fn execute(&self, action: Action) -> Result<()>;
}

impl ServiceManager for Systemd {
    fn available(&self) -> bool {
        self.runtime
            .as_ref()
            .is_some_and(|runtime| runtime.join("systemd/private").exists())
            && self
                .systemctl(&["is-system-running"], PROBE_TIMEOUT)
                .is_ok_and(|out| {
                    matches!(
                        String::from_utf8_lossy(&out.stdout).trim(),
                        "running" | "degraded"
                    )
                })
    }

    fn state(&self) -> Result<State> {
        let output = self.systemctl(
            &[
                "show",
                "--property=LoadState,UnitFileState,ActiveState",
                UNIT,
            ],
            self.timeout,
        )?;
        let text = String::from_utf8_lossy(&output.stdout);
        let field = |key: &str| {
            text.lines()
                .filter_map(|line| line.split_once('='))
                .find_map(|(name, value)| (key == name).then_some(value))
        };
        if field("LoadState") == Some("not-found") && field("ActiveState") == Some("inactive") {
            return Ok(State::default());
        }
        if !output.status.success() {
            return Err(systemctl_error("show", &output));
        }
        let enabled = match field("UnitFileState") {
            Some("enabled" | "enabled-runtime") => true,
            Some("disabled") => false,
            state => bail!("cannot manage {UNIT} with unit file state {state:?}"),
        };
        let active = match field("ActiveState") {
            Some("active") => true,
            Some("inactive" | "failed") => false,
            state => bail!("cannot manage {UNIT} with active state {state:?}"),
        };
        Ok(State { enabled, active })
    }

    fn execute(&self, action: Action) -> Result<()> {
        let args: &[&str] = match action {
            Action::Reload => &["daemon-reload"],
            Action::EnableAndStart => &["enable", "--now", UNIT],
            Action::Enable => &["enable", UNIT],
            Action::Start => &["start", UNIT],
            Action::Stop => &["stop", UNIT],
            Action::Disable => &["disable", UNIT],
        };
        let output = self.systemctl(args, self.timeout)?;
        if !output.status.success() {
            return Err(systemctl_error(args[0], &output));
        }
        Ok(())
    }
}

fn systemctl_error(verb: &str, output: &Output) -> anyhow::Error {
    anyhow!(
        "systemctl --user {verb} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

pub(super) fn available(manager: &Systemd) -> bool {
    manager.available()
}

pub(super) enum Start<T> {
    Manual,
    AlreadyRunning(T),
    Managed { report: T, backup: Option<PathBuf> },
}

pub(super) fn start<T>(
    manager: &Systemd,
    confirm_replace: impl FnOnce(&str) -> Result<bool>,
    verify: impl FnOnce() -> Result<T>,
) -> Result<Start<T>> {
    let dir = save::config_dir()?;
    let socket = manager
        .runtime
        .as_ref()
        .map(|runtime| runtime.join("vivarium.sock"));
    let lock = save::open_directory(&dir, false).context("cannot open the config directory")?;
    save::lock(&lock)?;
    let running = socket
        .as_deref()
        .is_some_and(|path| connect_daemon(path).is_ok());
    let path = dir.join("systemd/user").join(UNIT);
    configure(manager, &path, running, confirm_replace, verify)
}

fn configure<T>(
    manager: &impl ServiceManager,
    path: &Path,
    socket_running: bool,
    confirm_replace: impl FnOnce(&str) -> Result<bool>,
    verify: impl FnOnce() -> Result<T>,
) -> Result<Start<T>> {
    if !manager.available() {
        return Ok(Start::Manual);
    }
    let mut state = manager.state()?;
    if socket_running && !state.active {
        return Ok(Start::AlreadyRunning(verify()?));
    }
    let unit = save::Target::open(path, true)?.context("cannot open the user unit directory")?;
    let original = unit.read()?;
    let contents = original.as_ref().map(|snapshot| snapshot.contents.as_str());
    let replace = match contents {
        Some(UNIT_TEXT) => false,
        Some(custom) => {
            let confirmed = confirm_replace(custom)?;
            state = manager.state()?;
            confirmed
        }
        None => true,
    };
    if !unit.is_visible() || !unit.matches(original.as_ref()) {
        bail!("the user unit changed during setup");
    }
    let mut changes = Changes {
        manager,
        unit: &unit,
        original: original.as_ref(),
        installed: None,
        enabled: false,
        started: false,
    };
    let apply = (|| {
        if replace {
            changes.installed = unit.install(contents, UNIT_TEXT)?;
            manager.execute(Action::Reload)?;
        }
        let action = match (state.enabled, state.active) {
            (false, false) => Some(Action::EnableAndStart),
            (false, true) => Some(Action::Enable),
            (true, false) => Some(Action::Start),
            (true, true) => None,
        };
        if let Some(action) = action {
            // A failed or timed-out command may already have enabled or started the unit.
            changes.enabled = !state.enabled;
            changes.started = !state.active;
            manager.execute(action)?;
        }
        verify()
    })();
    match apply {
        Ok(result) => Ok(Start::Managed {
            report: result,
            backup: changes.commit(),
        }),
        Err(error) => match changes.restore() {
            Ok(()) => Err(error),
            Err(rollback) => Err(anyhow!("{error:#}. Service rollback failed: {rollback:#}")),
        },
    }
}

struct Changes<'a, M: ServiceManager> {
    manager: &'a M,
    unit: &'a save::Target<'a>,
    original: Option<&'a save::Snapshot>,
    installed: Option<save::Installed<'a>>,
    enabled: bool,
    started: bool,
}

impl<M: ServiceManager> Changes<'_, M> {
    fn commit(&mut self) -> Option<PathBuf> {
        self.started = false;
        self.enabled = false;
        self.installed.take().and_then(save::Installed::backup_path)
    }

    fn restore(&mut self) -> Result<()> {
        let started = std::mem::take(&mut self.started);
        let enabled = std::mem::take(&mut self.enabled);
        let mut installed = self.installed.take();
        if installed.is_none() && !started && !enabled {
            return Ok(());
        }
        let same_unit = installed.as_ref().map_or_else(
            || self.unit.matches(self.original),
            save::Installed::still_installed,
        );
        if !same_unit || !self.unit.is_visible() {
            if let Some(unit) = &mut installed {
                unit.keep_backup();
            }
            bail!("the installed unit changed during setup");
        }
        let mut failures = Vec::new();
        let mut record = |result: Result<()>| {
            if let Err(error) = result {
                failures.push(format!("{error:#}"));
            }
        };
        if started {
            record(self.manager.execute(Action::Stop));
        }
        if enabled {
            record(self.manager.execute(Action::Disable));
        }
        if let Some(unit) = &mut installed {
            match unit.rollback() {
                Ok(true) => record(self.manager.execute(Action::Reload)),
                Ok(false) => record(Err(anyhow!("the installed unit changed during rollback"))),
                Err(error) => record(Err(error)),
            }
        }
        if !failures.is_empty() {
            bail!("{}", failures.join(". "));
        }
        Ok(())
    }
}

impl<M: ServiceManager> Drop for Changes<'_, M> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// A Type=simple service can report active before the socket has been created.
pub(super) fn await_socket(path: &Path) -> Result<UnixStream> {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
    let watch = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    inotify::add_watch(
        &watch,
        path.parent().context("socket has no parent directory")?,
        WatchFlags::CREATE | WatchFlags::MOVED_TO | WatchFlags::ATTRIB,
    )?;
    let name = path.file_name().context("socket has no name")?;
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let mut buffer = [std::mem::MaybeUninit::uninit(); 4096];
    let mut events = inotify::Reader::new(&watch, &mut buffer);
    let mut result = connect_daemon(path);
    while result.is_err() {
        let wait = deadline.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            break;
        }
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: wait.subsec_nanos().into(),
        };
        if poll(&mut [PollFd::new(&watch, PollFlags::IN)], Some(&timeout))? == 0 {
            break;
        }
        // Drain the batch so the next poll waits for a new event.
        let mut changed = false;
        while Instant::now() < deadline {
            let Ok(event) = events.next() else {
                break;
            };
            changed |= event
                .file_name()
                .is_some_and(|entry| entry.to_bytes() == name.as_encoded_bytes());
        }
        if changed {
            result = connect_daemon(path);
        }
    }
    result.context("the daemon socket did not become available")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::fs;

    #[derive(Default)]
    struct Fake {
        available: bool,
        state: Cell<State>,
        actions: RefCell<Vec<Action>>,
        fail_on_start: bool,
    }

    impl ServiceManager for Fake {
        fn available(&self) -> bool {
            self.available
        }

        fn state(&self) -> Result<State> {
            Ok(self.state.get())
        }

        fn execute(&self, action: Action) -> Result<()> {
            self.actions.borrow_mut().push(action);
            let mut state = self.state.get();
            state.enabled = match action {
                Action::EnableAndStart | Action::Enable => true,
                Action::Disable => false,
                _ => state.enabled,
            };
            state.active = match action {
                Action::EnableAndStart | Action::Start => true,
                Action::Stop => false,
                _ => state.active,
            };
            self.state.set(state);
            if self.fail_on_start && matches!(action, Action::EnableAndStart | Action::Start) {
                bail!("injected timeout after start");
            }
            Ok(())
        }
    }

    #[test]
    fn absent_manager_leaves_daemon_for_manual_start() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("vivarium.toml");
        save::config(&config, None, "").unwrap();
        let fake = Fake::default();
        let path = dir.path().join(UNIT);
        let result = configure::<()>(
            &fake,
            &path,
            false,
            |_| Ok(false),
            || panic!("unexpected probe"),
        )
        .unwrap();
        assert!(matches!(result, Start::Manual));
        assert!(MANUAL.contains("vivarium daemon") && MANUAL.contains("memory.max"));
        assert!(config.is_file());
        assert!(!path.exists());
        assert!(fake.actions.borrow().is_empty());
    }

    #[test]
    fn failure_restores_unit_and_state_including_a_partial_start() {
        for fail_on_start in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(UNIT);
            fs::write(&path, "old unit").unwrap();
            let fake = Fake {
                available: true,
                fail_on_start,
                ..Default::default()
            };
            assert!(configure::<()>(
                &fake,
                &path,
                false,
                |_| Ok(true),
                || bail!("verification failed")
            )
            .is_err());
            assert_eq!(fake.state.get(), State::default());
            assert_eq!(fs::read_to_string(path).unwrap(), "old unit");
            assert_eq!(
                *fake.actions.borrow(),
                [
                    Action::Reload,
                    Action::EnableAndStart,
                    Action::Stop,
                    Action::Disable,
                    Action::Reload
                ]
            );
        }
    }

    #[test]
    fn custom_unit_is_kept_by_default_and_backed_up_on_explicit_replacement() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(UNIT);
        let custom = "[Service]\nExecStart=/custom/vivarium daemon\n";
        fs::write(&path, custom).unwrap();
        let inode = fs::metadata(&path).unwrap().ino();
        let fake = Fake {
            available: true,
            ..Default::default()
        };
        let kept = configure(
            &fake,
            &path,
            false,
            |current| {
                assert_eq!(current, custom);
                Ok(false)
            },
            || Ok(()),
        )
        .unwrap();
        assert!(matches!(kept, Start::Managed { backup: None, .. }));
        assert_eq!(fs::read_to_string(&path).unwrap(), custom);
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(*fake.actions.borrow(), [Action::EnableAndStart]);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        let replaced = configure(
            &fake,
            &path,
            true,
            |current| {
                assert_eq!(current, custom);
                Ok(true)
            },
            || Ok(()),
        )
        .unwrap();
        let Start::Managed {
            backup: Some(backup),
            ..
        } = replaced
        else {
            panic!("expected a backup");
        };
        assert_eq!(fs::read_to_string(&path).unwrap(), UNIT_TEXT);
        assert_eq!(fs::read_to_string(&backup).unwrap(), custom);
        for file in [&path, &backup] {
            assert_eq!(
                fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn rollback_leaves_a_concurrent_unit_replacement_or_edit_alone() {
        for (replace_inode, contents) in [(true, UNIT_TEXT), (false, "concurrent content")] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(UNIT);
            let original = "custom unit";
            fs::write(&path, original).unwrap();
            let fake = Fake {
                available: true,
                ..Default::default()
            };
            let result = configure::<()>(
                &fake,
                &path,
                false,
                |_| Ok(true),
                || {
                    if replace_inode {
                        let replacement = dir.path().join("replacement");
                        fs::write(&replacement, contents)?;
                        fs::rename(replacement, &path)?;
                    } else {
                        fs::write(&path, contents)?;
                    }
                    bail!("verification failed");
                },
            );
            assert!(result
                .err()
                .unwrap()
                .to_string()
                .contains("installed unit changed"));
            assert_eq!(fs::read_to_string(path).unwrap(), contents);
            assert_eq!(
                *fake.actions.borrow(),
                [Action::Reload, Action::EnableAndStart]
            );
            let backup = fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|file| {
                    file.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("vivarium.service.bak-")
                })
                .unwrap();
            assert_eq!(fs::read_to_string(backup).unwrap(), original);
        }
    }

    #[test]
    fn active_daemon_is_never_stopped_and_second_run_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(UNIT);
        let prior = State {
            enabled: false,
            active: true,
        };
        let fake = Fake {
            available: true,
            state: Cell::new(prior),
            ..Default::default()
        };
        assert!(configure::<()>(
            &fake,
            &path,
            true,
            |_| Ok(false),
            || bail!("verification failed")
        )
        .is_err());
        assert_eq!(fake.state.get(), prior);
        assert!(!path.exists());
        assert!(!fake.actions.borrow().contains(&Action::Stop));

        configure(&fake, &path, true, |_| Ok(false), || Ok(())).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), UNIT_TEXT);
        fake.actions.borrow_mut().clear();
        configure(&fake, &path, true, |_| Ok(false), || Ok(())).unwrap();
        assert!(fake.actions.borrow().is_empty());
    }

    #[test]
    fn manual_daemon_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(UNIT);
        let fake = Fake {
            available: true,
            ..Default::default()
        };
        assert!(matches!(
            configure(&fake, &path, true, |_| Ok(false), || Ok(())).unwrap(),
            Start::AlreadyRunning(())
        ));
        assert!(!path.exists());
        assert!(fake.actions.borrow().is_empty());
    }

    #[test]
    fn waits_for_socket_creation_after_non_socket_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vivarium.sock");
        std::thread::scope(|scope| {
            let listener = scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(15));
                fs::write(dir.path().join("other"), "").unwrap();
                std::thread::sleep(Duration::from_millis(15));
                let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
                // Match the production daemon's notification after listen(2).
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
                listener
            });
            assert!(await_socket(&path).is_ok());
            assert!(listener.join().is_ok());
        });
    }
}
