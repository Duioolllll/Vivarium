//! Admission input snapshot types and conversions.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{HostMemory, Metric, PlatformError, Psi};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryControl {
    Max,
    High,
}

impl MemoryControl {
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Max => "memory.max",
            Self::High => "memory.high",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CgroupMemoryLimit {
    pub path: PathBuf,
    pub control: MemoryControl,
    pub limit_bytes: u64,
    pub current_bytes: u64,
}

impl CgroupMemoryLimit {
    pub fn remaining_bytes(&self) -> i128 {
        i128::from(self.limit_bytes) - i128::from(self.current_bytes)
    }
}

/// Platform-neutral view of one admission domain (PLATFORM_BACKEND §3).
///
/// `domain` is opaque (on Linux, the absolute cgroup path as a string).
/// `limit_bytes: None` means the domain is unbounded (the host domain).
/// `current_bytes`/`a_bytes` are `Unavailable` when the platform cannot
/// read them; a domain with unavailable usage is *unknown* and admission
/// must fail closed for it (§2.11), never treat it as 0 or unbounded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdmissionDomainSnapshot {
    pub domain: String,
    pub control: MemoryControl,
    pub limit_bytes: Option<u64>,
    pub current_bytes: Metric<u64>,
    pub a_bytes: Metric<i128>,
}

impl AdmissionDomainSnapshot {
    pub fn from_cgroup_limit(limit: &CgroupMemoryLimit) -> Self {
        Self {
            domain: limit.path.display().to_string(),
            control: limit.control,
            limit_bytes: Some(limit.limit_bytes),
            current_bytes: Metric::Value(limit.current_bytes),
            a_bytes: Metric::Value(limit.remaining_bytes()),
        }
    }

    /// The legacy cgroup-shaped view, when this snapshot has a finite
    /// limit and a measured usage. Host/unbounded or unknown domains
    /// have no legacy form.
    pub fn to_cgroup_limit(&self) -> Option<CgroupMemoryLimit> {
        Some(CgroupMemoryLimit {
            path: PathBuf::from(&self.domain),
            control: self.control,
            limit_bytes: self.limit_bytes?,
            current_bytes: match self.current_bytes {
                Metric::Value(current) => current,
                Metric::Unavailable => return None,
            },
        })
    }

    /// True when admission cannot decide for this domain (§2.11):
    /// usage or available bytes could not be read.
    pub fn is_unknown(&self) -> bool {
        matches!(self.current_bytes, Metric::Unavailable)
            || matches!(self.a_bytes, Metric::Unavailable)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum MemoryBound {
    MemAvailable,
    MemTotal,
    Cgroup(CgroupMemoryLimit),
    Unavailable,
}

impl fmt::Display for MemoryBound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MemAvailable => f.write_str("MemAvailable"),
            Self::MemTotal => f.write_str("MemTotal"),
            Self::Cgroup(limit) => {
                write!(f, "{} {}", limit.path.display(), limit.control.file_name())
            }
            Self::Unavailable => f.write_str("unavailable"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailableMemory {
    pub bytes: i128,
    pub bound: MemoryBound,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TotalMemory {
    pub bytes: u64,
    pub bound: MemoryBound,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionBounds {
    pub available: AvailableMemory,
    pub total: TotalMemory,
    pub cgroup_fallback_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AdmissionSample {
    pub(super) host: Option<HostMemory>,
    pub(super) cgroup_limits: Vec<CgroupMemoryLimit>,
    pub cgroup_fallback_reason: Option<String>,
    pub memory_psi: Metric<Psi>,
    /// A snapshot domain reported unavailable usage: fail closed (§2.11).
    pub(super) domain_metrics_unavailable: bool,
}

impl AdmissionSample {
    pub const UNAVAILABLE: Self = Self {
        host: None,
        cgroup_limits: Vec::new(),
        cgroup_fallback_reason: None,
        memory_psi: Metric::Unavailable,
        domain_metrics_unavailable: false,
    };

    pub fn from_cgroup(
        host: HostMemory,
        limits: Result<Vec<CgroupMemoryLimit>, PlatformError>,
    ) -> Self {
        Self::from_domains(
            host,
            limits.map(|limits| {
                limits
                    .iter()
                    .map(AdmissionDomainSnapshot::from_cgroup_limit)
                    .collect()
            }),
        )
    }

    /// Build a sample from platform-neutral domain snapshots. A domain
    /// whose usage is unavailable marks the whole sample fail-closed
    /// (`domain_metrics_unavailable`); finite measured domains still
    /// contribute their legacy bounds.
    pub fn from_domains(
        host: HostMemory,
        domains: Result<Vec<AdmissionDomainSnapshot>, PlatformError>,
    ) -> Self {
        let mut sample = Self::from(host);
        match domains {
            Ok(domains) => {
                if domains.iter().any(AdmissionDomainSnapshot::is_unknown) {
                    sample.domain_metrics_unavailable = true;
                    sample.cgroup_fallback_reason = Some("domain_metrics_unavailable".to_owned());
                }
                sample.cgroup_limits = domains
                    .iter()
                    .filter_map(|domain| domain.to_cgroup_limit())
                    .collect();
            }
            Err(error) => sample.cgroup_fallback_reason = Some(error.to_string()),
        }
        sample
    }

    /// True when a domain snapshot was unavailable and admission must
    /// fail closed (§2.11 "usage-unavailable domain refuses admission").
    pub fn domain_metrics_unavailable(&self) -> bool {
        self.domain_metrics_unavailable
    }

    /// Smallest total memory limit before headroom, for sizing history estimates.
    pub fn total_limit_bytes(&self) -> u64 {
        let host = self.host.map_or(0, |host| host.total);
        self.cgroup_limits
            .iter()
            .map(|limit| limit.limit_bytes)
            .fold(host, u64::min)
    }

    /// Smallest available memory measurement before headroom, for setup recommendations.
    pub fn min_available_bytes(&self) -> i128 {
        let host = self.host.map_or(0, |host| i128::from(host.available));
        self.cgroup_limits
            .iter()
            .map(CgroupMemoryLimit::remaining_bytes)
            .fold(host, i128::min)
    }
}

impl From<HostMemory> for AdmissionSample {
    fn from(host: HostMemory) -> Self {
        Self {
            host: Some(host),
            ..Self::UNAVAILABLE
        }
    }
}
