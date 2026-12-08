mod detect;
mod policy;
pub(crate) mod save;
mod service;
mod ui;

use std::collections::BTreeSet;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::Args as ClapArgs;
use toml::{Table, Value};
use vivarium_core::{
    config::{self, AgentConfig, Config, CpuMax},
    Priority,
};

use self::{
    detect::System,
    policy::{Limits, Machine, Policy},
    service::Systemd,
};
use crate::linux::{doctor_report, DoctorProbe, DoctorReport};

pub(crate) const APPLY_NOTE: &str =
    "New vivarium run commands load agent settings. Running agents and resumes keep stored settings.";
pub(crate) const DAEMON_NOTE: &str = "Daemon policy loads at startup.";

#[derive(ClapArgs)]
pub(crate) struct Args {
    /// Generate a config without asking questions
    #[arg(long)]
    non_interactive: bool,
    /// Resource policy (required in non-interactive mode)
    #[arg(long, value_enum)]
    policy: Option<Policy>,
    /// Comma-separated agent names (defaults to the detected CLIs)
    #[arg(long, value_delimiter = ',')]
    agents: Option<Vec<String>>,
    /// Authorize the config write in non-interactive mode
    #[arg(long)]
    yes: bool,
    /// Print the proposed config without saving or starting the daemon
    #[arg(long)]
    dry_run: bool,
    /// Start the daemon via the systemd user manager after saving
    #[arg(long)]
    start_daemon: bool,
    /// Authorize replacing a custom systemd user unit in non-interactive mode
    #[arg(long, requires = "start_daemon")]
    replace_unit: bool,
}

pub(crate) fn run(args: Args) -> Result<i32> {
    let interactive = !args.non_interactive
        && !args.dry_run
        && io::stdin().is_terminal()
        && io::stdout().is_terminal();
    if !interactive && args.policy.is_none() {
        eprintln!("vivarium: non-interactive init requires --policy conservative, balanced, or performance");
        return Ok(2);
    }
    let system = System::probe();
    let manager = Systemd::new(interactive);
    let manager_available = interactive && service::available(&manager);
    let draft = Draft::load(system, args.policy, args.agents.as_deref())?;
    if interactive {
        return ui::run(draft, &manager, manager_available);
    }
    let review = draft.review()?;
    if args.dry_run || !args.yes {
        print!("{}", review.contents);
        io::stdout().flush()?;
        if !args.yes {
            eprintln!("vivarium: use --yes to authorize saving the generated config");
            return Ok(2);
        }
        return Ok(0);
    }
    println!("{}", draft.save(&review)?);
    println!("{APPLY_NOTE}");
    println!("{DAEMON_NOTE}");
    if args.start_daemon {
        use signal_hook::{
            consts::{SIGINT, SIGTERM},
            flag,
        };
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        // Defer exit until any systemd changes can be rolled back.
        let cancelled = Arc::new(AtomicBool::new(false));
        flag::register(SIGINT, Arc::clone(&cancelled))?;
        flag::register(SIGTERM, Arc::clone(&cancelled))?;
        println!(
            "{}",
            start(
                &manager,
                |_| Ok(args.replace_unit),
                || Ok(cancelled.load(Ordering::Relaxed)),
            )?
        );
    } else if draft.system.doctor.socket != Some(true) {
        println!("{}", service::MANUAL);
    }
    Ok(0)
}

fn start(
    manager: &Systemd,
    confirm_replace: impl FnOnce(&str) -> Result<bool>,
    cancelled: impl FnOnce() -> Result<bool>,
) -> Result<String> {
    let result = service::start(manager, confirm_replace, || {
        let paths = vivarium_daemon::Paths::from_env()?;
        let stream = service::await_socket(&paths.socket);
        let report = stream.map(|stream| doctor_report(DoctorProbe::VerifyDaemon(stream)));
        if cancelled()? {
            bail!("daemon setup cancelled");
        }
        let report = report?;
        if !report.daemon_verified {
            bail!("the daemon did not respond to vivarium doctor");
        }
        Ok(report)
    })
    .map_err(|error| anyhow::anyhow!("the config was saved, but daemon setup failed. {error:#}"))?;
    let (message, report, backup): (&str, DoctorReport, _) = match result {
        service::Start::Manual => return Ok(service::MANUAL.into()),
        service::Start::AlreadyRunning(report) => ("The daemon is already running.", report, None),
        service::Start::Managed { report, backup } => (
            "The systemd user service is enabled and running.",
            report,
            backup,
        ),
    };
    let mut output = format!("{message}\n{report}");
    if let Some(backup) = backup {
        output.push_str(&format!(
            "User unit backup saved to {}.\n",
            backup.display()
        ));
    }
    if !report.caps.delegated_memory {
        output.push_str(
            "Without cgroup delegation, Vivarium uses process groups without memory.max.\n",
        );
    }
    Ok(output)
}

