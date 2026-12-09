//! Inventory of every provider-specific behaviour in v0.1 (task P1-C §1).
//!
//! This module is documentation only: it records what v0.1 does today, with
//! file:line citations at `feat/v0.2` HEAD `c44d38f`, so the PM can plan
//! the rewiring of the daemon/CLI onto [`crate::ProviderAdapter`]. Line
//! numbers are the ones the P1-C adapters were golden-tested against.
//!
//! ## The short version
//!
//! v0.1 has exactly **one** provider branch in production code: Codex's
//! `codex-notify` hook. Everything else is provider-agnostic (a single
//! `cmd` string exec'd in a tmux pane) or test fixtures. Claude, Gemini
//! and OpenCode appear in production code only as names in the init tool
//! list. There is no `--version` probing of any provider CLI anywhere in
//! v0.1 production code (the only `--version` run is git's, for doctor:
//! `vivarium-cli/src/linux.rs:185`).
//!
//! ## Launch argv (the only place behaviour differs)
//!
//! | # | Location | Behaviour |
//! |---|---|---|
//! | 1 | `vivarium-daemon/src/integration.rs:143-160` (`prepare_command`) | `argv = [provider.cmd]` — the configured `cmd` string verbatim as argv[0]. **v0.1 never shell-splits `cmd`** (no `shell_words`/`shlex` use on this path; the `shlex` in `vivarium-cli/src/config_cmd.rs:179` parses an env var for `vivarium config`, unrelated). A multi-word `cmd` therefore fails to exec in v0.1. |
//! | 2 | `integration.rs:154-158` | If `provider.hooks == Some("codex-notify")`, append `["-c", setting]` where setting comes from #3. Any other `hooks` value is ignored here. |
//! | 3 | `integration.rs:270-307` (`codex_notify`) | Writes `<worktree>/.vivarium/codex-notify-<agent>.toml` containing `notify = ["<vivarium-cli>", "event", "--agent", "<agent-id>", "codex-notify"]`: dir created 0700-ish via `create_dir_all`, a symlinked `.vivarium` is rejected (277-279), stale `.tmp` removed, temp written `create_new` mode 0600 (296-300), renamed into place (302). Returns `notify=[...]` (TOML `Value::Array` display, 305-306) for the `-c` pair. Comment at 303-304: Codex ignores `notify` in the project config layer, hence the explicit `-c`. |
//! | 4 | `vivarium-sys/src/tmux.rs:409-439` (pane entrypoint) | `Command::new(argv[0]).args(argv[1..]).current_dir(worktree)`, stdin/stdout/stderr inherited, `PATH` replaced by shim-prefixed path (417), `DBUS_SESSION_BUS_ADDRESS` passed through only if set in the daemon env, else removed (421-425). All other env vars are inherited from the daemon process unchanged. |
//! | 5 | `vivarium-sys/src/platform.rs:246-248` | Empty argv[0] is an error (`empty workload command`) before anything else. |
//! | 6 | `vivarium-daemon/src/engine/work.rs:1888-1892` (`launch`) | Calls `prepare_command`, then the platform launches with `cwd = worktree`. No other argv/env/cwd shaping exists per provider. |
//!
//! ## Config: where provider names/values live
//!
//! | # | Location | Behaviour |
//! |---|---|---|
//! | 7 | `vivarium-core/src/config.rs:76-87` (`Config::default`) | The only pre-seeded agent is `codex` with `cmd = "codex"` and `hooks = Some("codex-notify")`. There are no default claude/gemini/opencode agents. |
//! | 8 | `config.rs:287-297` (`AgentConfig`, `deny_unknown_fields`) | Fields today: `cmd`, `hooks`, `memory_reserve_mb`, `memory_max_mb`, `cpu_weight`, `cpu_max`, `priority`. No `adapter`/`args`/`mode` keys exist yet (ARCHITECTURE §6 adds them; that is task A's config work). |
//! | 9 | `config.rs:771-773, 788` (`validate_repo_keys`) | Trust boundary (D30): a repo config may not define new agents, and `agents.*.cmd`/`hooks` (also `priority`, `cpu_weight`) are global-config-only. Registration of any CLI therefore comes from trusted global config only — the generic adapter inherits this unchanged. |
//! | 10 | `config.rs:689-693` (`validate`) | Every agent's `cmd` must be non-empty after trim. |
//! | 11 | `vivarium-cli/src/config_cmd.rs:246` (test) | Rendering of the effective config prints `hooks = "codex-notify" # default` — a consequence of #7, not separate behaviour. |
//!
//! ## Events: the codex-notify round trip
//!
//! | # | Location | Behaviour |
//! |---|---|---|
//! | 12 | `vivarium-cli/src/main.rs:251-271` (`Action::Event`) | `vivarium event --kind codex-notify`: payload argument required (else error), parsed as JSON (else error), `payload["type"]` read (missing/non-string ⇒ silent exit 0), only `"agent-turn-complete"` is forwarded as RPC `event {id, kind: "agent-turn-complete"}`; any other type exits 0 silently. No session id is extracted. |
//! | 13 | `vivarium-daemon/src/engine.rs:1309-1325` (`hook`) | Kinds `"agent-turn-complete" \| "stop" \| "idle"` ⇒ `Idle`/`agent_turn_complete`; `"waiting-input" \| "notification"` ⇒ `WaitingInput`; `"running"` ⇒ `Running`; anything else is an RPC error. Provider-agnostic once the kind arrives. |
//! | 14 | `vivarium-sys/src/worktree/exclude.rs:18-19` | Managed git exclude block hides `/.vivarium/codex-notify-*.toml` and `*.tmp` — a side effect of #3's file naming. |
//!
//! ## Stop order (provider-independent in v0.1)
//!
//! | # | Location | Behaviour |
//! |---|---|---|
//! | 15 | `vivarium-daemon/src/engine.rs:45` | `TERM_GRACE = 2s`. |
//! | 16 | `vivarium-daemon/src/engine/work.rs:1168,1177` | Stop/eviction paths call `terminate(_if)(record, TERM_GRACE)`. |
//! | 17 | `vivarium-sys/src/platform.rs:1099-1225` (`terminate_if`) | Order: SIGINT to the workload main process (1147; SIGTERM to the pane root only in the never-started edge, 1160) → settle(grace) → SIGTERM to children (1170-1171) → settle(200 ms) → up to 3 s loop of `cgroup.kill` on the workload group, falling back to SIGKILL to children (1191-1205). No in-band/protocol cancel exists for any provider. `StopPlan` (one grace value) can express SIGINT → grace → SIGTERM → cgroup.kill; the 200 ms middle settle and 3 s kill loop stay platform details. |
//!
//! ## Detection (init onboarding)
//!
//! | # | Location | Behaviour |
//! |---|---|---|
//! | 18 | `vivarium-cli/src/init/detect.rs:11-16` | `TOOLS = [claude, codex, gemini, opencode]` with display labels — the only production mention of claude/gemini/opencode names. |
//! | 19 | `detect.rs:54-64` (`executable`) | Stat-only probe: a program containing `/` is checked directly, a bare name is searched in the given PATH; counts only a regular file with any execute bit. **Never executes the candidate** (test name at 71: `detects_executables_from_path_without_running_them`). |
//! | 20 | `vivarium-cli/src/init/mod.rs:185-211` (`Draft::load`) | Candidate names = `TOOLS` ∪ agents already in the global config ∪ explicit `--agents`; `detected = executable(current.cmd)` — note it probes the configured `cmd`, and for non-default agents `bare_agent(name)` (372-382) sets `cmd = name`, `hooks = None`. |
//! | 21 | `init/mod.rs:323-326, 437-448` | Merging a selected agent preserves its existing `cmd`/`hooks` keys (codex keeps `codex-notify`); resource fields are regenerated. The interactive UI re-probes on command edit at `init/ui.rs:345`. |
//! | 22 | `vivarium-daemon/src/integration.rs:309-315` (`executable`) | Daemon-side twin of #19 against the daemon's own PATH (used for doctor-style availability checks); same stat-only rule. |
//!
//! ## Identity/signature uses of `cmd` (not launch shaping)
//!
//! | # | Location | Behaviour |
//! |---|---|---|
//! | 23 | `integration.rs:326-362` (`binary_identity_in`) | Resolves `provider.cmd` (contains `/` ⇒ relative to cwd, else PATH-first-match) to a canonical executable+mtime+size for admission history. Treats `cmd` as one executable path/name — further evidence for #1. |
//! | 24 | `vivarium-daemon/src/engine.rs:372-378` (`agent_signatures`) | History signature is over the raw `cmd` string only; the comment notes generated hook args contain a session id and must not be signed. |
//! | 25 | `engine/work.rs:1856-1867` | At launch, the stored agent's `cmd`/`hooks` are compared with the current trusted config; mismatch aborts with `ProviderChanged`. The comment (1856) states the invariant: repo overlays cannot change `cmd` or `hooks` (#9). |
//!
//! ## Not production behaviour (test doubles / fixtures)
//!
//! - `vivarium-mock-agent` implements codex/claude/opencode/gemini wire
//!   *shapes* (`src/lib.rs:103-160` docs, event builders at 747+) purely as
//!   a fake workload for tests; nothing in the daemon parses them.
//! - `codex`/`opencode` strings across daemon/core/cli tests are fixture
//!   agent names exercising the generic paths above (#7-#10 are the only
//!   ones asserting provider-specific values).
//!
//! ## What the P1-C adapters deliberately do *not* reproduce
//!
//! - Init probes (#19) never execute; adapter `detect()` for codex/opencode
//!   runs bounded `--version` (ARCHITECTURE §5 trait contract: install
//!   location **and version**, bounded). The generic adapter stays
//!   stat-only — arbitrary CLIs have no known version flag.
//! - The CLI-side notify errors in #12 (empty/malformed payload ⇒ process
//!   error) have no `Option`-returning equivalent; `translate()` returns
//!   `None` and error surfacing is the rewired caller's job.
//! - No `exec --json` / `run --format json --standalone` / app-server
//!   shapes: v0.1 launches the bare interactive binaries, and the adapters
//!   keep that. Those are L2 steps gated on verification (V-5), at which
//!   point the `unverified` claims in `codex`/`opencode` can be upgraded.
