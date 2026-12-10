//! Per-repository command signatures and resource estimates.

use crate::{admission::scale_bytes, config::HistoryConfig, MemoryEvents, Metric};
use serde::{Deserialize, Serialize};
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryIdentity {
    pub path: PathBuf,
    pub size: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SampleOutcome {
    Clean,
    Limited,
    Evicted,
    OomKilled,
    #[default]
    #[serde(other)]
    Unknown,
}

impl SampleOutcome {
    pub fn classify(
        scoped: bool,
        evicted: bool,
        normal_exit: bool,
        start: Option<MemoryEvents>,
        end: Option<MemoryEvents>,
        peak: Option<u64>,
    ) -> Self {
        if evicted {
            return Self::Evicted;
        }
        if !scoped {
            return Self::Unknown;
        }
        let delta = start.zip(end);
        if delta.is_some_and(|(start, end)| {
            end.oom_kill > start.oom_kill || end.oom_group_kill > start.oom_group_kill
        }) {
            return Self::OomKilled;
        }
        let limit = end
            .and_then(|events| events.memory_max)
            .or_else(|| start.and_then(|events| events.memory_max));
        if peak.zip(limit).is_some_and(|(peak, limit)| peak >= limit) {
            return Self::Limited;
        }
        if let Some((start, end)) = delta {
            if end.max > start.max || end.oom > start.oom {
                return Self::Limited;
            }
            if normal_exit
                && end.max == start.max
                && end.oom == start.oom
                && end.oom_kill == start.oom_kill
                && end.oom_group_kill == start.oom_group_kill
            {
                return Self::Clean;
            }
        }
        Self::Unknown
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Limited => "limited",
            Self::Evicted => "evicted",
            Self::OomKilled => "oom_killed",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_str_or_unknown(value: &str) -> Self {
        match value {
            "clean" => Self::Clean,
            "limited" => Self::Limited,
            "evicted" => Self::Evicted,
            "oom_killed" => Self::OomKilled,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BoundSample {
    pub outcome: SampleOutcome,
    pub peak: Option<u64>,
    pub memory_limit: Option<u64>,
    pub manual_max: Option<u64>,
    pub finished_at: i64,
    pub later_launches: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryBound {
    pub bytes: u64,
    pub cap: u64,
    pub capped: bool,
}

/// Samples are supplied in launch order for one signature and binary.
pub fn active_bound(
    samples: impl IntoIterator<Item = BoundSample>,
    config: HistoryConfig,
    now: i64,
    admission_total: u64,
    manual_max: Option<u64>,
) -> Option<MemoryBound> {
    let cap = scale_bytes(admission_total, config.bound_cap_fraction)
        .0
        .min(manual_max.unwrap_or(u64::MAX));
    let mut bound = None::<MemoryBound>;
    let mut clean_runs = 0;
    let mut clean_peak = 0;
    for sample in samples {
        // A limited or OOM-killed run gives only a lower bound on its true
        // memory demand. Use the configured limit to grow the next estimate.
        if matches!(
            sample.outcome,
            SampleOutcome::Limited | SampleOutcome::OomKilled
        ) {
            clean_runs = 0;
            clean_peak = 0;
            if sample.later_launches >= config.limited_ttl_runs
                || now.saturating_sub(sample.finished_at).max(0) as u64
                    >= config.limited_ttl_days.saturating_mul(86_400)
            {
                continue;
            }
            if let Some(limit) = sample.memory_limit {
                let cap = cap.min(sample.manual_max.unwrap_or(u64::MAX));
                let (whole, fractional) = scale_bytes(limit, config.limited_growth);
                let growth = whole.saturating_add(u64::from(fractional));
                bound = Some(MemoryBound {
                    bytes: growth.min(cap),
                    cap,
                    capped: growth >= cap,
                });
            }
            continue;
        }
        if let Some(current) = &mut bound {
            let lower_peak = sample.peak.filter(|&peak| peak < current.bytes);
            if let (SampleOutcome::Clean, Some(peak)) = (sample.outcome, lower_peak) {
                clean_runs += 1;
                clean_peak = clean_peak.max(peak);
                if clean_runs >= config.relax_clean_runs {
                    bound = None;
                } else {
                    current.bytes =
                        clean_peak.max(scale_bytes(current.bytes, config.relax_factor).0);
                    current.capped = false;
                }
            } else {
                clean_runs = 0;
            }
        }
    }
    bound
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
pub fn quantile(samples: &[u64], p: f64) -> Option<u64> {
    if samples.is_empty() || !(p > 0.0 && p <= 1.0) {
        return None;
    }
    let mut sorted = samples.to_vec();
    let (whole, fractional) = scale_bytes(sorted.len() as u64, p);
    let index = (whole + u64::from(fractional)) as usize - 1;
    let (_, sample, _) = sorted.select_nth_unstable(index);
    Some(*sample)
}

/// FNV-1a 64-bit offset basis: the hash of empty input.
pub const FNV1A64_INIT: u64 = 0xcbf2_9ce4_8422_2325;

/// One FNV-1a 64-bit step sequence over `data` starting from hash `h`.
/// The single implementation behind every consumer (binary fingerprint,
/// mock-agent checksums); persisted hash values depend on these constants
/// staying exactly the FNV-1a basis/prime.
pub fn fnv1a64_update(mut h: u64, data: &[u8]) -> u64 {
    for &b in data {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// FNV-1a 64-bit hash of `data` (see [`fnv1a64_update`]).
pub fn fnv1a64(data: &[u8]) -> u64 {
    fnv1a64_update(FNV1A64_INIT, data)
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
    fn classifies_memory_outcomes_from_launch_deltas_and_exit_evidence() {
        use SampleOutcome::*;
        let start = MemoryEvents {
            max: 2,
            oom: 3,
            oom_kill: 4,
            oom_group_kill: 1,
            memory_max: Some(100),
        };
        for (scoped, evicted, normal, end, peak, expected) in [
            (true, false, true, Some(start), Some(99), Clean),
            (true, false, true, Some(start), Some(100), Limited),
            (
                true,
                false,
                true,
                Some(MemoryEvents { max: 3, ..start }),
                Some(50),
                Limited,
            ),
            (
                true,
                false,
                false,
                Some(MemoryEvents { oom: 4, ..start }),
                None,
                Limited,
            ),
            (
                true,
                false,
                false,
                Some(MemoryEvents {
                    max: 3,
                    oom_kill: 5,
                    ..start
                }),
                Some(100),
                OomKilled,
            ),
            (
                true,
                false,
                true,
                Some(MemoryEvents {
                    oom_group_kill: 2,
                    ..start
                }),
                None,
                OomKilled,
            ),
            (
                true,
                true,
                false,
                Some(MemoryEvents {
                    max: 3,
                    oom_kill: 5,
                    oom_group_kill: 2,
                    ..start
                }),
                Some(100),
                Evicted,
            ),
            (true, false, true, None, Some(99), Unknown),
            (true, false, false, Some(start), Some(99), Unknown),
            (
                true,
                false,
                true,
                Some(MemoryEvents { max: 0, ..start }),
                Some(99),
                Unknown,
            ),
            (false, true, false, None, None, Evicted),
        ] {
            assert_eq!(
                SampleOutcome::classify(scoped, evicted, normal, Some(start), end, peak),
                expected
            );
        }
        assert_eq!(
            SampleOutcome::classify(true, false, true, None, Some(start), None),
            Unknown
        );
    }

    fn bound_sample(outcome: SampleOutcome, peak: Option<u64>) -> BoundSample {
        BoundSample {
            outcome,
            peak,
            memory_limit: Some(1_000),
            manual_max: None,
            finished_at: 100,
            later_launches: 0,
        }
    }

    #[test]
    fn limited_bound_grows_caps_and_expires_at_either_boundary() {
        let policy = HistoryConfig::default();
        let limited = bound_sample(SampleOutcome::Limited, Some(800));
        let end_of_ttl = 100 + 7 * 86_400;

        let evaluate = |sample, now, total, max| active_bound([sample], policy, now, total, max);
        assert_eq!(
            evaluate(limited, end_of_ttl - 1, 10_000, None)
                .unwrap()
                .bytes,
            1250
        );
        assert!(evaluate(limited, end_of_ttl, 10_000, None).is_none());

        assert!(evaluate(
            BoundSample {
                later_launches: 4,
                ..limited
            },
            100,
            10_000,
            None
        )
        .is_some());
        assert!(evaluate(
            BoundSample {
                later_launches: 5,
                ..limited
            },
            100,
            10_000,
            None
        )
        .is_none());
        for (sample, total, max, expected) in [
            (limited, 2200, None, 1100),
            (limited, 10000, Some(1050), 1050),
            (
                BoundSample {
                    manual_max: Some(1000),
                    ..limited
                },
                10000,
                None,
                1000,
            ),
        ] {
            let bound = evaluate(sample, 100, total, max).unwrap();
            assert_eq!(
                bound,
                MemoryBound {
                    bytes: expected,
                    cap: expected,
                    capped: true
                }
            );
        }
    }

    #[test]
    fn only_consecutive_clean_runs_below_bound_relax_and_drop_it() {
        use SampleOutcome::*;
        let policy = HistoryConfig::default();
        let limited = bound_sample(Limited, Some(999));
        let high = bound_sample(Clean, Some(1050));
        let low = bound_sample(Clean, Some(500));
        let near_zero = bound_sample(Unknown, Some(1));
        let evicted = bound_sample(Evicted, Some(1));
        let evaluate = |samples| active_bound(samples, policy, 100, 10_000, None);
        assert_eq!(evaluate(vec![limited, high]).unwrap().bytes, 1050);
        assert_eq!(evaluate(vec![limited, high, low]).unwrap().bytes, 1050);
        assert!(evaluate(vec![limited, high, low, low]).is_none());
        assert_eq!(
            evaluate(vec![limited, near_zero, evicted]).unwrap().bytes,
            1250
        );
        assert_eq!(evaluate(vec![limited, low, high, low]).unwrap().bytes, 800);
        assert!(evaluate(vec![near_zero, evicted]).is_none());
        assert!(evaluate(vec![limited, low, near_zero, low, low]).is_some());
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

    #[test]
    fn fnv1a64_known_vectors() {
        // Standard FNV-1a 64 vectors; these also pin the exact values the
        // persisted DB hashes (params/fingerprint) were computed with.
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
        assert_eq!(
            fnv1a64_update(fnv1a64(b"foo"), b"bar"),
            fnv1a64(b"foobar")
        );
        assert_eq!(fnv1a64_update(FNV1A64_INIT, b"a"), fnv1a64(b"a"));
    }
}
