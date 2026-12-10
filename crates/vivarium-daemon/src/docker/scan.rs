//! One-shot container observation (docker inspect -> Container).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use vivarium_sys::procfs;

use super::cgroup::{container_id, ContainerCgroup};
use super::discovery::{Endpoint, Selector};
use super::{output, DOCKER};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProcessIdentity {
    pub(super) pid: u32,
    pub(super) ticks: u64,
    pub(super) boot_id: String,
}

impl ProcessIdentity {
    pub fn read(pid: u32) -> Option<Self> {
        let process = procfs::process(pid).ok()??;
        Some(Self {
            pid,
            ticks: process.start_ticks,
            boot_id: std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?,
        })
    }

    pub fn live(&self) -> bool {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .as_ref()
            == Some(&self.boot_id)
            && procfs::process(self.pid)
                .ok()
                .flatten()
                .is_some_and(|process| process.start_ticks == self.ticks && process.live())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Reservation {
    pub(super) endpoint: Endpoint,
    pub(super) bytes: u64,
    pub(super) kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Kind {
    Pending {
        selector: Selector,
        launcher: Option<ProcessIdentity>,
        held: bool,
    },
    Container {
        running: bool,
        usage: Option<u64>,
        // Older SQLite records have neither field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cgroup: Option<ContainerCgroup>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        released_at: Option<i64>,
    },
}

impl Reservation {
    pub(super) fn remaining(&self) -> Option<u64> {
        match self.kind {
            Kind::Pending { held: true, .. } => Some(self.bytes),
            Kind::Container {
                running: true,
                usage,
                released_at: None,
                ..
            } => Some(self.bytes.saturating_sub(usage.unwrap_or(0))),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(super) struct Container {
    pub(super) id: String,
    pub(super) reservation: String,
    pub(super) project: String,
    pub(super) names: String,
    pub(super) running: bool,
    pub(super) started: bool,
    pub(super) usage: Option<u64>,
}

impl Container {
    pub(super) fn matches(&self, key: &str, selector: &Selector) -> bool {
        match selector {
            Selector::Run => self.reservation == key,
            Selector::Project {
                name,
                previously_running,
            } => {
                self.reservation == key
                    || (&self.project == name
                        && !previously_running.contains(&self.id)
                        && (self.running || self.started))
            }
            Selector::Start(targets) => targets.iter().any(|target| {
                self.id.starts_with(target)
                    || self
                        .names
                        .split(',')
                        .any(|name| name == target.trim_start_matches('/'))
            }),
        }
    }
}

pub(super) fn scan(mut command: Command) -> Result<Vec<Container>> {
    command.args([
        "ps",
        "--all",
        "--no-trunc",
        "--format",
        r#"[{{json .ID}},{{json (.Label "vivarium.gate")}},{{json (.Label "com.docker.compose.project")}},{{json .Names}},{{json .State}}]"#,
    ]);
    let bytes = output(command)?;
    std::str::from_utf8(&bytes)?
        .lines()
        .map(|line| {
            let [id, reservation, project, names, state]: [String; 5] = serde_json::from_str(line)?;
            if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                bail!("invalid Docker container ID");
            }
            Ok(Container {
                id,
                reservation,
                project,
                names,
                running: matches!(state.as_str(), "running" | "paused" | "restarting"),
                started: false,
                usage: None,
            })
        })
        .collect()
}

pub(super) fn docker_memory(text: &str) -> Option<u64> {
    let (used, _) = text.split_once('/')?;
    let used = used.trim();
    let index = used.find(|character: char| !character.is_ascii_digit() && character != '.')?;
    let (value, unit) = used.split_at(index);
    let multiplier: u64 = match unit {
        "B" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        "TiB" => 1 << 40,
        "PiB" => 1 << 50,
        _ => return None,
    };
    let bytes = value.parse::<f64>().ok()? * multiplier as f64;
    (bytes.is_finite() && bytes <= u64::MAX as f64).then_some(bytes as u64)
}

pub(super) fn observe(
    endpoint: &Endpoint,
    tracked: &[(String, Reservation)],
) -> Result<Vec<Container>> {
    let docker = Path::new(DOCKER);
    let mut events = endpoint.probe(docker);
    let now = chrono::Utc::now();
    let until = (now + chrono::Duration::milliseconds(200)).to_rfc3339();
    events.args([
        "events",
        "--since",
        "5s",
        "--until",
        &until,
        "--filter",
        "type=container",
        "--filter",
        "event=start",
        "--format",
        "{{.Actor.ID}}",
    ]);
    // A bounded event subscription augments the startup and periodic
    // inventory. Inventory is authoritative for the current state even when
    // events are unavailable or the server's bounded event buffer wraps.
    let starts = output(events)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default();
    let started: BTreeSet<_> = starts.lines().collect();
    let mut containers = scan(endpoint.probe(docker))?;
    for container in &mut containers {
        container.started = started.contains(container.id.as_str());
    }
    let ids: Vec<_> = containers
        .iter()
        .filter(|container| {
            container.running
                && tracked.iter().any(|(key, record)| match &record.kind {
                    Kind::Pending { selector, .. } => container.matches(key, selector),
                    Kind::Container { .. } => container_id(key) == container.id,
                })
        })
        .map(|container| &container.id)
        .collect();
    if ids.is_empty() {
        return Ok(containers);
    }
    let mut stats = endpoint.probe(docker);
    stats
        .args([
            "stats",
            "--no-stream",
            "--no-trunc",
            "--format",
            r#"[{{json .ID}},{{json .MemUsage}}]"#,
        ])
        .args(ids);
    let stats = output(stats)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default();
    let usage: BTreeMap<_, _> = stats
        .lines()
        .filter_map(|line| {
            let [id, memory]: [String; 2] = serde_json::from_str(line).ok()?;
            Some((id, docker_memory(&memory)?))
        })
        .collect();
    for container in &mut containers {
        container.usage = usage.get(&container.id).copied();
    }
    Ok(containers)
}
