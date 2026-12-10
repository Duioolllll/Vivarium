//! `PlacementProber` for Linux (delegates to `placement::`).

use super::placement;
use super::{
    apply_limits_pinned, domain_abs, is_placement_changed, pinned_domain, Diagnostic, DomainLimits,
    LinuxBackend, PlacementContext, PlacementKind, PlacementPlan, PlacementProber,
    PreparedPlacement,
};

impl PlacementProber for LinuxBackend {
    fn probe(&self, ctx: &PlacementContext) -> Result<PlacementPlan, Vec<Diagnostic>> {
        // SP-5 port (§2.1 selection + §2.6 checks + §2.12 fingerprint),
        // read-only. Both policy inputs come from the caller-loaded
        // trusted global config (`placement.allow_parent_limit_escape`,
        // `placement.delegated_roots`; D61/D63) via the context.
        let mut plan = placement::probe_with_source(
            &placement::ProbeSource::real(),
            ctx.pid,
            ctx.requested,
            ctx.tracks_pid,
            ctx.allow_parent_limit_escape,
            &ctx.delegated_roots,
        )?;
        plan.accepts_vivarium_kill = ctx.accepts_vivarium_kill;
        plan.accepts_scope_termination = ctx.accepts_scope_termination;
        plan.probe_pid = ctx.pid;
        plan.probe_requested = ctx.requested;
        plan.probe_tracks_pid = ctx.tracks_pid;
        plan.probe_allow_parent_limit_escape = ctx.allow_parent_limit_escape;
        plan.probe_delegated_roots = ctx.delegated_roots.clone();
        Ok(plan)
    }

    fn prepare(
        &self,
        plan: &PlacementPlan,
        limits: &DomainLimits,
    ) -> Result<PreparedPlacement, Vec<Diagnostic>> {
        let diag = |code: &str| {
            vec![Diagnostic {
                code: code.to_owned(),
            }]
        };
        // §2.11/D77: a Nested leaf may carry memory.max only with the
        // harness's full termination consent, whatever its OOMPolicy
        // (the previous stop-risk-only gate let OOMPolicy=continue or
        // unset slip through without consent).
        if plan.kind == PlacementKind::Nested && limits.memory_max_bytes.is_some() {
            let caps = vivarium_core::runtime_model::HarnessCapabilities {
                accepts_vivarium_kill: plan.accepts_vivarium_kill,
                accepts_scope_termination: plan.accepts_scope_termination,
                ..vivarium_core::runtime_model::HarnessCapabilities::default()
            };
            if let Err(diagnostic) = caps.check_nested_memory_max() {
                let code = diagnostic.code().to_owned();
                return Err(diag(&code));
            }
        }
        // Adopt is observe-only (§2.1): prepare must never write
        // limits onto an already-running adopted workload's domain.
        if plan.kind == PlacementKind::Adopt {
            return Err(diag("adopt_prepare_refused"));
        }
        if plan.kind == PlacementKind::Nested {
            // Nested prepare (creating `<host>/vivarium/workload` inside
            // a harness cgroup) is a later daemon-wiring task; this
            // stage ships the read-only probe only, so no product code
            // writes to a real cgroup here yet.
            return Err(diag("nested_prepare_not_implemented"));
        }
        // §2.12/D80: re-probe and diff the fingerprint before writing
        // anything; a changed ancestor limit (or chain) since probe
        // time refuses placement_changed:<field> instead of silently
        // applying limits under a stale plan.
        if let Some(fingerprint) = &plan.fingerprint {
            let now = placement::fingerprint_now(
                &placement::ProbeSource::real(),
                plan.probe_pid,
                &plan.probe_delegated_roots,
                plan.probe_allow_parent_limit_escape,
            )?;
            if let Some(field) = fingerprint.diff(&now).first() {
                return Err(diag(&format!("placement_changed:{}", field.as_str())));
            }
        }
        let domain = plan
            .accounting_domain
            .clone()
            .or_else(|| plan.control_boundary.clone())
            .ok_or_else(|| diag("no_domain"))?;
        // Pin-verify the domain even for default limits: a stale plan
        // naming a nonexistent/replaced domain must not return Ok.
        {
            let abs = domain_abs(&domain).map_err(|_| diag("invalid_domain"))?;
            let dir = pinned_domain(&abs).map_err(|err| {
                if is_placement_changed(&err) {
                    diag("placement_changed:inode")
                } else {
                    diag("invalid_domain")
                }
            })?;
            dir.verify_unchanged(&abs).map_err(|err| {
                if is_placement_changed(&err) {
                    diag("placement_changed:inode")
                } else {
                    diag("invalid_domain")
                }
            })?;
        }
        if *limits != DomainLimits::default() {
            // Write + read-back on the dirfd-pinned domain (D80): a
            // directory replaced after the open refuses with
            // `placement_changed:inode` instead of writing limits into
            // the replacement.
            let abs = domain_abs(&domain).map_err(|_| diag("invalid_domain"))?;
            let dir = pinned_domain(&abs).map_err(|err| {
                if is_placement_changed(&err) {
                    diag("placement_changed:inode")
                } else {
                    diag("invalid_domain")
                }
            })?;
            apply_limits_pinned(&dir, &abs, limits).map_err(|err| {
                if is_placement_changed(&err) {
                    diag("placement_changed:inode")
                } else {
                    vec![Diagnostic {
                        code: format!("apply_limits_failed:{err}"),
                    }]
                }
            })?;
        }
        Ok(PreparedPlacement {
            control_boundary: plan
                .control_boundary
                .clone()
                .unwrap_or_else(|| domain.clone()),
            domain,
        })
    }
}