struct Draft {
    system: System,
    machine: Machine,
    path: PathBuf,
    original: Option<String>,
    table: Table,
    config: Config,
    agents: Vec<Agent>,
    policy: Policy,
    recommendation: (Policy, &'static str),
}

impl Draft {
    fn load(system: System, policy: Option<Policy>, agents: Option<&[String]>) -> Result<Self> {
        let path = save::config_path()?;
        let original = save::read_optional(&path)?;
        let table: Table = original
            .as_deref()
            .map(toml::from_str)
            .transpose()
            .context("could not parse the global config")?
            .unwrap_or_default();
        let config = Config::from_toml(original.as_deref(), None)?;
        let machine = Machine::new(
            system.memory,
            system
                .doctor
                .admission_memory
                .as_ref()
                .ok()
                .map(|m| m.available.bytes),
            system.cores,
        );
        let recommendation = machine.recommend(config.admission);
        let configured = table.get("agents").and_then(Value::as_table);
        let search_path = std::env::var_os("PATH").unwrap_or_default();
        let mut names: BTreeSet<&str> = detect::TOOLS.iter().map(|(name, _)| *name).collect();
        if let Some(configured) = configured {
            names.extend(configured.keys().map(String::as_str));
        }
        if let Some(explicit) = agents {
            for name in explicit {
                validate_name(name)?;
                names.insert(name);
            }
        }
        let agents = names
            .into_iter()
            .map(|name| {
                let current = config
                    .agents
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| bare_agent(name));
                let detected = detect::executable(current.cmd.as_ref(), &search_path);
                let selected = agents.map_or_else(
                    || detected || configured.is_some_and(|table| table.contains_key(name)),
                    |names| names.iter().any(|entry| entry == name),
                );
                Agent::new(name.into(), current, detected, selected)
            })
            .collect();
        let saved_policy = Policy::ALL.into_iter().find(|policy| {
            let limits = policy.derive(machine, config.admission);
            table.contains_key("admission")
                && (config.admission.headroom - limits.headroom).abs() < f64::EPSILON
                && (config.admission.hard_limit_factor - limits.hard_limit_factor).abs()
                    < f64::EPSILON
        });
        Ok(Self {
            system,
            machine,
            path,
            original,
            table,
            config,
            agents,
            policy: policy.or(saved_policy).unwrap_or(recommendation.0),
            recommendation,
        })
    }

    fn limits(&self) -> Limits {
        let admission = self.config.admission;
        let mut limits = self.policy.derive(self.machine, admission);
        // Free RAM changes from moment to moment. Keep the cap from the prior
        // sizing pass when the policy, machine capacity and estimate match.
        if self
            .original
            .as_deref()
            .is_some_and(|text| text.starts_with(&self.policy_stamp()))
            && (admission.headroom - limits.headroom).abs() < f64::EPSILON
            && (admission.hard_limit_factor - limits.hard_limit_factor).abs() < f64::EPSILON
            && admission.max_agents <= self.machine.cores
        {
            limits.max_agents = admission.max_agents;
            limits.estimated_agents = limits.estimated_agents.min(limits.max_agents);
        }
        limits
    }

    fn policy_stamp(&self) -> String {
        let admission = self.config.admission;
        format!(
            "# Vivarium init {} ({} MiB RAM, {} cores, {} MiB per agent, {} MB minimum headroom)\n",
            self.policy.label(),
            self.machine.total / (1024 * 1024),
            self.machine.cores,
            admission.estimate_bytes(None) / (1024 * 1024),
            if admission.dynamic_headroom {
                admission.headroom_min_mb
            } else {
                0
            },
        )
    }

    fn review(&self) -> Result<Review> {
        let updated = merge(&self.table, self.limits(), &self.agents)?;
        let contents = match &self.original {
            Some(original) if updated == self.table => original.clone(),
            _ => format!(
                "{}{}",
                self.policy_stamp(),
                toml::to_string_pretty(&updated)?
            ),
        };
        Config::from_toml(Some(&contents), None)?;
        let mut changes = Vec::new();
        changed_keys(&self.table, &updated, "", &mut changes);
        Ok(Review { contents, changes })
    }

