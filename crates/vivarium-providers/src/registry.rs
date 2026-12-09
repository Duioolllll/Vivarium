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

use crate::{
    AiderAdapter, ClaudeAdapter, CodexAdapter, CopilotAdapter, CursorAdapter, GeminiAdapter,
    GenericAdapter, OpencodeAdapter, ProviderAdapter, QwenAdapter,
};

/// Every adapter id this crate ships, in a stable order.
pub const IDS: [&str; 9] = [
    GenericAdapter::ID,
    CodexAdapter::ID,
    OpencodeAdapter::ID,
    ClaudeAdapter::ID,
    GeminiAdapter::ID,
    CopilotAdapter::ID,
    QwenAdapter::ID,
    CursorAdapter::ID,
    AiderAdapter::ID,
];

/// The adapter registered under `id`, if any.
pub fn by_id(id: &str) -> Option<Box<dyn ProviderAdapter>> {
    match id {
        GenericAdapter::ID => Some(Box::new(GenericAdapter::new())),
        CodexAdapter::ID => Some(Box::new(CodexAdapter::new())),
        OpencodeAdapter::ID => Some(Box::new(OpencodeAdapter::new())),
        ClaudeAdapter::ID => Some(Box::new(ClaudeAdapter::new())),
        GeminiAdapter::ID => Some(Box::new(GeminiAdapter::new())),
        CopilotAdapter::ID => Some(Box::new(CopilotAdapter::new())),
        QwenAdapter::ID => Some(Box::new(QwenAdapter::new())),
        CursorAdapter::ID => Some(Box::new(CursorAdapter::new())),
        AiderAdapter::ID => Some(Box::new(AiderAdapter::new())),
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
        assert_eq!(
            IDS,
            [
                "generic", "codex", "opencode", "claude", "gemini", "copilot", "qwen", "cursor",
                "aider"
            ]
        );
        for id in IDS {
            let adapter = by_id(id).unwrap_or_else(|| panic!("{id} must resolve"));
            assert_eq!(adapter.id(), id);
            assert!(is_known(id));
        }
        for id in [
            "gh-copilot",
            "cursor-agent",
            "",
            "Codex",
            "generic ",
            "Claude",
        ] {
            assert!(by_id(id).is_none(), "{id:?}");
            assert!(!is_known(id), "{id:?}");
        }
    }

    #[test]
    fn registry_adapters_build_plain_v01_argv() {
        // Registry shapes are the no-hook v0.1 shapes: bare cmd argv.
        // Opt-in builder flags (aider/copilot/claude) are off here.
        let cwd = std::path::PathBuf::from("/tmp/work");
        for (id, program) in [
            ("generic", "mycli"),
            ("codex", "codex"),
            ("opencode", "opencode"),
            ("claude", "claude"),
            ("gemini", "gemini"),
            ("copilot", "copilot"),
            ("qwen", "qwen"),
            ("cursor", "cursor-agent"),
            ("aider", "aider"),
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

    #[test]
    fn registry_adapters_claim_no_unverified_l2_as_supported() {
        // P-3/D85 capability-table guard: with a (synthetic) Linux
        // executable found, no shipped adapter may claim any L2 item
        // `supported` — none has an in-repo verification run. The
        // generic adapter reports L2 `unsupported` by construction.
        let found = crate::Detection {
            executable: Some(std::path::PathBuf::from("/home/user/bin/cli")),
            version: Some("1.0.0".into()),
        };
        for id in IDS {
            let adapter = by_id(id).unwrap();
            let set = adapter.capabilities(&found);
            for key in crate::CapabilityKey::ALL {
                if key.is_l2() && id != crate::GenericAdapter::ID {
                    assert_ne!(
                        set.get(key),
                        crate::Capability::Supported,
                        "{id} claims {} supported without a repo test",
                        key.as_str()
                    );
                }
            }
        }
    }
}
