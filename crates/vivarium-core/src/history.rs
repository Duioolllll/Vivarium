//! Per-repository command signatures and resource estimates.

use crate::{admission::scale_bytes, Metric};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommandSignature {
    pub repo: PathBuf,
    pub argv: Vec<String>,
}

impl CommandSignature {
    /// Callers supply the canonical repo root and parsed argv. Preserve argument
    /// boundaries, spelling, and order. Normalize redundant path separators and
    /// interior "." in the executable and repo path without resolving symlinks.
    pub fn new(repo: impl AsRef<Path>, argv: &[String]) -> Self {
        Self {
            repo: normalize_path(repo.as_ref()),
            argv: normalize_command(argv),
        }
    }
}

pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    path.components().collect()
}

pub(crate) fn normalize_command(argv: &[String]) -> Vec<String> {
    let mut argv = argv.to_vec();
    if let Some(program) = argv.first_mut() {
        *program = normalize_path(Path::new(program))
            .to_string_lossy()
            .into_owned();
    }
    argv
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Estimate {
    pub memory_bytes: u64,
    pub cpu_time_usec: Metric<u64>,
}

#[derive(Debug, Default)]
pub struct History {
    commands: BTreeMap<CommandSignature, Samples>,
}

#[derive(Debug, Default)]
struct Samples {
    memory_bytes: Vec<u64>,
    cpu_time_usec: Vec<u64>,
}

impl History {
    /// Record a completed sample. Missing metrics do not contribute to quantiles.
    pub fn record(&mut self, signature: CommandSignature, memory: Metric<u64>, cpu: Metric<u64>) {
        if matches!((memory, cpu), (Metric::Unavailable, Metric::Unavailable)) {
            return;
        }
        let samples = self.commands.entry(signature).or_default();
        if let Metric::Value(bytes) = memory {
            samples.memory_bytes.push(bytes);
        }
        if let Metric::Value(usec) = cpu {
            samples.cpu_time_usec.push(usec);
        }
    }

    pub fn memory_p90(&self, signature: &CommandSignature) -> Option<u64> {
        self.memory_quantile(signature, 0.90)
    }

    /// Return the nearest-rank quantile of recorded memory samples.
    pub fn memory_quantile(&self, signature: &CommandSignature, p: f64) -> Option<u64> {
        quantile(&self.commands.get(signature)?.memory_bytes, p)
    }

    pub fn cpu_p90(&self, signature: &CommandSignature) -> Option<u64> {
        quantile(&self.commands.get(signature)?.cpu_time_usec, 0.90)
    }

    pub fn estimate(&self, signature: &CommandSignature, default_estimate_bytes: u64) -> Estimate {
        Estimate {
            memory_bytes: self.memory_p90(signature).unwrap_or(default_estimate_bytes),
            cpu_time_usec: self
                .cpu_p90(signature)
                .map_or(Metric::Unavailable, Metric::Value),
        }
    }
}

/// Nearest rank is ceil(p * n) in one-based indexing.
fn quantile(samples: &[u64], p: f64) -> Option<u64> {
    if samples.is_empty() || !(p > 0.0 && p <= 1.0) {
        return None;
    }
    let mut sorted = samples.to_vec();
    let (whole, fractional) = scale_bytes(sorted.len() as u64, p);
    let index = (whole + u64::from(fractional)) as usize - 1;
    let (_, sample, _) = sorted.select_nth_unstable(index);
    Some(*sample)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signature(repo: &str, argv: &[&str]) -> CommandSignature {
        CommandSignature::new(
            repo,
            &argv.iter().map(|arg| (*arg).into()).collect::<Vec<_>>(),
        )
    }

    #[test]
    fn uses_nearest_rank_for_each_available_metric() {
        let key = signature("/repo", &["cargo", "test"]);
        let mut history = History::default();
        for value in (1..=10).rev() {
            let cpu = if value == 10 {
                Metric::Unavailable
            } else {
                Metric::Value(value * 100)
            };
            history.record(key.clone(), Metric::Value(value), cpu);
        }
        assert_eq!(history.memory_p90(&key), Some(9));
        assert_eq!(history.cpu_p90(&key), Some(900));
        history.record(key.clone(), Metric::Unavailable, Metric::Value(1000));
        assert_eq!(history.cpu_p90(&key), Some(900));
    }

    #[test]
    fn missing_history_keeps_missing_cpu_and_uses_memory_default() {
        let a = signature("/repo", &["cargo", "test"]);
        let b = signature("/other", &["cargo", "test"]);
        let mut history = History::default();
        history.record(a.clone(), Metric::Unavailable, Metric::Value(11));
        assert_eq!(history.estimate(&a, 500).memory_bytes, 500);
        assert_eq!(
            history.estimate(&b, 500),
            Estimate {
                memory_bytes: 500,
                cpu_time_usec: Metric::Unavailable
            }
        );
    }

    #[test]
    fn normalizes_paths_without_merging_different_commands() {
        let first = signature("/work//./repo", &["/usr//bin/./git", "status"]);
        assert_eq!(first, signature("/work/repo/", &["/usr/bin/git", "status"]));
        assert_ne!(first, signature("/work/repo", &["git", "status"]));
        assert_ne!(
            signature("/repo", &["tool", "a b"]),
            signature("/repo", &["tool", "a", "b"])
        );
    }
}
