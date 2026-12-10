//! Parse configuration text supplied by the daemon from the global and repo paths.

use crate::{Priority, MIB};
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path},
};
use toml::Value;

pub const GLOBAL_PATH: &str = ".config/vivarium/vivarium.toml";
pub const REPO_PATH: &str = ".vivarium/vivarium.toml";
pub const MB: u64 = 1_000_000;
pub const MIN_MEMORY_MAX_MB: u64 = 64;
pub const MIN_CPU_MAX_CORES: f64 = 0.05;
/// Default Vivarium slice unit name (D93). The trusted global config may
/// replace it (`slice = "vvtest-x.slice"`); a repository config may not.
pub const DEFAULT_SLICE_NAME: &str = "vivarium.slice";

/// A slice setting is exactly one systemd slice unit name: a non-empty
/// stem of `[A-Za-z0-9_.:-]` not starting with `.`/`-`, ending in
/// `.slice`. Paths, `..` and empty stems are refused so the value can
/// never escape the user manager's slice hierarchy. Following
/// systemd's `slice_name_is_valid`, `-` separates nested slice
/// components and every component must be non-empty (so `--` and a
/// trailing `-` before `.slice` are refused). Checked against
/// systemd 259 transient-slice acceptance: `--` and trailing `-`
/// are rejected by systemd; dot-leading components are accepted
/// there and here (the pre-existing `..` refusal above is kept).
pub fn valid_slice_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".slice") else {
        return false;
    };
    if stem.is_empty()
        || stem.starts_with(['.', '-'])
        || stem.contains("..")
        || !stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        return false;
    }
    stem.split('-').all(|part| !part.is_empty())
}

/// Maximum number of `placement.delegated_roots` entries (D63).
pub const MAX_DELEGATED_ROOTS: usize = 32;

/// A delegated root is one absolute cgroup path strictly under `/`
/// (D63): normalized, with no empty, `.` or `..` components. The
/// cgroup root itself (`/`) is refused, as are duplicates and lists
/// longer than [`MAX_DELEGATED_ROOTS`]; see `PlacementConfig`
/// validation in `Config::validate`.
pub fn valid_delegated_root(path: &str) -> bool {
    if !path.starts_with('/') || path == "/" {
        return false;
    }
    // The leading `/` makes the first split segment empty; every
    // later segment must be a plain component (this rejects `//`,
    // a trailing slash, `.` and `..`, i.e. non-normalized forms).
    path.split('/')
        .skip(1)
        .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn valid_delegated_roots(roots: &[String]) -> bool {
    roots.len() <= MAX_DELEGATED_ROOTS && roots.iter().all(|root| valid_delegated_root(root)) && {
        let mut seen = BTreeSet::new();
        roots.iter().all(|root| seen.insert(root.as_str()))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid vivarium config")]
    Parse {
        layer: &'static str,
        #[source]
        source: toml::de::Error,
    },
    #[error("invalid {0}")]
    Invalid(&'static str),
    #[error("gate.build.fail_open must be false")]
    FailOpen,
    #[error("{0} can only be set in the global config")]
    GlobalOnly(String),
    #[error("unknown repo config key {0}")]
    UnknownRepoKey(String),
    #[error("invalid repo config {0}")]
    InvalidRepo(String),
    #[error("{key} must be at least {minimum}")]
    BelowMinimum { key: String, minimum: String },
    #[error("{reserve} ({reserve_source}) exceeds {max} ({max_source})")]
    ReserveExceedsMax {
        reserve: String,
        reserve_source: &'static str,
        max: String,
        max_source: &'static str,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub admission: AdmissionConfig,
    pub scheduler: SchedulerConfig,
    pub pressure: PressureConfig,
    pub gate: GateConfig,
    pub external: ExternalConfig,
    pub agents: BTreeMap<String, AgentConfig>,
    pub history: HistoryConfig,
    #[serde(skip)]
    agent_sources: BTreeMap<String, ResourceSources>,
    #[serde(skip)]
    repo_reserves_without_global: BTreeSet<String>,
    pub worktree: WorktreeConfig,
    /// Let the daemon stop a workload without a checkpoint under critical memory pressure.
    pub allow_eviction_without_checkpoint: bool,
    /// Vivarium slice unit name (D93), trusted-global-config only.
    pub slice: String,
    /// Placement policy (D61/D63), trusted-global-config only.
    pub placement: PlacementConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            admission: AdmissionConfig::default(),
            scheduler: SchedulerConfig::default(),
            pressure: PressureConfig::default(),
            gate: GateConfig::default(),
            external: ExternalConfig::default(),
            history: HistoryConfig::default(),
            agent_sources: BTreeMap::new(),
            repo_reserves_without_global: BTreeSet::new(),
            agents: BTreeMap::from([(
                "codex".into(),
                AgentConfig {
                    cmd: "codex".into(),
                    hooks: Some("codex-notify".into()),
                    memory_reserve_mb: None,
                    memory_max_mb: None,
                    cpu_weight: None,
                    cpu_max: None,
                    priority: None,
                },
            )]),
            worktree: WorktreeConfig::default(),
            allow_eviction_without_checkpoint: false,
            slice: DEFAULT_SLICE_NAME.to_owned(),
            placement: PlacementConfig::default(),
        }
    }
}

/// Placement policy keys (ARCHITECTURE §2.1 step 4 / §2.6, D61/D63).
/// Both keys are trusted-global-config only: a repository config
/// setting either is refused with `ConfigError::GlobalOnly`, and
/// `Config::apply_repo` never copies them from the repo overlay.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlacementConfig {
    /// Permit Standalone placement under a finite ancestor limit
    /// (D61). Default `false` refuses with `parent_limit_escape`.
    pub allow_parent_limit_escape: bool,
    /// Absolute cgroup paths (strictly under `/`, normalized,
    /// deduplicated, at most [`MAX_DELEGATED_ROOTS`] entries)
    /// recognized as delegated outside systemd (D63). Default empty.
    pub delegated_roots: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AdmissionConfig {
    pub headroom: f64,
    pub dynamic_headroom: bool,
    pub headroom_min_mb: u64,
    pub pressure_beta: f64,
    pub default_estimate_mb: u64,
    pub estimate_quantile: f64,
    pub estimate_gamma: f64,
    pub estimate_min_mb: u64,
    pub max_agents: usize,
    /// Maximum jobs that can bypass a head blocked by memory. Zero disables backfill.
    pub backfill_limit: usize,
    pub hard_limit_factor: f64,
    /// A-10: what happens to a queued reservation that can no longer fit
    /// even with nothing else running. Default `wait` keeps v0.1 behavior.
    pub on_capacity_lost: CapacityLostPolicy,
}

/// A-10 policy for a waiting reservation whose capacity is permanently gone
/// (`R_new > T_eff - H` of its tightest domain).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityLostPolicy {
    /// Keep waiting (marked `capacity_lost`); returns to `queued` when
    /// capacity comes back. This is the v0.1 behavior.
    #[default]
    Wait,
    /// End the reservation (`rejected`) instead of waiting.
    Reject,
}

impl CapacityLostPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wait => "wait",
            Self::Reject => "reject",
        }
    }
}

