use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

use vivarium_core::HostMemory;

use crate::linux::{doctor_report, DoctorProbe, DoctorReport};

/// CLI labels for the provider registry ids (presentation only; the id
/// set itself comes from `vivarium_providers::registry::IDS`).
const LABELS: [(&str, &str); 9] = [
    ("generic", "Generic"),
    ("codex", "Codex"),
    ("opencode", "OpenCode"),
    ("claude", "Claude Code"),
    ("gemini", "Gemini CLI"),
    ("copilot", "GitHub Copilot"),
    ("qwen", "Qwen Code"),
    ("cursor", "Cursor"),
    ("aider", "Aider"),
];

fn label_for(id: &'static str) -> &'static str {
    LABELS
        .iter()
        .find(|(name, _)| *name == id)
        .map_or(id, |(_, label)| *label)
}

/// Every registry provider id with its CLI label, in registry order.
pub(super) fn tools() -> Vec<(&'static str, &'static str)> {
    vivarium_providers::registry::IDS
        .iter()
        .map(|id| (*id, label_for(id)))
        .collect()
}

pub(super) struct System {
    pub os: String,
    pub wsl: Option<String>,
    pub memory: Option<HostMemory>,
    pub cores: usize,
    pub doctor: DoctorReport,
}

impl System {
    pub fn probe() -> Self {
        let os = fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|text| {
                text.lines()
                    .find_map(|line| line.strip_prefix("PRETTY_NAME="))
                    .map(|name| name.trim_matches('"').to_owned())
            })
            .unwrap_or_else(|| std::env::consts::OS.to_owned());
        let wsl = std::env::var("WSL_DISTRO_NAME")
            .ok()
            .filter(|name| !name.is_empty())
            .or_else(|| {
                fs::read_to_string("/proc/version")
                    .is_ok_and(|version| version.to_ascii_lowercase().contains("microsoft"))
                    .then(|| "detected".to_owned())
            });
        Self {
            os,
            wsl,
            memory: vivarium_sys::procfs::host_memory().ok(),
            cores: thread::available_parallelism().map_or(1, usize::from),
            doctor: doctor_report(DoctorProbe::SocketOnly),
        }
    }
}

pub(super) fn executable(program: &OsStr, path: &OsStr) -> bool {
    let dirs: Vec<PathBuf> = std::env::split_paths(path).collect();
    vivarium_providers::locate_executable(Path::new(program), &dirs).is_some()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn detects_executables_from_path_without_running_them() {
        let path = tempfile::tempdir().unwrap();
        let stub = path.path().join("codex");
        fs::write(&stub, "#!/bin/sh\nexit 99\n").unwrap();
        fs::write(path.path().join("claude"), "no executable bit").unwrap();
        fs::create_dir(path.path().join("gemini")).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o700)).unwrap();
        let detected: Vec<_> = tools()
            .iter()
            .filter(|(name, _)| executable(OsStr::new(name), path.path().as_os_str()))
            .map(|(name, _)| *name)
            .collect();
        assert_eq!(detected, ["codex"]);
    }

    #[test]
    fn tools_cover_every_registry_id_with_a_label() {
        use std::collections::BTreeSet;
        let ids: BTreeSet<&str> =
            vivarium_providers::registry::IDS.iter().copied().collect();
        for id in &ids {
            assert!(
                LABELS.iter().any(|(name, _)| name == id),
                "no CLI label for provider {id}"
            );
        }
        let tool_ids: BTreeSet<&str> = tools().iter().map(|(name, _)| *name).collect();
        assert_eq!(tool_ids, ids);
    }
}
