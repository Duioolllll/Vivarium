use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::thread;

use vivarium_core::HostMemory;

use crate::linux::{doctor_report, DoctorProbe, DoctorReport};

pub(super) const TOOLS: [(&str, &str); 4] = [
    ("claude", "Claude Code"),
    ("codex", "Codex"),
    ("gemini", "Gemini CLI"),
    ("opencode", "OpenCode"),
];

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
    let file = Path::new(program);
    let is_executable = |file: &Path| {
        fs::metadata(file)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    };
    if program.as_encoded_bytes().contains(&b'/') {
        return is_executable(file);
    }
    std::env::split_paths(path).any(|dir| is_executable(&dir.join(file)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_executables_from_path_without_running_them() {
        let path = tempfile::tempdir().unwrap();
        let stub = path.path().join("codex");
        fs::write(&stub, "#!/bin/sh\nexit 99\n").unwrap();
        fs::write(path.path().join("claude"), "no executable bit").unwrap();
        fs::create_dir(path.path().join("gemini")).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o700)).unwrap();
        let detected: Vec<_> = TOOLS
            .iter()
            .filter(|(name, _)| executable(OsStr::new(name), path.path().as_os_str()))
            .map(|(name, _)| *name)
            .collect();
        assert_eq!(detected, ["codex"]);
    }
}
