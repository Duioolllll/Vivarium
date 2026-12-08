//! Parse configuration text supplied by the daemon from the global and repo paths.

use crate::{Priority, MIB};
use serde::{Deserialize, Deserializer, Serialize};
use std::{collections::BTreeMap, path::Path};
use toml::Value;

pub const GLOBAL_PATH: &str = ".config/vivarium/vivarium.toml";
pub const REPO_PATH: &str = ".vivarium/vivarium.toml";
pub const MB: u64 = 1_000_000;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid {layer} vivarium config: {source}")]
    Parse {
        layer: &'static str,
        #[source]
        source: toml::de::Error,
    },
    #[error("invalid {0}")]
    Invalid(&'static str),
    #[error("gate.build.fail_open must be false")]
    FailOpen,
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
    pub worktree: WorktreeConfig,
    /// Let the daemon stop a workload without a checkpoint under critical memory pressure.
    pub allow_eviction_without_checkpoint: bool,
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
        }
    }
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
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SchedulerConfig {
    /// Maximum concurrent lifecycle jobs (launch, stop, and checkpoints).
    pub workers: usize,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self { workers: 4 }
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
        match self {
            Self::Cores(cores) => validate_cpu_cores(*cores),
            Self::Percent(value) if value.ends_with('%') => parse_cpu_cores(value),
            Self::Percent(_) => Err("a CPU max string must be a percentage"),
        }
    }
}

pub fn parse_cpu_cores(value: &str) -> Result<f64, &'static str> {
    let (number, divisor) = value
        .strip_suffix('%')
        .map_or((value, 1.0), |number| (number, 100.0));
    let number = number
        .parse::<f64>()
        .map_err(|_| "CPU max must be a number of cores or a percentage")?;
    validate_cpu_cores(number / divisor)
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
    /// Merge repo keys over global keys. Tables merge recursively and arrays replace.
    /// The caller reads both optional files and passes their contents here.
    pub fn from_toml(global: Option<&str>, repo: Option<&str>) -> Result<Self, ConfigError> {
        let default = Self::default();
        let agents = Value::try_from(&default.agents).expect("default agents are TOML-compatible");
        let mut merged = Value::Table(toml::Table::from_iter([("agents".into(), agents)]));
        let mut agent_sources = BTreeMap::<String, ResourceSources>::new();
        for (layer, input, source) in [
            ("global", global, ResourceSource::Global),
            ("repo", repo, ResourceSource::Repo),
        ] {
            let Some(input) = input else { continue };
            let table: Value =
                toml::from_str(input).map_err(|source| ConfigError::Parse { layer, source })?;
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
                    let sources = agent_sources.entry(name.clone()).or_default();
                    for (field, slot) in [
                        ("memory_reserve_mb", &mut sources.memory_reserve),
                        ("memory_max_mb", &mut sources.memory_max),
                        ("cpu_weight", &mut sources.cpu_weight),
                        ("cpu_max", &mut sources.cpu_max),
                        ("priority", &mut sources.priority),
                    ] {
                        if agent.get(field).is_some() {
                            *slot = source;
                        }
                    }
                }
            }
            merge(&mut merged, table);
        }
        let mut config: Self = merged.try_into().map_err(|source| ConfigError::Parse {
            layer: "merged",
            source,
        })?;
        // Omit empty entries so serializing and re-reading old configs is lossless.
        agent_sources.retain(|_, sources| *sources != ResourceSources::default());
        config.agent_sources = agent_sources;
        config.validate()?;
        Ok(config)
    }

    pub fn resource_sources(&self, agent: &str) -> ResourceSources {
        self.agent_sources.get(agent).copied().unwrap_or_default()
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
        ] {
            if !valid {
                return Err(ConfigError::Invalid(key));
            }
        }
        for agent in self.agents.values() {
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
                (
                    agent
                        .cpu_max
                        .as_ref()
                        .map_or(true, |max| max.cores().is_ok()),
                    "agents.*.cpu_max",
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
        assert_eq!(config.pressure.memory.throttle_max_s, 5);
        assert_eq!(config.gate.build.max_wait_s, 90);
        assert_eq!(config.worktree.copy_untracked, [".env", ".env.local"]);
        for (cores, tokens) in [(0, 1), (3, 1), (7, 1), (8, 2), (31, 7)] {
            assert_eq!(config.gate.build.tokens.resolve(cores), tokens);
        }
    }

    #[test]
    fn repo_overrides_leaves_and_replaces_arrays() {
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
                [gate.build]
                tokens = "auto"
                [agents.codex]
                cmd = "/usr/bin/codex"
                [worktree]
                copy_untracked = [".env.dev"]
            "#,
            ),
            Some(
                r#"
                [admission]
                estimate_gamma = 1.2
                estimate_min_mb = 1800
                max_agents = 3
                backfill_limit = 0
                [pressure.memory]
                psi_full_avg10 = 9
                throttle_max_s = 8
                [gate.build]
                tokens = 3
                [agents.opencode]
                cmd = "opencode"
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
        assert_eq!(config.admission.max_agents, 3);
        assert_eq!(config.admission.backfill_limit, 0);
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
    fn rejects_fail_open_in_either_file_even_if_overridden() {
        let on = "[gate.build]\nfail_open = true";
        let off = "[gate.build]\nfail_open = false";
        assert!(matches!(
            Config::from_toml(Some(on), Some(off)),
            Err(ConfigError::FailOpen)
        ));
        assert!(matches!(
            Config::from_toml(Some(off), Some(on)),
            Err(ConfigError::FailOpen)
        ));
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
        let config = Config::from_toml(None, Some(
            "[agents.codex]\ncpu_max = 2\nmemory_reserve_mb = 1\n[history]\nlimited_growth = 1.5",
        )).unwrap();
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
