use clap::ValueEnum;
use vivarium_core::{config::AdmissionConfig, HostMemory};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Policy {
    Conservative,
    Balanced,
    Performance,
}

impl Policy {
    pub(super) const ALL: [Self; 3] = [Self::Conservative, Self::Balanced, Self::Performance];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Conservative => "Conservative",
            Self::Balanced => "Balanced",
            Self::Performance => "Performance",
        }
    }

    pub(super) fn derive(self, machine: Machine, admission: AdmissionConfig) -> Limits {
        let (percent, hard_limit_factor, tokens): (u32, _, _) = match self {
            Self::Conservative => (25, 1.5, machine.cores / 4),
            Self::Balanced => (15, 2.0, machine.cores / 2),
            Self::Performance => (10, 2.5, machine.cores.saturating_sub(1)),
        };
        let headroom = f64::from(percent) / 100.0;
        let static_reserve = (u128::from(machine.total) * u128::from(percent)).div_ceil(100);
        let reserve = if admission.dynamic_headroom {
            static_reserve
                .max(u128::from(admission.headroom_min_mb) * u128::from(vivarium_core::config::MB))
        } else {
            static_reserve
        };
        let estimate = admission.estimate_bytes(None).max(1);
        let slots = (u128::from(machine.available).saturating_sub(reserve) / u128::from(estimate))
            .min(machine.cores.max(1) as u128) as usize;
        Limits {
            headroom,
            reserve: reserve as u64,
            max_agents: slots.max(1),
            estimated_agents: slots,
            estimate,
            hard_limit_factor,
            tokens: tokens.max(1),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Machine {
    pub total: u64,
    pub available: u64,
    pub swap: u64,
    pub cores: usize,
}

impl Machine {
    pub(super) fn new(
        memory: Option<HostMemory>,
        admission_available: Option<i128>,
        cores: usize,
    ) -> Self {
        let (total, available, swap) =
            memory.map_or((0, 0, 0), |m| (m.total, m.available, m.swap_total));
        let available = admission_available.map_or(available, |bytes| {
            available.min(u64::try_from(bytes.max(0)).unwrap_or(u64::MAX))
        });
        Self {
            total,
            available,
            swap,
            cores,
        }
    }

    pub(super) fn recommend(self, admission: AdmissionConfig) -> (Policy, &'static str) {
        use vivarium_core::MIB;
        let balanced = Policy::Balanced.derive(self, admission);
        let performance = Policy::Performance.derive(self, admission);
        if self.total == 0
            || self.cores < 4
            || balanced.estimated_agents < 2
            || (self.swap == 0 && self.total <= 8192 * MIB)
        {
            (
                Policy::Conservative,
                "Limited available RAM, CPU capacity, or swap on a small host.",
            )
        } else if self.total >= 32 * 1024 * MIB
            && self.cores >= 16
            && performance.estimated_agents >= 8
            && (self.swap > 0 || balanced.estimated_agents >= 12)
        {
            (
                Policy::Performance,
                "Available RAM and CPU can sustain several agents and builds.",
            )
        } else {
            (
                Policy::Balanced,
                "Available RAM and CPU allow parallel work with room for the host.",
            )
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub headroom: f64,
    pub reserve: u64,
    pub max_agents: usize,
    pub estimated_agents: usize,
    pub estimate: u64,
    pub hard_limit_factor: f64,
    pub tokens: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use vivarium_core::MIB;

    #[test]
    fn derives_limits_and_recommendations_from_machine_capacity() {
        let admission = AdmissionConfig::default();
        for (ram, available, swap, cores, expected, slots, tokens) in [
            (8, 6, 0, 4, Policy::Conservative, 2, 1),
            (16, 12, 2, 16, Policy::Balanced, 6, 8),
            (64, 54, 0, 32, Policy::Performance, 32, 31),
            (64, 1, 4, 32, Policy::Conservative, 1, 8),
            (64, 60, 4, 1, Policy::Conservative, 1, 1),
        ] {
            let machine = Machine {
                total: ram * 1024 * MIB,
                available: available * 1024 * MIB,
                swap: swap * 1024 * MIB,
                cores,
            };
            let (policy, _) = machine.recommend(admission);
            assert_eq!(policy, expected);
            let limits = policy.derive(machine, admission);
            assert_eq!(limits.max_agents, slots);
            assert_eq!(limits.tokens, tokens);
            if available == 1 {
                assert_eq!(limits.estimated_agents, 0);
            }
        }
    }

    #[test]
    fn caps_available_memory_and_uses_the_configured_estimate() {
        let machine = Machine::new(
            Some(HostMemory {
                total: 16_000_000_000,
                available: 12_000_000_000,
                swap_total: 0,
                swap_free: 0,
            }),
            Some(7_000_000_000),
            16,
        );
        let admission = AdmissionConfig {
            default_estimate_mb: 2000,
            ..Default::default()
        };
        let limits = Policy::Balanced.derive(machine, admission);
        assert_eq!(limits.reserve, 2_400_000_000);
        assert_eq!(limits.max_agents, 2);
    }
}