    fn save(&self, review: &Review) -> Result<String> {
        let message = match save::config(&self.path, self.original.as_deref(), &review.contents)? {
            save::Saved::Unchanged => format!("Config unchanged at {}.", self.path.display()),
            save::Saved::Written { backup } => {
                let mut message = format!("Saved {}.", self.path.display());
                if let Some(backup) = backup {
                    message.push_str(&format!(" Backup saved to {}.", backup.display()));
                }
                message
            }
        };
        Ok(message)
    }
}

struct Review {
    contents: String,
    changes: Vec<String>,
}

fn merge(original: &Table, limits: Limits, agents: &[Agent]) -> Result<Table> {
    let mut updated = original.clone();
    let admission = table(&mut updated, "admission")?;
    admission.insert("headroom".into(), Value::Float(limits.headroom));
    admission.insert(
        "max_agents".into(),
        Value::Integer(i64::try_from(limits.max_agents)?),
    );
    admission.insert(
        "hard_limit_factor".into(),
        Value::Float(limits.hard_limit_factor),
    );
    table(table(&mut updated, "gate")?, "build")?.insert(
        "tokens".into(),
        Value::Integer(i64::try_from(limits.tokens)?),
    );
    for agent in agents.iter().filter(|agent| agent.selected) {
        let config = agent.config()?;
        let fields = table(table(&mut updated, "agents")?, &agent.name)?;
        let managed = Value::try_from(config)?.try_into::<Table>()?;
        fields.retain(|key, _| {
            !["cmd", "hooks"].contains(&key) && !Field::ALL.iter().any(|field| field.key() == key)
        });
        fields.extend(managed);
    }
    Ok(updated)
}

fn table<'a>(parent: &'a mut Table, key: &str) -> Result<&'a mut Table> {
    parent
        .entry(key.to_owned())
        .or_insert_with(|| Value::Table(Table::new()))
        .as_table_mut()
        .with_context(|| format!("{key} must be a TOML table"))
}

fn changed_keys(old: &Table, new: &Table, prefix: &str, changes: &mut Vec<String>) {
    for key in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
        let path = format!("{prefix}{key}");
        match (old.get(key), new.get(key)) {
            (Some(Value::Table(old)), Some(Value::Table(new))) => {
                changed_keys(old, new, &format!("{path}."), changes);
            }
            (None, Some(Value::Table(new))) => {
                changed_keys(&Table::new(), new, &format!("{path}."), changes);
            }
            (Some(old), Some(new)) if old != new => {
                changes.push(format!("{path}: {old} → {new}"));
            }
            (None, Some(new)) => changes.push(format!("{path}: added {new}")),
            (Some(old), None) => changes.push(format!("{path}: removed {old}")),
            _ => {}
        }
    }
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 48
        || !name.as_bytes()[0].is_ascii_alphanumeric()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        bail!("use 1–48 letters, digits, hyphens or underscores, starting with a letter or digit");
    }
    Ok(())
}

fn bare_agent(cmd: &str) -> AgentConfig {
    AgentConfig {
        cmd: cmd.into(),
        hooks: None,
        memory_reserve_mb: None,
        memory_max_mb: None,
        cpu_max: None,
        cpu_weight: None,
        priority: None,
    }
}

struct Agent {
    name: String,
    cmd: String,
    hooks: Option<String>,
    detected: bool,
    selected: bool,
    advanced: bool,
    fields: [String; 5],
}

impl Agent {
    fn new(name: String, config: AgentConfig, detected: bool, selected: bool) -> Self {
        let fields = [
            config
                .memory_reserve_mb
                .map(|value| value.to_string())
                .unwrap_or_default(),
            config
                .memory_max_mb
                .map(|value| value.to_string())
                .unwrap_or_default(),
            config
                .cpu_max
                .as_ref()
                .map(|value| match value {
                    CpuMax::Percent(percent) => percent.clone(),
                    CpuMax::Cores(cores) => cores.to_string(),
                })
                .unwrap_or_default(),
            config
                .cpu_weight
                .map(|value| value.to_string())
                .unwrap_or_default(),
            config
                .priority
                .map(|value| match value {
                    Priority::Interactive => "interactive".into(),
                    Priority::Background => "background".into(),
                })
                .unwrap_or_default(),
        ];
        let advanced = fields.iter().any(|field| !field.is_empty());
        Self {
            name,
            cmd: config.cmd,
            hooks: config.hooks,
            detected,
            selected,
            advanced,
            fields,
        }
    }

