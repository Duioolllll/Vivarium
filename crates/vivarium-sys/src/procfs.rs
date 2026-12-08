//! Linux process identity, process trees and kernel metrics.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;
use vivarium_core::{HostMemory, Metric, PlatformError, Psi, PsiLine, PsiResource};

use crate::{io_error, unavailable};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    pub comm: String,
    pub state: char,
    pub ppid: u32,
    pub pgid: u32,
    pub sid: u32,
    pub start_ticks: u64,
    pub cpu_ticks: Option<u64>,
    pub rss_pages: Option<u64>,
}

impl Process {
    pub fn live(&self) -> bool {
        !matches!(self.state, 'Z' | 'X' | 'x')
    }
}

pub fn parse_stat(line: &str) -> Option<Process> {
    let (pid, rest) = line.split_once(" (")?;
    let (comm, tail) = rest.rsplit_once(") ")?;
    let fields: Vec<_> = tail.split_whitespace().collect();
    let state = *fields.first()?;
    if state.len() != 1 {
        return None;
    }
    Some(Process {
        pid: pid.parse().ok()?,
        comm: comm.into(),
        state: state.chars().next()?,
        ppid: fields.get(1)?.parse().ok()?,
        pgid: fields.get(2)?.parse().ok()?,
        sid: fields.get(3)?.parse().ok()?,
        start_ticks: fields.get(19)?.parse().ok()?,
        cpu_ticks: fields.get(11).and_then(|user| {
            let user: u64 = user.parse().ok()?;
            user.checked_add(fields.get(12)?.parse().ok()?)
        }),
        rss_pages: fields.get(21).and_then(|rss| rss.parse().ok()),
    })
}

pub fn parse_cgroup(text: &str) -> Option<&str> {
    text.lines().find_map(|line| {
        let group = line.strip_prefix("0::")?;
        (group.starts_with('/') && !group.ends_with(" (deleted)")).then_some(group)
    })
}

pub fn parse_meminfo(text: &str) -> Option<HostMemory> {
    let field = |name| {
        let mut fields = text.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key == name).then(|| value.split_whitespace())
        })?;
        let value: u64 = fields.next()?.parse().ok()?;
        (fields.next()? == "kB" && fields.next().is_none()).then_some(())?;
        value.checked_mul(1024)
    };
    Some(HostMemory {
        total: field("MemTotal")?,
        available: field("MemAvailable")?,
        swap_total: field("SwapTotal")?,
        swap_free: field("SwapFree")?,
    })
}

pub fn parse_psi(text: &str) -> Option<Psi> {
    let line = |kind| {
        let fields = text.lines().find_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            (fields.next()? == kind).then_some(fields)
        })?;
        let fields: BTreeMap<_, _> = fields.filter_map(|field| field.split_once('=')).collect();
        let avg = |name| {
            let value: f64 = fields.get(name)?.parse().ok()?;
            (value.is_finite() && value >= 0.0).then_some(value)
        };
        Some(PsiLine {
            avg10: avg("avg10")?,
            avg60: avg("avg60")?,
            avg300: avg("avg300")?,
            total_us: fields.get("total")?.parse().ok()?,
        })
    };
    let full = if text
        .lines()
        .any(|line| line.split_whitespace().next() == Some("full"))
    {
        Some(line("full")?)
    } else {
        None
    };
    Some(Psi {
        some: line("some")?,
        full,
    })
}

pub(crate) fn keyed_u64(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        (fields.next()? == key).then_some(())?;
        fields.next()?.parse().ok()
    })
}

pub fn host_memory() -> Result<HostMemory, PlatformError> {
    let path = Path::new("/proc/meminfo");
    let text = fs::read_to_string(path).map_err(|e| io_error(path, e))?;
    parse_meminfo(&text).ok_or_else(|| unavailable("required fields in /proc/meminfo"))
}

pub fn host_psi(resource: PsiResource) -> Metric<Psi> {
    let path = match resource {
        PsiResource::Memory => "/proc/pressure/memory",
        PsiResource::Cpu => "/proc/pressure/cpu",
        PsiResource::Io => "/proc/pressure/io",
    };
    metric(
        fs::read_to_string(path)
            .ok()
            .and_then(|text| parse_psi(&text))
            .filter(|psi| resource == PsiResource::Cpu || psi.full.is_some()),
    )
}

pub(crate) fn metric<T>(value: Option<T>) -> Metric<T> {
    value.map_or(Metric::Unavailable, Metric::Value)
}

#[derive(Debug, Clone)]
pub struct Evidence {
    pub process: Process,
    pub cgroup: Option<String>,
}

pub fn process(pid: u32) -> Result<Option<Process>, PlatformError> {
    let path = Path::new("/proc").join(pid.to_string()).join("stat");
    let Some(bytes) = read_process(&path)? else {
        return Ok(None);
    };
    let process = parse_stat(&String::from_utf8_lossy(&bytes)).filter(|p| p.pid == pid);
    process.map(Some).ok_or_else(|| unavailable(path.display()))
}

