use std::fs::File;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use vivarium_sys::run_bounded;

use super::save;
use crate::linux::{connect_daemon, PROBE_TIMEOUT};

const UNIT: &str = "vivarium.service";
const UNIT_TEXT: &str = include_str!("../../systemd/vivarium.service");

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
    Managed(T),
}

pub(super) fn start<T>(manager: &Systemd, verify: impl FnOnce() -> Result<T>) -> Result<Start<T>> {
    let dir = save::config_dir()?;
    let socket = manager
        .runtime
        .as_ref()
        .map(|runtime| runtime.join("vivarium.sock"));
    let lock = File::open(&dir).context("cannot open the config directory")?;
    save::lock(&lock)?;
    let running = socket
        .as_deref()
        .is_some_and(|path| connect_daemon(path).is_ok());
    let path = dir.join("systemd/user").join(UNIT);
    configure(manager, &path, running, verify)
}

fn configure<T>(
    manager: &impl ServiceManager,
    path: &Path,
    socket_running: bool,
    verify: impl FnOnce() -> Result<T>,
) -> Result<Start<T>> {
    if !manager.available() {
        return Ok(Start::Manual);
    }
    let state = manager.state()?;
    if socket_running && !state.active {
        return Ok(Start::AlreadyRunning(verify()?));
    }
    let original = save::read_optional(path)?;
    let mut changes = Changes {
        manager,
        path,
        original,
        installed: false,
        enabled: false,
        started: false,
    };
    let apply = (|| {
        if changes.original.as_deref() != Some(UNIT_TEXT) {
            save::unit(path, changes.original.as_deref(), UNIT_TEXT)
                .context("cannot install the user unit")?;
            changes.installed = true;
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
        Ok(result) => {
            changes.commit();
            Ok(Start::Managed(result))
        }
        Err(error) => match changes.restore() {
            Ok(()) => Err(error),
            Err(rollback) => Err(anyhow!("{error:#}. Service rollback failed: {rollback:#}")),
        },
    }
}

struct Changes<'a, M: ServiceManager> {
    manager: &'a M,
    path: &'a Path,
    original: Option<String>,
    installed: bool,
    enabled: bool,
    started: bool,
}

impl<M: ServiceManager> Changes<'_, M> {
    fn commit(&mut self) {
        self.started = false;
        self.enabled = false;
        self.installed = false;
    }

    fn restore(&mut self) -> Result<()> {
        let mut failures = Vec::new();
        let mut record = |result: Result<()>| {
            if let Err(error) = result {
                failures.push(format!("{error:#}"));
            }
        };
        if std::mem::take(&mut self.started) {
            record(self.manager.execute(Action::Stop));
        }
        if std::mem::take(&mut self.enabled) {
            record(self.manager.execute(Action::Disable));
        }
        if std::mem::take(&mut self.installed) {
            record(match &self.original {
                Some(original) => save::unit(self.path, Some(UNIT_TEXT), original),
                None => save::sync_remove(self.path),
            });
            record(self.manager.execute(Action::Reload));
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
        let result = configure::<()>(&fake, &path, false, || panic!("unexpected probe")).unwrap();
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
            assert!(configure::<()>(&fake, &path, false, || bail!("verification failed")).is_err());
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
        assert!(configure::<()>(&fake, &path, true, || bail!("verification failed")).is_err());
        assert_eq!(fake.state.get(), prior);
        assert!(!path.exists());
        assert!(!fake.actions.borrow().contains(&Action::Stop));

        configure(&fake, &path, true, || Ok(())).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), UNIT_TEXT);
        fake.actions.borrow_mut().clear();
        configure(&fake, &path, true, || Ok(())).unwrap();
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
            configure(&fake, &path, true, || Ok(())).unwrap(),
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