impl Default for AdmissionConfig {
    fn default() -> Self {
        Self {
            headroom: 0.15,
            dynamic_headroom: false,
            headroom_min_mb: 0,
            pressure_beta: 0.0,
            default_estimate_mb: 1500,
            estimate_quantile: 0.90,
            estimate_gamma: 1.0,
            estimate_min_mb: 0,
            max_agents: 8,
            backfill_limit: 3,
            hard_limit_factor: 2.0,
            on_capacity_lost: CapacityLostPolicy::Wait,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SchedulerConfig {
    /// Maximum concurrent lifecycle jobs (launch, stop, and checkpoints).
    pub workers: usize,
    /// A-8 aging, in seconds: a background job waiting longer than this
    /// ranks with interactive work. Zero (the default) disables aging and
    /// keeps the v0.1 order unchanged.
    pub aging_s: u64,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            workers: 4,
            aging_s: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PressureConfig {
    pub memory: MemoryPressureConfig,
    pub cpu: CpuPressureConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemoryPressureConfig {
    pub psi_some_avg10: f64,
    pub psi_full_avg10: f64,
    /// Wait at most five seconds by default for memory.high to relieve pressure.
    /// S3 observed continued allocations and swap growth within this interval.
    pub throttle_max_s: u64,
}

impl Default for MemoryPressureConfig {
    fn default() -> Self {
        Self {
            psi_some_avg10: 10.0,
            psi_full_avg10: 5.0,
            throttle_max_s: 5,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CpuPressureConfig {
    pub psi_some_avg10: f64,
    pub thaw_after_s: u64,
}

impl Default for CpuPressureConfig {
    fn default() -> Self {
        Self {
            psi_some_avg10: 40.0,
            thaw_after_s: 30,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GateConfig {
    pub build: BuildGateConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BuildGateConfig {
    pub tokens: Tokens,
    pub max_wait_s: u64,
    pub timeout_policy: TimeoutPolicy,
    #[serde(deserialize_with = "deny_fail_open")]
    pub fail_open: bool,
    #[serde(rename = "match")]
    pub patterns: Vec<String>,
}

impl BuildGateConfig {
    pub fn matches(&self, argv: &[String]) -> bool {
        matches_command(&self.patterns, argv)
    }
}

impl Default for BuildGateConfig {
    fn default() -> Self {
        Self {
            tokens: Tokens::AUTO,
            max_wait_s: 90,
            timeout_policy: TimeoutPolicy::Retryable,
            fail_open: false,
            patterns: strings(&[
                "npm install",
                "pnpm install",
                "* build",
                "* test",
                "cargo *",
            ]),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Tokens {
    Automatic(Auto),
    Fixed(usize),
}

impl Tokens {
    pub const AUTO: Self = Self::Automatic(Auto::Auto);

    pub fn resolve(self, cores: usize) -> usize {
        match self {
            Self::Automatic(_) => (cores / 4).max(1),
            Self::Fixed(tokens) => tokens,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Auto {
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimeoutPolicy {
    Retryable,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExternalConfig {
    pub docker: DockerConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DockerConfig {
    #[serde(rename = "match")]
    pub patterns: Vec<String>,
    pub reserve_mb: u64,
}

impl DockerConfig {
    pub fn reservation_bytes(&self, argv: &[String]) -> Option<u64> {
        matches_command(&self.patterns, argv).then(|| self.reserve_mb.saturating_mul(MB))
    }
}

impl Default for DockerConfig {
    fn default() -> Self {
        Self {
            patterns: strings(&["docker build *", "docker run *", "docker compose *"]),
            reserve_mb: 2048,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub cmd: String,
    pub hooks: Option<String>,
    /// Agent memory overrides are measured in MiB, like bare CLI sizes.
    pub memory_reserve_mb: Option<u64>,
    pub memory_max_mb: Option<u64>,
    pub cpu_weight: Option<u32>,
    pub cpu_max: Option<CpuMax>,
    pub priority: Option<Priority>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CpuMax {
    Percent(String),
    Cores(f64),
}

impl CpuMax {
    pub fn cores(&self) -> Result<f64, &'static str> {
        validate_cpu_cores(self.parsed_cores()?)
    }

    fn parsed_cores(&self) -> Result<f64, &'static str> {
        match self {
            Self::Cores(cores) => Ok(*cores),
            Self::Percent(value) if value.ends_with('%') => parse_cpu_number(value),
            Self::Percent(_) => Err("a CPU max string must be a percentage"),
        }
    }
}

pub fn parse_cpu_cores(value: &str) -> Result<f64, &'static str> {
    validate_cpu_cores(parse_cpu_number(value)?)
}

fn parse_cpu_number(value: &str) -> Result<f64, &'static str> {
    let (number, divisor) = value
        .strip_suffix('%')
        .map_or((value, 1.0), |number| (number, 100.0));
    let number = number
        .parse::<f64>()
        .map_err(|_| "CPU max must be a number of cores or a percentage")?;
    Ok(number / divisor)
}

fn validate_cpu_cores(cores: f64) -> Result<f64, &'static str> {
    if !cores.is_finite() || cores <= 0.0 {
        return Err("CPU max must be greater than zero");
    }
    Ok(cores)
}

pub fn parse_memory_size(value: &str) -> Result<u64, &'static str> {
    const INVALID_SIZE: &str = "memory size must be a positive number with K, M, G, KiB, MiB or GiB units (bare numbers are MiB)";
    let suffix = value.trim_start_matches(|ch: char| ch.is_ascii_digit() || ch == '.');
    let number = &value[..value.len() - suffix.len()];
    let unit = match suffix.to_ascii_lowercase().as_str() {
        "k" | "kib" => 1024,
        "" | "m" | "mib" => MIB,
        "g" | "gib" => 1024 * MIB,
        _ => return Err(INVALID_SIZE),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    let whole: u64 = whole.parse().map_err(|_| INVALID_SIZE)?;
    let fractional = if fraction.is_empty() {
        0
    } else {
        let digits: u64 = fraction.parse().map_err(|_| INVALID_SIZE)?;
        let divisor = 10u128
            .checked_pow(fraction.len() as u32)
            .ok_or(INVALID_SIZE)?;
        (u128::from(digits) * u128::from(unit) / divisor) as u64
    };
    whole
        .checked_mul(unit)
        .and_then(|bytes| bytes.checked_add(fractional))
        .filter(|&bytes| bytes > 0)
        .ok_or(INVALID_SIZE)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceSource {
    #[default]
    Auto,
    Cli,
    Repo,
    Global,
    History,
    Default,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResourceSources {
    pub memory_reserve: ResourceSource,
    pub memory_max: ResourceSource,
    pub cpu_weight: ResourceSource,
    pub cpu_max: ResourceSource,
    pub priority: ResourceSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryConfig {
    pub limited_ttl_days: u64,
    pub limited_ttl_runs: u64,
    pub limited_growth: f64,
    pub bound_cap_fraction: f64,
    pub relax_factor: f64,
    pub relax_clean_runs: u64,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            limited_ttl_days: 7,
            limited_ttl_runs: 5,
            limited_growth: 1.25,
            bound_cap_fraction: 0.5,
            relax_factor: 0.8,
            relax_clean_runs: 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorktreeConfig {
    pub copy_untracked: Vec<String>,
}

impl Default for WorktreeConfig {
    fn default() -> Self {
        Self {
            copy_untracked: strings(&[".env", ".env.local"]),
        }
    }
}

impl Config {
    /// Apply the trusted global config, then validate and constrain the repo layer.
    pub fn from_toml(global: Option<&str>, repo: Option<&str>) -> Result<Self, ConfigError> {
        let default = Self::default();
        let agents = Value::try_from(&default.agents).expect("default agents are TOML-compatible");
        let mut merged = Value::Table(toml::Table::from_iter([("agents".into(), agents)]));
        let mut agent_sources = BTreeMap::<String, ResourceSources>::new();
        if let Some(global) = global {
            let table: Value = parse_layer(global, "global")?;
            if table
                .get("gate")
                .and_then(|gate| gate.get("build"))
                .and_then(|build| build.get("fail_open"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                return Err(ConfigError::FailOpen);
            }
            if let Some(agents) = table.get("agents").and_then(Value::as_table) {
                for (name, agent) in agents {
                    let mut sources = ResourceSources::default();
                    for (field, slot) in [
                        ("memory_reserve_mb", &mut sources.memory_reserve),
                        ("memory_max_mb", &mut sources.memory_max),
                        ("cpu_weight", &mut sources.cpu_weight),
                        ("cpu_max", &mut sources.cpu_max),
                        ("priority", &mut sources.priority),
                    ] {
                        if agent.get(field).is_some() {
                            *slot = ResourceSource::Global;
                        }
                    }
                    if sources != ResourceSources::default() {
                        agent_sources.insert(name.clone(), sources);
                    }
                }
            }
            merge(&mut merged, table);
        }
        let mut config = Self::decode(merged.clone())?;
        config.agent_sources = agent_sources;
        if let Some(repo) = repo {
            let repo: Value = parse_layer(repo, "repo")?;
            let table = repo.as_table().expect("a TOML document is a table");
            validate_repo_keys(table, &config.agents, &mut Vec::new())?;
            merge(&mut merged, repo.clone());
            let overlay = Self::decode(merged)?;
            config.apply_repo(&repo, overlay)?;
        }
        config.validate_reserves()?;
        Ok(config)
    }

    fn decode(value: Value) -> Result<Self, ConfigError> {
        if let Some(agents) = value.get("agents").and_then(Value::as_table) {
            for (name, agent) in agents {
                if agent
                    .get("memory_max_mb")
                    .and_then(Value::as_integer)
                    .is_some_and(|mb| mb < MIN_MEMORY_MAX_MB as i64)
                {
                    return Err(ConfigError::BelowMinimum {
                        key: config_key(&["agents", name, "memory_max_mb"]),
                        minimum: format!("{MIN_MEMORY_MAX_MB} MiB"),
                    });
                }
            }
        }
        let config: Self = value.try_into().map_err(|source| ConfigError::Parse {
            layer: "merged",
            source,
        })?;
        config.validate()?;
        Ok(config)
    }

    fn apply_repo(&mut self, repo: &Value, overlay: Self) -> Result<(), ConfigError> {
        let build = &mut self.gate.build;
        if let Some(repo) = repo.get("gate").and_then(|gate| gate.get("build")) {
            if repo.get("match").is_some() {
                union_patterns(&mut build.patterns, overlay.gate.build.patterns);
            }
            if repo.get("max_wait_s").is_some() && overlay.gate.build.max_wait_s == 0 {
                return Err(ConfigError::InvalidRepo(
                    "gate.build.max_wait_s (must be at least 1 second)".into(),
                ));
            }
        }
        build.max_wait_s = build.max_wait_s.min(overlay.gate.build.max_wait_s);
        let docker = &mut self.external.docker;
        if repo
            .get("external")
            .and_then(|external| external.get("docker"))
            .and_then(|docker| docker.get("match"))
            .is_some()
        {
            union_patterns(&mut docker.patterns, overlay.external.docker.patterns);
        }
        docker.reserve_mb = docker.reserve_mb.max(overlay.external.docker.reserve_mb);
        if repo
            .get("worktree")
            .and_then(|worktree| worktree.get("copy_untracked"))
            .is_some()
        {
            for entry in &overlay.worktree.copy_untracked {
                let path = Path::new(entry);
                if path.is_absolute() || path.components().any(|part| part == Component::ParentDir)
                {
                    return Err(ConfigError::InvalidRepo(format!(
                        "worktree.copy_untracked path {entry:?} must stay inside the repository"
                    )));
                }
            }
        }
        self.worktree = overlay.worktree;

        for (name, agent) in &mut self.agents {
            let overlaid = &overlay.agents[name];
            let mut sources = self.agent_sources.get(name).copied().unwrap_or_default();
            if let Some(floor) = overlaid.memory_reserve_mb {
                let reserve_bytes = |mb| self.admission.floor_bytes(mb * MIB);
                if agent.memory_reserve_mb.map_or(true, |trusted| {
                    reserve_bytes(floor) > reserve_bytes(trusted)
                }) {
                    if agent.memory_reserve_mb.is_none() {
                        self.repo_reserves_without_global.insert(name.clone());
                    }
                    agent.memory_reserve_mb = Some(floor);
                    sources.memory_reserve = ResourceSource::Repo;
                }
            }
            if let Some(cap) = overlaid.memory_max_mb {
                if agent.memory_max_mb.map_or(true, |trusted| cap < trusted) {
                    agent.memory_max_mb = Some(cap);
                    sources.memory_max = ResourceSource::Repo;
                }
            }
            if let Some(cap) = &overlaid.cpu_max {
                let cores = |cap: &CpuMax| cap.cores().expect("validated CPU max");
                if agent
                    .cpu_max
                    .as_ref()
                    .map_or(true, |trusted| cores(cap) < cores(trusted))
                {
                    agent.cpu_max = Some(cap.clone());
                    sources.cpu_max = ResourceSource::Repo;
                }
            }
            if sources != ResourceSources::default() {
                self.agent_sources.insert(name.clone(), sources);
            }
        }
        Ok(())
    }

    pub fn resource_sources(&self, agent: &str) -> ResourceSources {
        self.agent_sources.get(agent).copied().unwrap_or_default()
    }

    /// The repo supplies a floor for the history/default estimate.
    pub fn repo_reserve_needs_estimate(&self, agent: &str) -> bool {
        self.repo_reserves_without_global.contains(agent)
    }

    fn validate_reserves(&self) -> Result<(), ConfigError> {
        for (name, agent) in &self.agents {
            if let (Some(reserve), Some(max)) = (agent.memory_reserve_mb, agent.memory_max_mb) {
                if reserve > max {
                    let sources = self.resource_sources(name);
                    let layer = |source| match source {
                        ResourceSource::Repo => "repo",
                        _ => "global",
                    };
                    return Err(ConfigError::ReserveExceedsMax {
                        reserve: config_key(&["agents", name, "memory_reserve_mb"]),
                        reserve_source: layer(sources.memory_reserve),
                        max: config_key(&["agents", name, "memory_max_mb"]),
                        max_source: layer(sources.memory_max),
                    });
                }
            }
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let admission = &self.admission;
        let memory = &self.pressure.memory;
        let cpu = &self.pressure.cpu;
        let build = &self.gate.build;
        let history = self.history;
        for (valid, key) in [
            (
                (0.0..=1.0).contains(&admission.headroom),
                "admission.headroom",
            ),
            (
                admission.headroom_min_mb <= u64::MAX / MB,
                "admission.headroom_min_mb",
            ),
            (
                admission.pressure_beta.is_finite() && admission.pressure_beta >= 0.0,
                "admission.pressure_beta",
            ),
            (
                (1..=u64::MAX / MB).contains(&admission.default_estimate_mb),
                "admission.default_estimate_mb",
            ),
            (
                admission.estimate_quantile > 0.0 && admission.estimate_quantile <= 1.0,
                "admission.estimate_quantile",
            ),
            (
                admission.estimate_gamma.is_finite() && admission.estimate_gamma >= 1.0,
                "admission.estimate_gamma",
            ),
            (
                admission.estimate_min_mb <= u64::MAX / MB,
                "admission.estimate_min_mb",
            ),
            (admission.max_agents > 0, "admission.max_agents"),
            (history.limited_ttl_days > 0, "history.limited_ttl_days"),
            (history.limited_ttl_runs > 0, "history.limited_ttl_runs"),
            (
                history.limited_growth.is_finite() && history.limited_growth >= 1.0,
                "history.limited_growth",
            ),
            (
                history.bound_cap_fraction > 0.0 && history.bound_cap_fraction <= 1.0,
                "history.bound_cap_fraction",
            ),
            (
                history.relax_factor > 0.0 && history.relax_factor < 1.0,
                "history.relax_factor",
            ),
            (history.relax_clean_runs > 0, "history.relax_clean_runs"),
            (
                (1..=16).contains(&self.scheduler.workers),
                "scheduler.workers",
            ),
            (
                admission.hard_limit_factor.is_finite() && admission.hard_limit_factor >= 1.0,
                "admission.hard_limit_factor",
            ),
            (
                valid_psi(memory.psi_some_avg10),
                "pressure.memory.psi_some_avg10",
            ),
            (
                valid_psi(memory.psi_full_avg10),
                "pressure.memory.psi_full_avg10",
            ),
            (memory.throttle_max_s > 0, "pressure.memory.throttle_max_s"),
            (valid_psi(cpu.psi_some_avg10), "pressure.cpu.psi_some_avg10"),
            (build.tokens != Tokens::Fixed(0), "gate.build.tokens"),
            (
                self.external.docker.reserve_mb <= u64::MAX / MB,
                "external.docker.reserve_mb",
            ),
            (
                self.agents
                    .values()
                    .all(|agent| !agent.cmd.trim().is_empty()),
                "agents.*.cmd",
            ),
            (valid_slice_name(&self.slice), "slice"),
        ] {
            if !valid {
                return Err(ConfigError::Invalid(key));
            }
        }
        if !valid_delegated_roots(&self.placement.delegated_roots) {
            return Err(ConfigError::Invalid("placement.delegated_roots"));
        }
        for (name, agent) in &self.agents {
            if let Some(cpu_max) = &agent.cpu_max {
                let cores = cpu_max
                    .parsed_cores()
                    .ok()
                    .filter(|cores| cores.is_finite())
                    .ok_or(ConfigError::Invalid("agents.*.cpu_max"))?;
                if cores < MIN_CPU_MAX_CORES {
                    return Err(ConfigError::BelowMinimum {
                        key: config_key(&["agents", name, "cpu_max"]),
                        minimum: format!("{MIN_CPU_MAX_CORES} cores (5%)"),
                    });
                }
            }
            for (valid, key) in [
                (
                    agent
                        .memory_reserve_mb
                        .map_or(true, |mb| (1..=u64::MAX / MIB).contains(&mb)),
                    "agents.*.memory_reserve_mb",
                ),
                (
                    agent
                        .memory_max_mb
                        .map_or(true, |mb| (1..=u64::MAX / MIB).contains(&mb)),
                    "agents.*.memory_max_mb",
                ),
                (
                    agent
                        .cpu_weight
                        .map_or(true, |weight| (1..=10_000).contains(&weight)),
                    "agents.*.cpu_weight",
                ),
            ] {
                if !valid {
                    return Err(ConfigError::Invalid(key));
                }
            }
        }
        Ok(())
    }
}

fn parse_layer(input: &str, layer: &'static str) -> Result<Value, ConfigError> {
    toml::from_str(input).map_err(|source| ConfigError::Parse { layer, source })
}

fn config_key(path: &[&str]) -> String {
    path.iter()
        .map(|key| {
            if !key.is_empty()
                && key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
            {
                (*key).to_owned()
            } else {
                format!("{key:?}")
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn validate_repo_keys<'a>(
    table: &'a toml::Table,
    agents: &BTreeMap<String, AgentConfig>,
    path: &mut Vec<&'a str>,
) -> Result<(), ConfigError> {
    for (key, value) in table {
        path.push(key);
        match path.as_slice() {
            ["agents", name] if !agents.contains_key(*name) => {
                return Err(ConfigError::GlobalOnly(config_key(path)));
            }
            ["agents" | "gate" | "external" | "worktree"]
            | ["agents", _]
            | ["gate", "build"]
            | ["external", "docker"] => {
                let child = value
                    .as_table()
                    .ok_or_else(|| ConfigError::InvalidRepo(config_key(path)))?;
                validate_repo_keys(child, agents, path)?;
            }
            ["admission"
            | "scheduler"
            | "pressure"
            | "history"
            | "allow_eviction_without_checkpoint"
            | "slice"
            | "placement"]
            | ["agents", _, "cmd" | "hooks" | "priority" | "cpu_weight"]
            | ["gate", "build", "tokens" | "timeout_policy" | "fail_open"] => {
                let mut value = value;
                while let Some((key, child)) =
                    value.as_table().and_then(|table| table.iter().next())
                {
                    path.push(key);
                    value = child;
                }
                return Err(ConfigError::GlobalOnly(config_key(path)));
            }
            ["agents", _, "memory_max_mb" | "memory_reserve_mb" | "cpu_max"]
            | ["gate", "build", "match" | "max_wait_s"]
            | ["external", "docker", "match" | "reserve_mb"]
            | ["worktree", "copy_untracked"] => {}
            _ => return Err(ConfigError::UnknownRepoKey(config_key(path))),
        }
        path.pop();
    }
    Ok(())
}

fn union_patterns(trusted: &mut Vec<String>, repo: Vec<String>) {
    let mut seen = BTreeSet::new();
    trusted.extend(repo);
    trusted.retain(|pattern| seen.insert(pattern.clone()));
}

fn valid_psi(value: f64) -> bool {
    value > 0.0 && value <= 100.0
}

fn deny_fail_open<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    if bool::deserialize(deserializer)? {
        return Err(serde::de::Error::custom(ConfigError::FailOpen));
    }
    Ok(false)
}

fn merge(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Table(base), Value::Table(overlay)) => {
            for (key, value) in overlay {
                match base.get_mut(&key) {
                    Some(existing) => merge(existing, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).into()).collect()
}

/// A standalone "*" matches zero or more argv entries. The executable matches by basename.
fn matches_command(patterns: &[String], argv: &[String]) -> bool {
    let Some(program) = argv.first().filter(|arg| !arg.is_empty()) else {
        return false;
    };
    let program = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program);
    patterns.iter().any(|pattern| {
        // reachable[i] means the first i arguments matched the pattern so far.
        let mut reachable = vec![false; argv.len() + 1];
        reachable[0] = true;
        for token in pattern.split_whitespace() {
            if token == "*" {
                for index in 1..reachable.len() {
                    reachable[index] |= reachable[index - 1];
                }
            } else {
                for index in (0..argv.len()).rev() {
                    let arg = if index == 0 { program } else { &argv[index] };
                    reachable[index + 1] = reachable[index] && token == arg;
                }
                reachable[0] = false;
            }
        }
        reachable[argv.len()]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_design_defaults() {
        let config = Config::from_toml(None, None).unwrap();
        assert_eq!(config, Config::default());
        assert_eq!(config.admission.default_estimate_mb, 1500);
        assert_eq!(config.admission.backfill_limit, 3);
        assert_eq!(config.admission.on_capacity_lost, CapacityLostPolicy::Wait);
        assert_eq!(config.scheduler.aging_s, 0);
        assert_eq!(config.pressure.memory.throttle_max_s, 5);
        assert_eq!(config.gate.build.max_wait_s, 90);
        assert_eq!(config.worktree.copy_untracked, [".env", ".env.local"]);
        for (cores, tokens) in [(0, 1), (3, 1), (7, 1), (8, 2), (31, 7)] {
            assert_eq!(config.gate.build.tokens.resolve(cores), tokens);
        }
    }

    #[test]
    fn global_settings_are_retained_and_repo_can_replace_copy_list() {
        let config = Config::from_toml(
            Some(
                r#"
                [admission]
                headroom = 0.2
                dynamic_headroom = true
                pressure_beta = 0.25
                headroom_min_mb = 2000
                estimate_quantile = 0.95
                max_agents = 2
                backfill_limit = 5
                estimate_gamma = 1.2
                estimate_min_mb = 1800
                [pressure.memory]
                psi_full_avg10 = 9
                throttle_max_s = 8
                [gate.build]
                tokens = 3
                [agents.opencode]
                cmd = "opencode"
                [agents.codex]
                cmd = "/usr/bin/codex"
                [worktree]
                copy_untracked = [".env.dev"]
            "#,
            ),
            Some(
                r#"
                [worktree]
                copy_untracked = []
            "#,
            ),
        )
        .unwrap();
        assert_eq!(config.admission.headroom, 0.2);
        assert!(config.admission.dynamic_headroom);
        assert_eq!(config.admission.pressure_beta, 0.25);
        assert_eq!(config.admission.headroom_min_mb, 2000);
        assert_eq!(config.admission.estimate_quantile, 0.95);
        assert_eq!(config.admission.estimate_gamma, 1.2);
        assert_eq!(config.admission.estimate_min_mb, 1800);
        assert_eq!(config.admission.max_agents, 2);
        assert_eq!(config.admission.backfill_limit, 5);
        let serialized = toml::to_string(&config).unwrap();
        assert_eq!(Config::from_toml(Some(&serialized), None).unwrap(), config);
        assert_eq!(config.pressure.memory.psi_full_avg10, 9.0);
        assert_eq!(config.pressure.memory.psi_some_avg10, 10.0);
        assert_eq!(config.pressure.memory.throttle_max_s, 8);
        assert_eq!(config.gate.build.tokens.resolve(64), 3);
        assert_eq!(config.agents["codex"].cmd, "/usr/bin/codex");
        assert_eq!(
            config.agents["codex"].hooks.as_deref(),
            Some("codex-notify")
        );
        assert_eq!(config.agents["opencode"].hooks, None);
        assert!(config.worktree.copy_untracked.is_empty());
    }

    #[test]
    fn capacity_lost_policy_and_aging_parse_in_the_global_layer_only() {
        let config = Config::from_toml(
            Some("[admission]\non_capacity_lost = \"reject\"\n[scheduler]\naging_s = 120"),
            None,
        )
        .unwrap();
        assert_eq!(
            config.admission.on_capacity_lost,
            CapacityLostPolicy::Reject
        );
        assert_eq!(config.admission.on_capacity_lost.as_str(), "reject");
        assert_eq!(config.scheduler.aging_s, 120);
        for input in [
            "[admission]\non_capacity_lost = \"drop\"",
            "[scheduler]\naging_s = -1",
        ] {
            assert!(Config::from_toml(Some(input), None).is_err(), "{input}");
            assert!(Config::from_toml(None, Some(input)).is_err(), "{input}");
        }
    }

    #[test]
    fn rejects_global_fail_open_even_if_overridden() {
        let on = "[gate.build]\nfail_open = true";
        let off = "[gate.build]\nfail_open = false";
        assert!(matches!(
            Config::from_toml(Some(on), Some(off)),
            Err(ConfigError::FailOpen)
        ));
        for repo in [off, on] {
            assert_eq!(
                Config::from_toml(Some(off), Some(repo))
                    .unwrap_err()
                    .to_string(),
                "gate.build.fail_open can only be set in the global config"
            );
        }
        assert!(toml::from_str::<Config>(on).is_err());
    }

    #[test]
    fn rejects_unknown_or_invalid_settings() {
        for input in [
            "[admission]\nheadroom = nan",
            "[admission]\npressure_beta = inf",
            "[admission]\nestimate_gamma = 0.9",
            "[admission]\nestimate_quantile = 0",
            "[admission]\nhard_limit_factor = 0.1",
            "[admission]\nmax_agents = 0",
            "[admission]\nbackfill_limit = -1",
            "[admission]\nheadrom = 0.2",
            "[gate.build]\nmax_wait_s = -1",
            "[gate.build]\ntokens = 0",
            "[gate.build]\ntokens = \"Auto\"",
            "[gate.build]\ntimeout_policy = \"launch\"",
            "[pressure.memory]\nthrottle_max_s = 0",
            "[agents.custom]\nhooks = \"hook\"",
        ] {
            assert!(Config::from_toml(None, Some(input)).is_err(), "{input}");
        }
    }

    #[test]
    fn manual_resource_values_and_history_policy_validate() {
        let config = Config::from_toml(Some(
            "[agents.codex]\ncpu_max = 2\nmemory_reserve_mb = 1\n[history]\nlimited_growth = 1.5",
        ), None).unwrap();
        assert_eq!(
            config.agents["codex"].cpu_max.as_ref().unwrap().cores(),
            Ok(2.0)
        );
        assert_eq!(config.history.limited_growth, 1.5);
        assert_eq!(config.history.limited_ttl_days, 7);

        for input in [
            "[agents.codex]\nmemory_reserve_mb = 0",
            "[agents.codex]\nmemory_reserve_mb = -1",
            "[agents.codex]\nmemory_max_mb = 0",
            "[agents.codex]\ncpu_weight = 10001",
            "[agents.codex]\ncpu_weight = 0",
            "[agents.codex]\ncpu_max = 0.0",
            "[agents.codex]\ncpu_max = \"two\"",
            "[agents.codex]\npriority = \"normal\"",
            "[agents.codex]\nmemory_max_mib = 1",
            "[history]\nlimited_ttl_days = 0",
            "[history]\nlimited_ttl_runs = 0",
            "[history]\nlimited_growth = 0.5",
            "[history]\nbound_cap_fraction = 1.1",
            "[history]\nrelax_factor = 1",
            "[history]\nrelax_clean_runs = 0",
            "[history]\nrelax_clean_run = 1",
        ] {
            assert!(Config::from_toml(None, Some(input)).is_err(), "{input}");
        }
    }

    macro_rules! rejects_global_only {
        ($test:ident, $repo:literal, $key:literal) => {
            #[test]
            fn $test() {
                let error = Config::from_toml(None, Some($repo)).unwrap_err();
                assert_eq!(
                    error.to_string(),
                    concat!($key, " can only be set in the global config")
                );
            }
        };
    }

    rejects_global_only!(
        rejects_repo_cmd,
        "agents.codex.cmd = 'other'",
        "agents.codex.cmd"
    );
    rejects_global_only!(
        rejects_repo_hooks,
        "agents.codex.hooks = 'other'",
        "agents.codex.hooks"
    );
    rejects_global_only!(
        rejects_repo_agent_definition,
        "agents.new.memory_max_mb = 128",
        "agents.new"
    );
    rejects_global_only!(
        rejects_repo_priority,
        "agents.codex.priority = 'background'",
        "agents.codex.priority"
    );
    rejects_global_only!(
        rejects_repo_cpu_weight,
        "agents.codex.cpu_weight = 200",
        "agents.codex.cpu_weight"
    );
    rejects_global_only!(
        rejects_repo_admission,
        "admission.max_agents = 2",
        "admission.max_agents"
    );
    rejects_global_only!(
        rejects_repo_scheduler,
        "scheduler.workers = 1",
        "scheduler.workers"
    );
    rejects_global_only!(
        rejects_repo_pressure,
        "pressure.memory.psi_full_avg10 = 1",
        "pressure.memory.psi_full_avg10"
    );
    rejects_global_only!(
        rejects_repo_history,
        "history.limited_ttl_days = 2",
        "history.limited_ttl_days"
    );
    rejects_global_only!(
        rejects_repo_eviction,
        "allow_eviction_without_checkpoint = true",
        "allow_eviction_without_checkpoint"
    );
    rejects_global_only!(
        rejects_repo_tokens,
        "gate.build.tokens = 2",
        "gate.build.tokens"
    );
    rejects_global_only!(
        rejects_repo_timeout_policy,
        "gate.build.timeout_policy = 'retryable'",
        "gate.build.timeout_policy"
    );
    rejects_global_only!(rejects_repo_slice, "slice = 'vvtest-evil.slice'", "slice");
    rejects_global_only!(
        rejects_repo_allow_parent_limit_escape,
        "placement.allow_parent_limit_escape = true",
        "placement.allow_parent_limit_escape"
    );
    rejects_global_only!(
        rejects_repo_delegated_roots,
        "placement.delegated_roots = ['/user.slice/user-1000.slice/session.scope']",
        "placement.delegated_roots"
    );

    #[test]
    fn slice_name_defaults_and_global_override_validate() {
        assert_eq!(
            Config::from_toml(None, None).unwrap().slice,
            DEFAULT_SLICE_NAME
        );
        let config = Config::from_toml(Some("slice = 'vvtest-p2.slice'"), None).unwrap();
        assert_eq!(config.slice, "vvtest-p2.slice");
        // A repo value is refused (above macro) and can never win over
        // the global one even if key validation were bypassed: the
        // merged overlay's slice is not applied by `apply_repo`.
        assert_eq!(
            Config::from_toml(Some("slice = 'vvtest-p2.slice'"), Some(""))
                .unwrap()
                .slice,
            "vvtest-p2.slice"
        );
        assert!(valid_slice_name("vvtest-e2e-123.slice"));
        assert!(valid_slice_name("vvtest_e2e_123.slice"));
        assert!(valid_slice_name("vvtest-.probe.slice"));
        for invalid in [
            "slice = ''",
            "slice = 'slice'",
            "slice = '.slice'",
            "slice = '-x.slice'",
            "slice = 'a/b.slice'",
            "slice = '../x.slice'",
            "slice = 'a..b.slice'",
            "slice = 'vvtest--x.slice'",
            "slice = 'vvtest-.slice'",
            "slice = 'vvtest-x-.slice'",
        ] {
            assert!(Config::from_toml(Some(invalid), None).is_err(), "{invalid}");
            assert!(Config::from_toml(None, Some(invalid)).is_err(), "{invalid}");
        }
    }

    #[test]
    fn placement_keys_default_global_set_and_roots_validate() {
        let default = Config::from_toml(None, None).unwrap();
        assert!(!default.placement.allow_parent_limit_escape);
        assert!(default.placement.delegated_roots.is_empty());

        let global = "[placement]\nallow_parent_limit_escape = true\n\
                      delegated_roots = ['/user.slice/user-1000.slice/session.scope', '/vvtest.slice']";
        let config = Config::from_toml(Some(global), None).unwrap();
        assert!(config.placement.allow_parent_limit_escape);
        assert_eq!(
            config.placement.delegated_roots,
            [
                "/user.slice/user-1000.slice/session.scope".to_owned(),
                "/vvtest.slice".to_owned()
            ]
        );
        // Neither key is applied from the repo overlay (repo values are
        // refused by the macro tests above; the global values survive
        // an empty repo layer).
        let config = Config::from_toml(Some(global), Some("")).unwrap();
        assert!(config.placement.allow_parent_limit_escape);
        assert_eq!(config.placement.delegated_roots.len(), 2);
        // Serialized form round-trips through the global layer.
        let serialized = toml::to_string(&config).unwrap();
        assert_eq!(Config::from_toml(Some(&serialized), None).unwrap(), config);

        for invalid in [
            // Relative, the cgroup root itself, and empty.
            "placement.delegated_roots = ['user.slice']",
            "placement.delegated_roots = ['/']",
            "placement.delegated_roots = ['']",
            // Non-normalized: `..`, `.`, empty components, trailing slash.
            "placement.delegated_roots = ['/a/../b']",
            "placement.delegated_roots = ['/../b']",
            "placement.delegated_roots = ['/a/./b']",
            "placement.delegated_roots = ['/a//b']",
            "placement.delegated_roots = ['//a/b']",
            "placement.delegated_roots = ['/a/b/']",
            // Duplicated entry.
            "placement.delegated_roots = ['/a/b', '/a/b']",
        ] {
            let error = Config::from_toml(Some(invalid), None).unwrap_err();
            assert_eq!(
                error.to_string(),
                "invalid placement.delegated_roots",
                "{invalid}"
            );
        }
        // More than MAX_DELEGATED_ROOTS entries.
        let too_many = (0..=MAX_DELEGATED_ROOTS)
            .map(|index| format!("'/r{index}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let input = format!("placement.delegated_roots = [{too_many}]");
        assert_eq!(
            Config::from_toml(Some(&input), None)
                .unwrap_err()
                .to_string(),
            "invalid placement.delegated_roots"
        );
        // Exactly the maximum is accepted.
        let at_max = (0..MAX_DELEGATED_ROOTS)
            .map(|index| format!("'/r{index}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let input = format!("placement.delegated_roots = [{at_max}]");
        assert_eq!(
            Config::from_toml(Some(&input), None)
                .unwrap()
                .placement
                .delegated_roots
                .len(),
            MAX_DELEGATED_ROOTS
        );
        // A non-boolean escape flag and unknown placement keys fail.
        for invalid in [
            "placement.allow_parent_limit_escape = 'yes'",
            "placement.delegated_root = ['/a']",
        ] {
            assert!(Config::from_toml(Some(invalid), None).is_err(), "{invalid}");
        }
    }

    #[test]
    fn rejects_unknown_fields_in_both_layers() {
        let input = "agents.codex.memory_max_mib = 128";
        let global = Config::from_toml(Some(input), None).unwrap_err();
        let ConfigError::Parse { source, .. } = global else {
            panic!("expected the TOML error for the unknown key");
        };
        assert!(source
            .to_string()
            .contains("unknown field `memory_max_mib`"));
        let local = Config::from_toml(None, Some(input)).unwrap_err();
        assert_eq!(
            local.to_string(),
            "unknown repo config key agents.codex.memory_max_mib"
        );
        assert!(Config::from_toml(None, Some("agents = []")).is_err());
    }

    #[test]
    fn repo_patterns_union_in_trusted_order_and_deduplicate() {
        let global = r#"
            gate.build.match = ["cargo *", "npm install", "cargo *"]
            external.docker.match = ["docker run *", "docker build *"]
        "#;
        let repo = r#"
            gate.build.match = ["npm install", "make *", "make *", "just *"]
            external.docker.match = ["docker build *", "podman run *", "podman run *"]
        "#;
        let config = Config::from_toml(Some(global), Some(repo)).unwrap();
        assert_eq!(
            config.gate.build.patterns,
            ["cargo *", "npm install", "make *", "just *"]
        );
        assert_eq!(
            config.external.docker.patterns,
            ["docker run *", "docker build *", "podman run *"]
        );

        let empty = "gate.build.match = []\nexternal.docker.match = []";
        let config = Config::from_toml(None, Some(empty)).unwrap();
        assert_eq!(
            config.gate.build.patterns,
            Config::default().gate.build.patterns
        );
        assert_eq!(
            config.external.docker.patterns,
            Config::default().external.docker.patterns
        );
    }

    #[test]
    fn repo_resource_values_clamp_against_trusted_values() {
        let global = r#"
            gate.build.max_wait_s = 30
            external.docker.reserve_mb = 3000
            [agents.custom]
            cmd = "custom"
            memory_max_mb = 2000
            cpu_max = "130%"
        "#;
        for (wait, docker, memory, cpu, expected, source) in [
            (
                50,
                2000,
                2200,
                "1.5",
                (30, 3000, 2000, 1.3),
                ResourceSource::Global,
            ),
            (
                10,
                4000,
                1500,
                "1",
                (10, 4000, 1500, 1.0),
                ResourceSource::Repo,
            ),
            (
                30,
                3000,
                2000,
                "1.3",
                (30, 3000, 2000, 1.3),
                ResourceSource::Global,
            ),
        ] {
            let repo = format!(
                "gate.build.max_wait_s = {wait}\nexternal.docker.reserve_mb = {docker}\n[agents.custom]\nmemory_max_mb = {memory}\ncpu_max = {cpu}"
            );
            let config = Config::from_toml(Some(global), Some(&repo)).unwrap();
            let agent = &config.agents["custom"];
            assert_eq!(
                (
                    config.gate.build.max_wait_s,
                    config.external.docker.reserve_mb,
                    agent.memory_max_mb.unwrap(),
                    agent.cpu_max.as_ref().unwrap().cores().unwrap()
                ),
                expected
            );
            let sources = config.resource_sources("custom");
            assert_eq!((sources.memory_max, sources.cpu_max), (source, source));
        }
        let repo = "[agents.codex]\nmemory_max_mb = 128\ncpu_max = '5%'";
        let config = Config::from_toml(None, Some(repo)).unwrap();
        assert_eq!(config.agents["codex"].memory_max_mb, Some(128));
        assert_eq!(
            config.agents["codex"].cpu_max.as_ref().unwrap().cores(),
            Ok(0.05)
        );
        let sources = config.resource_sources("codex");
        assert_eq!(
            (sources.memory_max, sources.cpu_max),
            (ResourceSource::Repo, ResourceSource::Repo)
        );
    }

    #[test]
    fn rejects_repo_copy_paths_that_escape_the_repository() {
        for path in ["/outside", "../outside", "nested/../file", "nested/.."] {
            let input = format!("worktree.copy_untracked = [{path:?}]");
            let error = Config::from_toml(None, Some(&input))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("worktree.copy_untracked") && error.contains(path),
                "{error}"
            );
        }
        let valid = "worktree.copy_untracked = ['nested/.env', 'foo..bar']";
        let config = Config::from_toml(None, Some(valid)).unwrap();
        assert_eq!(config.worktree.copy_untracked, ["nested/.env", "foo..bar"]);
    }

    #[test]
    fn rejects_zero_repo_gate_wait() {
        let error = Config::from_toml(None, Some("gate.build.max_wait_s = 0")).unwrap_err();
        assert!(error.to_string().contains("gate.build.max_wait_s"));
        assert_eq!(
            Config::from_toml(Some("gate.build.max_wait_s = 0"), None)
                .unwrap()
                .gate
                .build
                .max_wait_s,
            0
        );
    }

    #[test]
    fn cap_minimums_apply_to_global_and_repo_values_before_clamping() {
        for (key, value, minimum) in [
            ("memory_max_mb", "63", "64 MiB"),
            ("memory_max_mb", "-1", "64 MiB"),
            ("cpu_max", "0.049", "0.05 cores (5%)"),
            ("cpu_max", "'4%'", "0.05 cores (5%)"),
            ("cpu_max", "0", "0.05 cores (5%)"),
        ] {
            let input = format!("agents.codex.{key} = {value}");
            let expected = format!("agents.codex.{key} must be at least {minimum}");
            for (global, repo) in [(Some(input.as_str()), None), (None, Some(input.as_str()))] {
                assert_eq!(
                    Config::from_toml(global, repo).unwrap_err().to_string(),
                    expected
                );
            }
        }
        assert!(Config::from_toml(Some("agents.codex.memory_max_mb = 64"), None).is_ok());
    }

    #[test]
    fn explicit_reserve_conflict_identifies_both_effective_sources() {
        let global = "[agents.codex]\nmemory_reserve_mb = 128\nmemory_max_mb = 256";
        for (repo, reserve_source, max_source) in [
            ("agents.codex.memory_max_mb = 64", "global", "repo"),
            ("agents.codex.memory_reserve_mb = 512", "repo", "global"),
        ] {
            let error = Config::from_toml(Some(global), Some(repo)).unwrap_err();
            assert_eq!(error.to_string(), format!(
                "agents.codex.memory_reserve_mb ({reserve_source}) exceeds agents.codex.memory_max_mb ({max_source})"
            ));
        }
        for (global, repo, source) in [(Some(global), None, "global"), (None, Some(global), "repo")]
        {
            let invalid = global.or(repo).unwrap().replace("256", "64");
            let (global, repo) = (
                global.map(|_| invalid.as_str()),
                repo.map(|_| invalid.as_str()),
            );
            let error = Config::from_toml(global, repo).unwrap_err();
            assert_eq!(error.to_string(), format!(
                "agents.codex.memory_reserve_mb ({source}) exceeds agents.codex.memory_max_mb ({source})"
            ));
        }
        let equality = "agents.codex.memory_max_mb = 128";
        assert!(Config::from_toml(Some(global), Some(equality)).is_ok());
        let automatic = "agents.codex.memory_max_mb = 64";
        assert!(Config::from_toml(None, Some(automatic)).is_ok());
    }

    #[test]
    fn parses_cli_memory_and_cpu_units() {
        for (input, bytes) in [
            ("1024K", MIB),
            ("1024KiB", MIB),
            ("2M", 2 * MIB),
            ("2MiB", 2 * MIB),
            ("2", 2 * MIB),
            ("2G", 2048 * MIB),
            ("1.5GiB", 1536 * MIB),
        ] {
            assert_eq!(parse_memory_size(input), Ok(bytes));
        }
        for input in ["-1G", "0", "", "1T", "G", "99999999999999999G"] {
            assert!(parse_memory_size(input).is_err(), "{input}");
        }
        for (input, cores) in [("150%", 1.5), ("2", 2.0), ("0.5", 0.5)] {
            assert_eq!(parse_cpu_cores(input), Ok(cores));
        }
        for input in ["0", "-0.5", "0%", "nan", "inf", "two"] {
            assert!(parse_cpu_cores(input).is_err(), "{input}");
        }
    }

    #[test]
    fn patterns_match_command_tokens_without_collapsing_arguments() {
        let config = Config::default();
        let gate = &config.gate.build;
        assert!(gate.matches(&strings(&["/usr/bin/cargo", "test", "--locked"])));
        assert!(gate.matches(&strings(&["npm", "run", "build"])));
        assert!(!gate.matches(&strings(&["npm", "build test"])));
        assert!(!gate.matches(&strings(&["git", "status"])));
        let docker = &config.external.docker;
        assert_eq!(
            docker.reservation_bytes(&strings(&["docker", "compose", "up"])),
            Some(2048 * MB)
        );
        assert_eq!(docker.reservation_bytes(&strings(&["docker", "ps"])), None);
    }
}