pub fn evidence(pid: u32) -> Result<Option<Evidence>, PlatformError> {
    let Some(first) = process(pid)? else {
        return Ok(None);
    };
    let path = Path::new("/proc").join(pid.to_string()).join("cgroup");
    let Some(bytes) = read_process(&path)? else {
        return Ok(None);
    };
    let cgroup = parse_cgroup(&String::from_utf8_lossy(&bytes)).map(str::to_owned);
    let current = process(pid)?.filter(|p| first.start_ticks == p.start_ticks && p.live());
    Ok(current.map(|process| Evidence { process, cgroup }))
}

pub(crate) fn read_process(path: &Path) -> Result<Option<Vec<u8>>, PlatformError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => {
            Ok(None)
        }
        Err(e) => Err(io_error(path, e)),
    }
}

pub(crate) fn pids() -> Result<Vec<u32>, PlatformError> {
    let path = Path::new("/proc");
    fs::read_dir(path)
        .map_err(|e| io_error(path, e))?
        .map(|entry| {
            let entry = entry.map_err(|e| io_error(path, e))?;
            Ok(entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok()))
        })
        .filter_map(Result::transpose)
        .collect()
}

pub fn processes() -> Result<BTreeMap<u32, Process>, PlatformError> {
    let mut processes = BTreeMap::new();
    for pid in pids()? {
        match process(pid) {
            Ok(Some(process)) => {
                processes.insert(pid, process);
            }
            Ok(None) => {}
            Err(PlatformError::Io { source, .. })
                if source.kind() == io::ErrorKind::PermissionDenied => {}
            Err(err) => return Err(err),
        }
    }
    Ok(processes)
}

pub fn descendant(pid: u32, root: u32, processes: &BTreeMap<u32, Process>) -> bool {
    let mut current = pid;
    let mut visited = BTreeSet::new();
    while let Some(process) = processes.get(&current) {
        if current == root {
            return true;
        }
        if !visited.insert(current) {
            return false;
        }
        let Some(parent) = processes.get(&process.ppid) else {
            return false;
        };
        if parent.start_ticks > process.start_ticks {
            return false;
        }
        current = parent.pid;
    }
    false
}

pub fn tree(root: u32) -> Result<Vec<Process>, PlatformError> {
    let table = processes()?;
    Ok(table
        .values()
        .filter(|p| descendant(p.pid, root, &table))
        .cloned()
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(pid: u32, ppid: u32, ticks: u64) -> Process {
        parse_stat(&format!(
            "{pid} (name ) with ( spaces\nand parens)) S {ppid} 3 4 0 -1 0 0 0 0 0 11 12 0 0 20 0 1 0 {ticks} 1024 17"
        )).unwrap()
    }

    #[test]
    fn parses_stat_from_the_last_closing_paren() {
        let p = stat(8, 2, 98765);
        assert_eq!(p.comm, "name ) with ( spaces\nand parens)");
        assert_eq!(
            (p.pid, p.ppid, p.pgid, p.sid, p.start_ticks),
            (8, 2, 3, 4, 98765)
        );
        assert_eq!((p.cpu_ticks, p.rss_pages), (Some(23), Some(17)));
        assert!(parse_stat("8 (incomplete) S 2 3 4").is_none());
    }

    #[test]
    fn requires_consistent_ancestry() {
        let table = [stat(20, 1, 40), stat(21, 20, 40), stat(22, 21, 39)]
            .into_iter()
            .map(|p| (p.pid, p))
            .collect();
        assert!(descendant(21, 20, &table));
        assert!(!descendant(22, 20, &table));
        assert!(!descendant(99, 20, &table));
    }

    #[test]
    fn distinguishes_missing_and_zero_metrics() {
        let text = "MemTotal: 5000 kB\nMemAvailable:   3000 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB";
        assert_eq!(parse_meminfo(text).unwrap().available, 3000 * 1024);
        assert_eq!(parse_meminfo(text).unwrap().swap_free, 0);
        assert!(parse_meminfo(&text.replace("MemAvailable", "MemFree")).is_none());
        assert_eq!(keyed_u64("oom 4\noom_kill 0\n", "oom_kill"), Some(0));
        assert_eq!(keyed_u64("oom 4", "oom_kill"), None);
    }

    #[test]
    fn parses_optional_cpu_full_and_rejects_incomplete_line() {
        let some = "some avg10=0.10 avg60=0.25 avg300=1.5 total=23457";
        assert_eq!(parse_psi(some).unwrap().some.total_us, 23457);
        assert!(parse_psi(some).unwrap().full.is_none());
        assert!(parse_psi(&format!("{some}\nfull avg10=0")).is_none());
        let both = format!("{some}\nfull total=10 avg10=0 avg60=0 avg300=0");
        assert_eq!(parse_psi(&both).unwrap().full.unwrap().avg10, 0.0);
        assert_eq!(
            parse_cgroup("7:cpu:/v1\n0::/user.slice/unit\n"),
            Some("/user.slice/unit")
        );
        assert_eq!(parse_cgroup("7:cpu:/v1\n"), None);
    }
}
