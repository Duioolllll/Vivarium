//! Adapter lookup by id — the only place provider names map to adapters.
//!
//! Callers (daemon rewiring, `provider.list`/`provider.detect`) select an
//! adapter by the string id from config (`adapter = "..."`, ARCHITECTURE
//! §6) and never branch on provider names themselves. Unknown ids return
//! `None`; falling back to `generic` is a config-layer decision
//! (ARCHITECTURE §6: "모르면 generic"), not something this lookup hides.
//!
//! Note the registry's codex adapter is the plain shape: reproducing the
//! v0.1 `hooks = "codex-notify"` injection needs the CLI path and agent id
//! from the launch context, so the rewiring constructs
//! [`crate::codex::CodexAdapter::with_notify`] directly in that case.

use crate::{CodexAdapter, GenericAdapter, OpencodeAdapter, ProviderAdapter};

/// Every adapter id this crate ships, in a stable order.
pub const IDS: [&str; 3] = [GenericAdapter::ID, CodexAdapter::ID, OpencodeAdapter::ID];

/// The adapter registered under `id`, if any.
pub fn by_id(id: &str) -> Option<Box<dyn ProviderAdapter>> {
    match id {
        GenericAdapter::ID => Some(Box::new(GenericAdapter::new())),
        CodexAdapter::ID => Some(Box::new(CodexAdapter::new())),
        OpencodeAdapter::ID => Some(Box::new(OpencodeAdapter::new())),
        _ => None,
    }
}

/// True when `id` names a shipped adapter.
pub fn is_known(id: &str) -> bool {
    IDS.contains(&id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_resolves_shipped_ids_and_rejects_others() {
        assert_eq!(IDS, ["generic", "codex", "opencode"]);
        for id in IDS {
            let adapter = by_id(id).unwrap_or_else(|| panic!("{id} must resolve"));
            assert_eq!(adapter.id(), id);
            assert!(is_known(id));
        }
        for id in ["claude", "gemini", "copilot", "", "Codex", "generic "] {
            assert!(by_id(id).is_none(), "{id:?}");
            assert!(!is_known(id), "{id:?}");
        }
    }

    #[test]
    fn registry_adapters_build_plain_v01_argv() {
        // Registry shapes are the no-hook v0.1 shapes: bare cmd argv.
        let cwd = std::path::PathBuf::from("/tmp/work");
        for (id, program) in [
            ("generic", "mycli"),
            ("codex", "codex"),
            ("opencode", "opencode"),
        ] {
            let adapter = by_id(id).unwrap();
            let plan = adapter
                .build(&crate::LaunchRequest {
                    program: program.to_owned(),
                    args: Vec::new(),
                    cwd: cwd.clone(),
                    mode: vivarium_core::runtime_model::IoMode::Stdio,
                    session_id: None,
                })
                .unwrap();
            assert_eq!(plan.argv, vec![program], "{id}");
        }
    }
}