    fn config(&self) -> Result<AgentConfig> {
        let mut config = AgentConfig {
            hooks: self.hooks.clone(),
            ..bare_agent(&self.cmd)
        };
        if self.advanced {
            for field in Field::ALL {
                field.apply(&mut config, &self.fields[field as usize])?;
            }
        }
        Ok(config)
    }
}

#[derive(Clone, Copy)]
enum Field {
    MemoryReserve,
    MemoryMax,
    CpuMax,
    CpuWeight,
    Priority,
}

impl Field {
    const ALL: [Self; 5] = [
        Self::MemoryReserve,
        Self::MemoryMax,
        Self::CpuMax,
        Self::CpuWeight,
        Self::Priority,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::MemoryReserve => "memory_reserve_mb",
            Self::MemoryMax => "memory_max_mb",
            Self::CpuMax => "cpu_max",
            Self::CpuWeight => "cpu_weight",
            Self::Priority => "priority",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::MemoryReserve | Self::MemoryMax => {
                "Enter a memory size in MiB or use a suffix, e.g. 2GiB."
            }
            Self::CpuMax => "Enter the number of cores or a percentage of one core.",
            Self::CpuWeight => "Enter a weight from 1 to 10000.",
            Self::Priority => "Enter interactive or background.",
        }
    }

    fn apply(self, config: &mut AgentConfig, value: &str) -> Result<()> {
        let value = value.trim();
        if value.is_empty() {
            return Ok(());
        }
        match self {
            Self::MemoryReserve | Self::MemoryMax => {
                let bytes = config::parse_memory_size(value).map_err(anyhow::Error::msg)?;
                if bytes % vivarium_core::MIB != 0 {
                    bail!("configured memory must be a whole number of MiB");
                }
                let mb = Some(bytes / vivarium_core::MIB);
                match self {
                    Self::MemoryReserve => config.memory_reserve_mb = mb,
                    _ => config.memory_max_mb = mb,
                }
            }
            Self::CpuMax => {
                let cores = config::parse_cpu_cores(value).map_err(anyhow::Error::msg)?;
                config.cpu_max = Some(if value.ends_with('%') {
                    CpuMax::Percent(value.into())
                } else {
                    CpuMax::Cores(cores)
                });
            }
            Self::CpuWeight => {
                config.cpu_weight = Some(
                    value
                        .parse()
                        .ok()
                        .filter(|weight| (1..=10_000).contains(weight))
                        .context("CPU weight must be a whole number from 1 to 10000")?,
                );
            }
            Self::Priority => {
                config.priority = Some(match value {
                    "interactive" => Priority::Interactive,
                    "background" => Priority::Background,
                    _ => bail!("priority must be interactive or background"),
                })
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_merge_preserves_unmanaged_keys_and_unselected_agents() {
        let old: Table = toml::from_str(
            r#"
[gate.build]
max_wait_s = 4
[history]
limited_ttl_days = 2
[agents.claude]
cmd = "claude"
cpu_weight = 250
[agents.custom]
cmd = "/bin/true"
"#,
        )
        .unwrap();
        let limits = Policy::Balanced.derive(
            Machine {
                total: 16_000_000_000,
                available: 12_000_000_000,
                swap: 0,
                cores: 8,
            },
            Config::default().admission,
        );
        let agents = [Agent::new(
            "claude".into(),
            bare_agent("claude"),
            true,
            true,
        )];
        let table = merge(&old, limits, &agents).unwrap();
        let serialized = toml::to_string_pretty(&table).unwrap();
        assert_eq!(
            serialized,
            toml::to_string_pretty(&merge(&table, limits, &agents).unwrap()).unwrap()
        );
        let config = Config::from_toml(Some(&serialized), None).unwrap();
        assert_eq!(config.history.limited_ttl_days, 2);
        assert_eq!(config.gate.build.max_wait_s, 4);
        assert_eq!(config.agents["custom"].cmd, "/bin/true");
        assert_eq!(config.agents["claude"].cpu_weight, None);
        let mut changes = Vec::new();
        changed_keys(&old, &table, "", &mut changes);
        assert!(changes
            .iter()
            .any(|key| key.starts_with("agents.claude.cpu_weight")));
    }

    #[test]
    fn invalid_advanced_settings_are_rejected() {
        for (field, value) in [
            (Field::MemoryReserve, "0"),
            (Field::MemoryMax, "1KiB"),
            (Field::CpuMax, "0%"),
            (Field::CpuWeight, "10001"),
            (Field::Priority, "normal"),
        ] {
            assert!(field.apply(&mut bare_agent("custom"), value).is_err());
        }
    }
}
