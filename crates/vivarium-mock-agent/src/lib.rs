//! # vivarium-mock-agent — README
//!
//! A synthetic coding-agent CLI for testing Vivarium **without any real AI
//! model call** (DECISIONS D76: process / stdio / PTY / cancellation / exit /
//! cgroup behaviour is verified with a Mock Provider and synthetic workloads;
//! real provider calls are only for protocol/session compatibility, at most
//! 10 per provider). This binary makes **no network calls** and uses **no
//! model**. It emits provider-shaped event streams so adapter parsers,
//! session mapping, call counting and supervision logic can be tested
//! deterministically.
//!
//! The event shapes below are based **only** on the research reports
//! `/home/kimdajungboom/Vivarium/.vivarium-dev/v0.2/research/providers-a.md`
//! (group A: Codex, Claude Code, Gemini, OpenCode) and `providers-b.md`
//! (group B: Copilot, Aider, Cursor, Qwen), summarised in
//! `docs/v0.2/PROVIDER_COMPATIBILITY.md` §3. Every field that the research
//! reports do **not** pin down is marked **GUESSED** in the protocol tables
//! below and must not be treated as a real provider contract.
//!
//! ## Usage
//!
//! ```text
//! vivarium-mock-agent [OPTIONS] [PROMPT...]
//! ```
//!
//! The prompt text itself is mostly a no-op (there is no model); it is only
//! recorded (length + sanitised preview) so prompt plumbing can be tested.
//! Positional words are joined with a single space.
//!
//! ## Flags (all also settable via env, see below)
//!
//! | Flag | Env | Default | Meaning |
//! |---|---|---|
//! | `--protocol <plain\|codex-jsonl\|claude-stream-json\|opencode-json\|gemini-json>` | `VIVARIUM_MOCK_PROTOCOL` | `plain` | Output event dialect (see protocol tables). |
//! | `--model-calls <N>` | `VIVARIUM_MOCK_MODEL_CALLS` | `3` | Number of internal "model calls" simulated per turn (`0..=100000`). Each call emits its own event carrying a 1-based `model_call_index` and cumulative usage, so call-counting logic can be tested. |
//! | `--session-id <ID>` | `VIVARIUM_MOCK_SESSION_ID` | generated | Use this session id; create-or-continue semantics (see Sessions). |
//! | `--resume [<ID>\|last]` | `VIVARIUM_MOCK_RESUME` | — | Resume an existing session; bare `--resume` means `last`. Use `--resume=<ID>` when a positional prompt follows. |
//! | `--continue` | `VIVARIUM_MOCK_CONTINUE` | false | Resume the most recently updated session (alias of `--resume last`; mirrors `codex exec resume --last` / `claude -c` shapes in providers-a §1.7/§2.7). |
//! | `--state-dir <DIR>` | `VIVARIUM_MOCK_STATE_DIR` | see Sessions | Directory holding session state files. |
//! | `--prompt <TEXT>`, `-p <TEXT>` | `VIVARIUM_MOCK_PROMPT` | — | Prompt text (in addition to any positional prompt). |
//! | `--stdin-prompt` | `VIVARIUM_MOCK_STDIN_PROMPT` | false | Read the prompt from stdin until EOF (even if stdin is a TTY). |
//! | `--no-stdin` | `VIVARIUM_MOCK_NO_STDIN` | false | Never auto-read piped stdin (see Stdin). Conflicts with `--stdin-prompt`. |
//! | `--input-format <text\|stream-json>` | `VIVARIUM_MOCK_INPUT_FORMAT` | `text` | How stdin prompt text is parsed (see Stdin). |
//! | `--tty` | `VIVARIUM_MOCK_TTY` | false | Require `/dev/tty`, raw mode, SIGWINCH reporting, `^C`/`q`/`^D` keys (see TTY mode). Conflicts with stdin prompt reading. |
//! | `--exit-code <N>` | `VIVARIUM_MOCK_EXIT_CODE` | `0` | Exit with this code (`0..=255`) after the normal event sequence. Non-zero makes the terminal event a failure event (`turn.failed` / error result / …). Validation errors exit `2`. |
//! | `--signal <SIG>` | `VIVARIUM_MOCK_SIGNAL` | — | After the event sequence, reset the named signal to `SIG_DFL` and raise it against this process (name with or without `SIG` prefix, or a number). The process dies *by that signal*. |
//! | `--hang` | `VIVARIUM_MOCK_HANG` | false | After the event sequence, sleep forever until killed (allocation, if any, stays held). |
//! | `--ignore-sigterm` | `VIVARIUM_MOCK_IGNORE_SIGTERM` | false | Ignore `SIGTERM` (only `SIGKILL` / tree kill stops the process). |
//! | `--crash-after-ms <MS>` | `VIVARIUM_MOCK_CRASH_AFTER_MS` | — | A helper thread sleeps MS milliseconds from process start, then raises `SIGSEGV` against the process. |
//! | `--stdout-bytes <N>` | `VIVARIUM_MOCK_STDOUT_BYTES` | `0` (off) | Replace protocol output on stdout with exactly N deterministic binary-pattern bytes; report `stdout_bytes=N fnv1a64=<hex>` on stderr. See Binary output. |
//! | `--slow-output` | `VIVARIUM_MOCK_SLOW_OUTPUT` | false | Delay 100 ms between output events/chunks. |
//! | `--slow-output-ms <MS>` | `VIVARIUM_MOCK_SLOW_OUTPUT_MS` | — | Delay MS milliseconds between output events/chunks (implies `--slow-output`). |
//! | `--alloc-mb <N>` | `VIVARIUM_MOCK_ALLOC_MB` | `0` (off) | Allocate N MiB of anonymous memory and touch every page so RSS actually grows (for cgroup/memory tests). Reports `allocated_mb=<N>` on stderr. With `--alloc-step-mb` it grows gradually instead (see below). |
//! | `--alloc-step-mb <S>` | `VIVARIUM_MOCK_ALLOC_STEP_MB` | `0` (off) | Grow the `--alloc-mb` allocation in steps of S MiB (last step may be smaller), one step every `--step-ms`. Anonymous memory, never freed/shrunk until process exit. Requires `--step-ms > 0`. |
//! | `--step-ms <T>` | `VIVARIUM_MOCK_STEP_MS` | `0` | Delay between allocation steps. Requires `--alloc-step-mb > 0`. |
//! | `--reclaimable-mb <N>` | `VIVARIUM_MOCK_RECLAIMABLE_MB` | `0` (off) | Write N MiB to a temp file inside the private state dir (`reclaimable-<pid>.tmp`, content fully written and fsynced, so the bytes sit in page cache as reclaimable file-backed memory), held for the whole run and removed on graceful exit paths. Reports `reclaimable_mb=<N> path=<path>` on stderr. A `SIGKILL`/crash can orphan the file; the next run sweeps stale files whose named pid is dead. |
//! | `--hold-ms <MS>` | `VIVARIUM_MOCK_HOLD_MS` | `0` | After emitting events, sleep MS milliseconds (allocation stays held during and after the sleep, including while `--hang`ing). |
//! | `--spawn-children <K>` | `VIVARIUM_MOCK_SPAWN_CHILDREN` | `0` (off) | Spawn K child copies of this binary (hidden `--internal-child-sleep` mode) early in the run and report `child pid=<pid>` per child on stderr. Children have `PR_SET_PDEATHSIG=SIGKILL`, so they die when this process dies for any reason. |
//! | `--version`, `--help` | — | — | Standard clap output. |
//!
//! Command-line values win over environment values. Invalid flag values
//! (bad session id, `--exit-code` out of range, conflicting session flags,
//! unknown resume target, unparseable `--signal`, …) print an error to
//! stderr and exit with code **2**. There is no other hidden configuration.
//!
//! Boolean env values accept `true/false/1/0/yes/no/on/off` (clap parsing).
//!
//! ## Protocols
//!
//! Shared, provider-independent semantics for every protocol:
//!
//! * One *turn* per process invocation. The turn contains `--model-calls`
//!   simulated internal model calls, indexed `1..=N` (`model_call_index`).
//! * Usage counters are deterministic and prompt-independent: call `i`
//!   adds 100 input tokens and 50 output tokens, so after `i` calls the
//!   cumulative `usage` is `{input_tokens: 100*i, output_tokens: 50*i,
//!   total_tokens: 150*i, model_calls: i}`. The terminal event carries the
//!   final cumulative usage with `model_calls: N`.
//! * Mock-only extension fields are prefixed `mock_`
//!   (`mock_resumed`, `mock_prior_turns`, `mock_prompt_len`,
//!   `mock_prompt_preview`). They do **not** exist in any real provider.
//!   Field names without the prefix either come from the research reports
//!   or are explicitly GUESSED below.
//! * If `--exit-code` is non-zero, the terminal event is the protocol's
//!   failure shape instead of its success shape. `--signal`,
//!   `--crash-after-ms` and external signals do not change the events;
//!   they terminate the process.
//!
//! ### `plain` (mock-native text, no research source)
//!
//! ```text
//! session: <id> resumed=<true|false> prior_turns=<n> turn=<n+1>
//! prompt: <sanitised preview, may be empty>
//! turn: started turn_id=<turn_id>
//! model-call: 1/3 input_tokens=100 output_tokens=50 total_tokens=150
//! response: mock response 1
//! ...
//! usage: model_calls=3 input_tokens=300 output_tokens=150 total_tokens=450
//! result: mock response 3
//! turn: completed turn_id=<turn_id>        (or "turn: failed exit_code=3")
//! ```
//!
//! ### `codex-jsonl` — providers-a §1.5 (DOCS: `codex exec --json`)
//!
//! JSONL events `thread.started` (carries `thread_id`), `turn.started`,
//! `turn.completed`/`turn.failed`, `item.started`/`item.completed`, `error`;
//! item type `agent_message`. Sequence: `thread.started`, `turn.started`,
//! then per model call an `item.started`/`item.completed` pair whose item
//! `text` is `mock response <i>`, then `turn.completed` (or `turn.failed`
//! when `--exit-code` is non-zero).
//!
//! * GUESSED: the `turn_id` field, the per-item `id` values, and the
//!   `usage` / `model_call_index` fields on `item.completed` and
//!   `turn.completed` (the research sample does not show a usage object).
//!
//! ### `claude-stream-json` — providers-a §2.5 (DOCS: `--output-format stream-json`)
//!
//! Events: `system/init` first (model/tools/MCP/plugins plus `capabilities`
//! including `interrupt_receipt_v1`), assistant messages, and a per-turn
//! `result`. One-shot `json` mode is described there as a single result
//! object with `result`, `session_id`, usage/cost (providers-a §2.5).
//!
//! * Sequence: `system/init` (`type:"system"`, `subtype:"init"`,
//!   `session_id`, `model:"mock-model"`, `tools:[]`, `mcp_servers:[]`,
//!   `capabilities:["interrupt_receipt_v1"]`), then per model call
//!   `type:"assistant"` with a `message` of role `assistant` and one text
//!   content block `mock response <i>`, then `type:"result"` with
//!   `subtype:"success"` (or `"error"` + `is_error:true` when failing).
//! * GUESSED: the exact `message` object shape (the research points at the
//!   Agent SDK message types without reproducing them), `subtype`/`is_error`
//!   on `result`, and `total_cost_usd` (= 0.001 × total tokens, mock units).
//!
//! ### `opencode-json` — providers-a §4.5 (SOURCE `run --format json`)
//!
//! Only the error event shape is SOURCE-verified in the research:
//! `{type:"error", timestamp, sessionID, error:{type, message}}` with exit
//! code 1 (`packages/cli/src/run/run.ts:224-240` @2a8604c). The full
//! taxonomy is UNCONFIRMED there; the server API uses `session.*` events
//! (DOCS, same section).
//!
//! * Sequence (GUESSED type names, SOURCE-verified `sessionID` spelling and
//!   error shape): `session.created`, per model call a `message` event with
//!   `part:{type:"text", text:"mock response <i>"}`, terminal
//!   `session.idle` carrying final usage on success, or the verified
//!   `error` event shape on failure.
//!
//! ### `gemini-json` — providers-a §3.5 (SOURCE headless docs)
//!
//! `-o stream-json` is JSONL with events `init` (session id, model),
//! `message`, `tool_use`, `tool_result`, `error`, `result`. The `-o json`
//! form is a single object `{response, stats, error?}`. This mock emits the
//! **stream-json** JSONL form (the more useful one for adapter tests).
//!
//! * Sequence: `init` (`type:"init"`, `session_id`, `model:"mock-model"`),
//!   per model call `type:"message"` with `role:"assistant"`,
//!   `content:"mock response <i>"` and cumulative usage, then
//!   `type:"result"` with `response:"mock response <N>"` and a `stats`
//!   object holding the final counters; on failure an `error` event instead
//!   of `result`.
//! * GUESSED: all field names beyond the event `type` values and the
//!   `{response, stats, error?}` key set borrowed from the `-o json` form;
//!   the research does not pin the stream-json field layout.
//!
//! ## Sessions and state dir
//!
//! `--state-dir` resolution order: the flag, then `VIVARIUM_MOCK_STATE_DIR`,
//! then `$XDG_STATE_HOME/vivarium-mock-agent`, then
//! `$HOME/.local/state/vivarium-mock-agent`. If none is available the mock
//! exits `2`.
//!
//! * The state dir and its `sessions/` subdir are created with mode `0700`
//!   (a pre-existing state dir is tightened to `0700`) and
//!   and session files with mode `0600` (Unix). Symlinked state dir /
//!   `sessions` dir / session files are refused (exit `2`).
//! * One file per session: `<state-dir>/sessions/<session_id>.json` with
//!   `session_id`, `created_unix_ms`, `updated_unix_ms`, `turn_count`,
//!   `total_model_calls`, `total_input_tokens`, `total_output_tokens`,
//!   `last_prompt_len`, `last_prompt_preview` (sanitised, ≤80 chars).
//! * Valid session ids: 1–128 chars of `[A-Za-z0-9._-]`, not `.`/`..`, not
//!   starting with `.`. Anything else exits `2` (ids become file names).
//! * `--session-id <ID>`: create-or-continue (providers-a §4.7 describes
//!   this shape for OpenCode `-s`; §2.6 for Claude `--session-id`). A new id
//!   creates the session; an existing id continues it (`mock_resumed:true`).
//! * `--resume <ID>` / `--continue`: **strict** resume — the session must
//!   already exist, otherwise exit `2` (like `codex exec resume` /
//!   `claude --resume`, providers-a §1.7/§2.7). `--resume last` and
//!   `--continue` pick the most recently updated session.
//! * `--session-id` combined with `--resume`/`--continue` is an error
//!   (providers-b §1.6 notes Copilot forbids that combination; the mock
//!   applies the same rule to itself).
//! * With neither flag a fresh UUIDv4-shaped id is generated per run.
//! * `turn_count` is incremented and the record saved **before** events are
//!   emitted, so a killed/crashed turn still counts as a turn. Cumulative
//!   usage totals are only added after `--hold-ms` completes, before the
//!   `--hang` / `--signal` / exit stage; a process killed while hanging or
//!   holding does not add its usage totals.
//!
//! ## Stdin and prompt assembly
//!
//! Effective prompt = stdin text (if read) followed by positional/`--prompt`
//! text, joined with `\n`, empty parts dropped:
//!
//! * `--stdin-prompt`: always read stdin to EOF.
//! * Otherwise, if stdin is **not** a TTY, stdin is read to EOF too (this
//!   mirrors OpenCode `mergeInput` and Gemini/Qwen stdin-append behaviour,
//!   providers-a §3.4/§4.4 and providers-b §4.4) unless `--no-stdin` is set.
//!   In `--tty` mode stdin is never read as a prompt (it is the terminal).
//! * `--input-format text` (default): stdin bytes are the prompt
//!   (`String::from_utf8_lossy`). `--input-format stream-json`: each
//!   non-empty stdin line must be a JSON object; the prompt text is taken
//!   from `message.content` (string, or array of parts with `text`),
//!   else a top-level `content` (string/array), else `prompt`, else `text`.
//!   Lines whose `type` field is present and not `"user"` are skipped.
//!   A malformed line exits `2`. (Accepted shapes are GUESSED from
//!   providers-a §2.4 / providers-b §4.5 descriptions of stream-json input.)
//!
//! ## TTY mode (`--tty`)
//!
//! * Opens `/dev/tty` read/write; failure exits `2`. The tty is put into raw
//!   mode and restored before any normal exit.
//! * Writes a banner `vivarium-mock-agent tty: cols=<C> rows=<R> session=<ID>`
//!   and then the protocol events **to /dev/tty** (not stdout).
//! * On `SIGWINCH` it re-queries the size and writes
//!   `winch: cols=<C> rows=<R>` to the tty.
//! * Keys read from the tty: `q` ⇒ finish normally (continues to the
//!   hold/exit stage), `^D` (0x04) or EOF ⇒ same as `q`, `^C` (0x03) or a
//!   real `SIGINT` ⇒ write `interrupt`, restore the tty, exit `130`
//!   immediately. `SIGTERM` (unless `--ignore-sigterm`) restores the tty,
//!   resets to `SIG_DFL` and re-raises, so the process dies by `SIGTERM`.
//! * `--stdout-bytes` in tty mode still writes the binary pattern to the
//!   real stdout (for checksum capture) while banner/events go to the tty.
//!
//! ## Binary output (`--stdout-bytes`)
//!
//! When N > 0, stdout receives exactly N bytes (protocol events are
//! suppressed on stdout) from a deterministic LCG: `state` starts at
//! `0x12345678`; per byte `state = state * 1664525 + 1013904223` (wrapping
//! u32) and the byte is `state >> 24`. The pattern therefore contains NUL
//! and newline bytes — it is not valid text. After writing, stderr gets
//! `vivarium-mock-agent: stdout_bytes=<N> fnv1a64=<16 lowercase hex>` with
//! the FNV-1a 64-bit checksum (offset basis `0xcbf29ce484222325`, prime
//! `0x100000001b3`) of exactly the bytes written. This is a test checksum,
//! not a cryptographic hash. Writes go in 8 KiB chunks; `--slow-output*`
//! delays between chunks. A broken stdout pipe exits `141` quietly.
//!
//! ## Gradual allocation and reclaimable memory (D77-style tests)
//!
//! `--alloc-mb N --alloc-step-mb S --step-ms T` grows anonymous memory in
//! steps: a helper thread extends a held buffer by S MiB every T ms
//! (touching each new page) until N MiB is reached, then stops growing but
//! **never frees or shrinks** the buffer — it is released only when the
//! process exits. Each step reports
//! `alloc_step: allocated_mb_now=<cumulative> target_mb=<N>` on stderr, and
//! reaching the target reports the usual `allocated_mb=<N>` line. With the
//! step flags unset, `--alloc-mb` allocates all at once as before.
//! `--alloc-step-mb` without `--step-ms > 0` (or vice versa) exits `2`.
//!
//! `--reclaimable-mb N` models page-cache-style reclaimable memory: the
//! mock writes N MiB of real bytes to `reclaimable-<pid>.tmp` inside its
//! private state dir (mode `0600`), fsyncs it, and holds the file for the
//! whole run — including while `--hang`ing. The file is removed on graceful
//! exit paths (normal finish, `--exit-code`, tty `q`/`^C`, `--signal`
//! stage). If the process is `SIGKILL`ed or crashes, the file may remain;
//! the next mock run sharing that state dir sweeps `reclaimable-<pid>.tmp`
//! files whose pid no longer exists. Both features compose with
//! `--hold-ms`/`--hang` and with each other.
//!
//! ## Failure-mode pipeline order
//!
//! 1. Parse/validate (exit `2` on error). `--ignore-sigterm` is installed.
//! 2. `--internal-child-sleep` children exit the pipeline here (they just sleep).
//! 3. `--crash-after-ms` thread starts; `--spawn-children` spawns children.
//! 4. Session resolved and persisted (turn counted); prompt read.
//! 5. `--alloc-mb` allocation touched page by page (one-shot, or gradual
//!    growth on a helper thread when `--alloc-step-mb` is set);
//!    `--reclaimable-mb` file written + fsynced in the state dir.
//! 6. Events emitted (or `--stdout-bytes` pattern; or tty loop).
//! 7. `--hold-ms` sleep (allocation still held).
//! 8. Usage totals persisted.
//! 9. `--hang` sleeps forever (never reaches this point until killed).
//! 10. `--signal` self-kill, else exit with `--exit-code`.
//!
//! Default signal behaviour (no handler installed, except tty mode as
//! above): `SIGTERM`/`SIGINT` kill the process *by that signal* (shell
//! status 143/130, `ExitStatus.signal()` matches) — the mock never catches
//! a signal and exits with a translated code, so supervisor fidelity tests
//! see true signal death. The only exceptions are `--ignore-sigterm` and
//! the `--signal` stage's deliberate `SIG_DFL` reset before raising.
//!
//! ## Diagnostics on stderr
//!
//! All mock diagnostics use the prefix `vivarium-mock-agent: ` and go to
//! stderr, keeping stdout pure protocol/binary output:
//! `child pid=<pid>`, `allocated_mb=<N> touched_bytes=<N>`,
//! `stdout_bytes=<N> fnv1a64=<hex>`, plus plain error messages.
//!
//! ## Examples
//!
//! ```sh
//! # Codex-shaped run, 5 internal model calls, fixed session:
//! vivarium-mock-agent --protocol codex-jsonl --model-calls 5 \
//!   --session-id demo-1 "fix the flaky test"
//!
//! # Resume it, then check call counting over both turns:
//! vivarium-mock-agent --protocol codex-jsonl --resume=demo-1 --model-calls 2
//! vivarium-mock-agent --protocol codex-jsonl --continue --model-calls 1
//!
//! # Deterministic 1 MiB of binary stdout with checksum on stderr:
//! vivarium-mock-agent --stdout-bytes 1048576 >/dev/null
//!
//! # Memory pressure for a cgroup test (held while hanging):
//! vivarium-mock-agent --alloc-mb 32 --hold-ms 5000 --hang
//! ```

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Output event dialect. See the crate-level documentation for the exact
/// event sequences and which fields are guessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Protocol {
    #[value(name = "plain")]
    Plain,
    #[value(name = "codex-jsonl")]
    CodexJsonl,
    #[value(name = "claude-stream-json")]
    ClaudeStreamJson,
    #[value(name = "opencode-json")]
    OpencodeJson,
    #[value(name = "gemini-json")]
    GeminiJson,
}

/// How stdin prompt text is parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum InputFormat {
    #[value(name = "text")]
    Text,
    #[value(name = "stream-json")]
    StreamJson,
}

/// Command-line arguments (see crate docs for the full flag/env table).
#[derive(Debug, Clone, Parser)]
#[command(
    name = "vivarium-mock-agent",
    version,
    about = "Synthetic mock coding-agent CLI for non-AI testing (no network, no model)",
    long_about = "Synthetic mock coding-agent CLI for non-AI testing: provider-shaped event streams, session state, TTY behaviour and failure modes. No network, no model. See the crate documentation for protocol/flag details."
)]
pub struct Args {
    /// Prompt words (joined with spaces); recorded only (length + preview).
    #[arg(value_name = "PROMPT", num_args = 0..)]
    pub prompt_parts: Vec<String>,

    /// Output event dialect.
    #[arg(long, env = "VIVARIUM_MOCK_PROTOCOL", value_enum, default_value_t = Protocol::Plain)]
    pub protocol: Protocol,

    /// Number of simulated internal model calls per turn (0..=100000).
    #[arg(long, env = "VIVARIUM_MOCK_MODEL_CALLS", default_value_t = 3)]
    pub model_calls: u64,

    /// Session id to create-or-continue.
    #[arg(long, env = "VIVARIUM_MOCK_SESSION_ID")]
    pub session_id: Option<String>,

    /// Resume an existing session; bare --resume means the most recent one.
    /// Use --resume=<ID> when a positional prompt follows.
    #[arg(long, env = "VIVARIUM_MOCK_RESUME", num_args = 0..=1, default_missing_value = "last")]
    pub resume: Option<String>,

    /// Resume the most recently updated session (same as --resume last).
    #[arg(long = "continue", id = "continue", env = "VIVARIUM_MOCK_CONTINUE", action = clap::ArgAction::SetTrue)]
    pub continue_: bool,

    /// State directory holding sessions/ (default: env, XDG state, ~/.local/state).
    #[arg(long, env = "VIVARIUM_MOCK_STATE_DIR")]
    pub state_dir: Option<PathBuf>,

    /// Prompt text (in addition to any positional prompt).
    #[arg(short = 'p', long, env = "VIVARIUM_MOCK_PROMPT")]
    pub prompt: Option<String>,

    /// Read the prompt from stdin until EOF.
    #[arg(long, env = "VIVARIUM_MOCK_STDIN_PROMPT", action = clap::ArgAction::SetTrue)]
    pub stdin_prompt: bool,

    /// Never auto-read piped stdin.
    #[arg(long, env = "VIVARIUM_MOCK_NO_STDIN", action = clap::ArgAction::SetTrue)]
    pub no_stdin: bool,

    /// How stdin prompt text is parsed.
    #[arg(long, env = "VIVARIUM_MOCK_INPUT_FORMAT", value_enum, default_value_t = InputFormat::Text)]
    pub input_format: InputFormat,

    /// Require /dev/tty; raw mode; SIGWINCH/^C handling (see crate docs).
    #[arg(long, env = "VIVARIUM_MOCK_TTY", action = clap::ArgAction::SetTrue)]
    pub tty: bool,

    /// Exit code after the normal sequence (0..=255).
    #[arg(long, env = "VIVARIUM_MOCK_EXIT_CODE", default_value_t = 0)]
    pub exit_code: u64,

    /// After the events, reset this signal to SIG_DFL and raise it (e.g. SIGTERM, TERM, 15).
    #[arg(long, env = "VIVARIUM_MOCK_SIGNAL")]
    pub signal: Option<String>,

    /// Sleep forever after the events until killed.
    #[arg(long, env = "VIVARIUM_MOCK_HANG", action = clap::ArgAction::SetTrue)]
    pub hang: bool,

    /// Ignore SIGTERM (only SIGKILL/tree-kill stops the process).
    #[arg(long, env = "VIVARIUM_MOCK_IGNORE_SIGTERM", action = clap::ArgAction::SetTrue)]
    pub ignore_sigterm: bool,

    /// Raise SIGSEGV against this process after MS milliseconds from start.
    #[arg(long, env = "VIVARIUM_MOCK_CRASH_AFTER_MS")]
    pub crash_after_ms: Option<u64>,

    /// Replace stdout protocol output with exactly N deterministic binary bytes.
    #[arg(long, env = "VIVARIUM_MOCK_STDOUT_BYTES", default_value_t = 0)]
    pub stdout_bytes: u64,

    /// Delay 100 ms between output events/chunks.
    #[arg(long, env = "VIVARIUM_MOCK_SLOW_OUTPUT", action = clap::ArgAction::SetTrue)]
    pub slow_output: bool,

    /// Delay MS milliseconds between output events/chunks (implies --slow-output).
    #[arg(long, env = "VIVARIUM_MOCK_SLOW_OUTPUT_MS")]
    pub slow_output_ms: Option<u64>,

    /// Allocate N MiB and touch every page (kept held for the whole run).
    #[arg(long, env = "VIVARIUM_MOCK_ALLOC_MB", default_value_t = 0)]
    pub alloc_mb: u64,

    /// Grow --alloc-mb in steps of S MiB (requires --step-ms > 0).
    #[arg(long, env = "VIVARIUM_MOCK_ALLOC_STEP_MB", default_value_t = 0)]
    pub alloc_step_mb: u64,

    /// Delay between allocation steps (requires --alloc-step-mb > 0).
    #[arg(long, env = "VIVARIUM_MOCK_STEP_MS", default_value_t = 0)]
    pub step_ms: u64,

    /// Write N MiB of fsynced reclaimable file-backed memory in the state dir.
    #[arg(long, env = "VIVARIUM_MOCK_RECLAIMABLE_MB", default_value_t = 0)]
    pub reclaimable_mb: u64,

    /// Sleep MS milliseconds after the events (allocation stays held).
    #[arg(long, env = "VIVARIUM_MOCK_HOLD_MS", default_value_t = 0)]
    pub hold_ms: u64,

    /// Spawn K sleeping child copies of this binary (PDEATHSIG=SIGKILL).
    #[arg(long, env = "VIVARIUM_MOCK_SPAWN_CHILDREN", default_value_t = 0)]
    pub spawn_children: u64,

    /// Hidden: sleep forever. Used for --spawn-children children.
    #[arg(long = "internal-child-sleep", hide = true, action = clap::ArgAction::SetTrue)]
    pub internal_child_sleep: bool,
}

impl Args {
    /// Delay between output events/chunks, if slow output is enabled.
    pub fn event_delay_ms(&self) -> Option<u64> {
        if let Some(ms) = self.slow_output_ms {
            Some(ms)
        } else if self.slow_output {
            Some(100)
        } else {
            None
        }
    }

    /// Validate cross-flag constraints. Errors are printed by main and
    /// exit with code 2.
    pub fn validate(&self) -> Result<(), String> {
        if self.exit_code > 255 {
            return Err(format!(
                "--exit-code {} out of range (0..=255)",
                self.exit_code
            ));
        }
        if self.model_calls > 100_000 {
            return Err(format!(
                "--model-calls {} out of range (0..=100000)",
                self.model_calls
            ));
        }
        if self.spawn_children > 10_000 {
            return Err(format!(
                "--spawn-children {} out of range (0..=10000)",
                self.spawn_children
            ));
        }
        if self.alloc_mb.checked_mul(1024 * 1024).is_none() {
            return Err("--alloc-mb value overflows addressable memory".to_string());
        }
        if self.reclaimable_mb.checked_mul(1024 * 1024).is_none() {
            return Err("--reclaimable-mb value overflows addressable memory".to_string());
        }
        if self.alloc_step_mb > 0 && self.step_ms == 0 {
            return Err("--alloc-step-mb requires --step-ms > 0".to_string());
        }
        if self.step_ms > 0 && self.alloc_step_mb == 0 {
            return Err("--step-ms requires --alloc-step-mb > 0".to_string());
        }
        if self.alloc_step_mb > 0 && self.alloc_mb == 0 {
            return Err("--alloc-step-mb requires --alloc-mb > 0".to_string());
        }
        if self.session_id.is_some() && (self.resume.is_some() || self.continue_) {
            return Err("--session-id cannot be combined with --resume/--continue".to_string());
        }
        if let Some(id) = &self.session_id {
            validate_session_id(id)?;
        }
        if let Some(id) = &self.resume {
            if id != "last" {
                validate_session_id(id)?;
            }
        }
        if self.stdin_prompt && self.no_stdin {
            return Err("--stdin-prompt conflicts with --no-stdin".to_string());
        }
        if self.tty && (self.stdin_prompt || self.no_stdin) {
            return Err("--tty conflicts with --stdin-prompt/--no-stdin".to_string());
        }
        if let Some(sig) = &self.signal {
            parse_signal(sig)?;
        }
        Ok(())
    }
}

/// Current time as Unix epoch milliseconds (0 if before the epoch).
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Read 16 random bytes from /dev/urandom, falling back to time/pid mixing.
pub fn random_bytes16() -> [u8; 16] {
    let mut buf = [0u8; 16];
    if let Ok(mut data) = fs::File::open("/dev/urandom") {
        use std::io::Read;
        if data.read_exact(&mut buf).is_ok() {
            return buf;
        }
    }
    let mut x =
        (now_unix_ms() ^ ((std::process::id() as u64) << 32) ^ 0x9e37_79b9_7f4a_7c15) as u64;
    for b in buf.iter_mut() {
        // splitmix64 step
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        *b = (z >> 56) as u8;
    }
    buf
}

/// Format bytes as a UUIDv4-shaped string (version/variant bits forced).
pub fn format_uuid_v4(mut bytes: [u8; 16]) -> String {
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let joined = hex.concat();
    format!(
        "{}-{}-{}-{}-{}",
        &joined[0..8],
        &joined[8..12],
        &joined[12..16],
        &joined[16..20],
        &joined[20..32]
    )
}

/// Generate a new random session id (UUIDv4-shaped).
pub fn generate_session_id() -> String {
    format_uuid_v4(random_bytes16())
}

/// Generate a random turn id.
pub fn generate_turn_id() -> String {
    let b = random_bytes16();
    let mut v: u64 = 0;
    for &byte in b.iter().take(8) {
        v = (v << 8) | byte as u64;
    }
    format!("turn_{v:016x}")
}

/// Validate a user-supplied session id (it becomes a file name).
pub fn validate_session_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > 128 {
        return Err(format!(
            "invalid session id {id:?} (must be 1..128 chars of [A-Za-z0-9._-])"
        ));
    }
    if id == "." || id == ".." || id.starts_with('.') {
        return Err(format!(
            "invalid session id {id:?} (must not be \".\"/\"..\"/leading '.')"
        ));
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(format!(
            "invalid session id {id:?} (only [A-Za-z0-9._-] allowed)"
        ));
    }
    Ok(())
}

/// Sanitised one-line prompt preview: first 80 chars, non-printable -> '?'.
pub fn prompt_preview(prompt: &str) -> String {
    prompt
        .chars()
        .take(80)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// Cumulative usage after `i` model calls (100 in / 50 out per call).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub model_calls: u64,
}

impl Usage {
    pub fn after(calls: u64) -> Usage {
        Usage {
            input_tokens: calls * 100,
            output_tokens: calls * 50,
            model_calls: calls,
        }
    }

    pub fn total(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }

    pub fn to_json(&self) -> Value {
        json!({
            "input_tokens": self.input_tokens,
            "output_tokens": self.output_tokens,
            "total_tokens": self.total(),
            "model_calls": self.model_calls,
        })
    }
}

/// Information about the resolved session handed to the event builders.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub session_id: String,
    pub resumed: bool,
    pub prior_turns: u64,
    pub prompt_len: usize,
    pub prompt_preview: String,
}

fn mock_extras(info: &SessionInfo) -> Vec<(&'static str, Value)> {
    vec![
        ("mock_resumed", json!(info.resumed)),
        ("mock_prior_turns", json!(info.prior_turns)),
        ("mock_prompt_len", json!(info.prompt_len)),
        ("mock_prompt_preview", json!(info.prompt_preview)),
    ]
}

fn obj(pairs: Vec<(&str, Value)>) -> Value {
    let mut map = serde_json::Map::new();
    for (k, v) in pairs {
        map.insert(k.to_string(), v);
    }
    Value::Object(map)
}

fn line(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string())
}

/// Build the full event sequence (one string per output line, no trailing
/// newline) for one turn. `failure` is the `--exit-code` value: when
/// non-zero the terminal event is the protocol's failure shape.
pub fn build_events(
    protocol: Protocol,
    info: &SessionInfo,
    model_calls: u64,
    turn_id: &str,
    timestamp_ms: u64,
    failure: u64,
) -> Vec<String> {
    let sid = info.session_id.clone();
    let final_usage = Usage::after(model_calls);
    let failing = failure != 0;
    let mut out: Vec<String> = Vec::new();
    match protocol {
        Protocol::Plain => {
            out.push(format!(
                "session: {} resumed={} prior_turns={} turn={}",
                sid,
                info.resumed,
                info.prior_turns,
                info.prior_turns + 1
            ));
            out.push(format!("prompt: {}", info.prompt_preview));
            out.push(format!("turn: started turn_id={turn_id}"));
            for i in 1..=model_calls {
                let u = Usage::after(i);
                out.push(format!(
                    "model-call: {i}/{model_calls} input_tokens={} output_tokens={} total_tokens={}",
                    u.input_tokens,
                    u.output_tokens,
                    u.total()
                ));
                out.push(format!("response: mock response {i}"));
            }
            out.push(format!(
                "usage: model_calls={} input_tokens={} output_tokens={} total_tokens={}",
                final_usage.model_calls,
                final_usage.input_tokens,
                final_usage.output_tokens,
                final_usage.total()
            ));
            out.push(format!("result: {}", last_response(model_calls)));
            if failing {
                out.push(format!(
                    "turn: failed turn_id={turn_id} exit_code={failure}"
                ));
            } else {
                out.push(format!("turn: completed turn_id={turn_id}"));
            }
        }
        Protocol::CodexJsonl => {
            let mut start = vec![("type", json!("thread.started")), ("thread_id", json!(sid))];
            start.extend(mock_extras(info));
            out.push(line(&obj(start)));
            out.push(line(&json!({
                "type": "turn.started", "thread_id": sid, "turn_id": turn_id,
            })));
            for i in 1..=model_calls {
                let item_id = format!("item_{i}");
                out.push(line(&json!({
                    "type": "item.started", "thread_id": sid, "turn_id": turn_id,
                    "item": {"id": item_id, "type": "agent_message", "text": ""},
                })));
                out.push(line(&json!({
                    "type": "item.completed", "thread_id": sid, "turn_id": turn_id,
                    "item": {"id": item_id, "type": "agent_message",
                             "text": format!("mock response {i}")},
                    "model_call_index": i,
                    "usage": Usage::after(i).to_json(),
                })));
            }
            if failing {
                out.push(line(&json!({
                    "type": "turn.failed", "thread_id": sid, "turn_id": turn_id,
                    "usage": final_usage.to_json(),
                    "error": {"message": format!("mock failure (exit_code={failure})")},
                })));
            } else {
                out.push(line(&json!({
                    "type": "turn.completed", "thread_id": sid, "turn_id": turn_id,
                    "usage": final_usage.to_json(),
                })));
            }
        }
        Protocol::ClaudeStreamJson => {
            let mut start = vec![
                ("type", json!("system")),
                ("subtype", json!("init")),
                ("session_id", json!(sid)),
                ("model", json!("mock-model")),
                ("tools", json!([])),
                ("mcp_servers", json!([])),
                ("capabilities", json!(["interrupt_receipt_v1"])),
            ];
            start.extend(mock_extras(info));
            out.push(line(&obj(start)));
            for i in 1..=model_calls {
                out.push(line(&json!({
                    "type": "assistant",
                    "session_id": sid,
                    "message": {"role": "assistant",
                                "content": [{"type": "text",
                                             "text": format!("mock response {i}")}]},
                    "model_call_index": i,
                    "usage": Usage::after(i).to_json(),
                })));
            }
            if failing {
                out.push(line(&json!({
                    "type": "result", "subtype": "error", "is_error": true,
                    "session_id": sid,
                    "result": format!("mock failure (exit_code={failure})"),
                    "usage": final_usage.to_json(),
                    "total_cost_usd": cost_usd(&final_usage),
                })));
            } else {
                out.push(line(&json!({
                    "type": "result", "subtype": "success", "is_error": false,
                    "session_id": sid,
                    "result": last_response(model_calls),
                    "usage": final_usage.to_json(),
                    "total_cost_usd": cost_usd(&final_usage),
                })));
            }
        }
        Protocol::OpencodeJson => {
            let mut start = vec![
                ("type", json!("session.created")),
                ("timestamp", json!(timestamp_ms)),
                ("sessionID", json!(sid)),
                ("model", json!("mock-model")),
            ];
            start.extend(mock_extras(info));
            out.push(line(&obj(start)));
            for i in 1..=model_calls {
                out.push(line(&json!({
                    "type": "message", "timestamp": timestamp_ms, "sessionID": sid,
                    "model_call_index": i,
                    "usage": Usage::after(i).to_json(),
                    "part": {"type": "text", "text": format!("mock response {i}")},
                })));
            }
            if failing {
                // Shape verified in providers-a §4.5 (SOURCE).
                out.push(line(&json!({
                    "type": "error", "timestamp": timestamp_ms, "sessionID": sid,
                    "error": {"type": "MockError",
                              "message": format!("mock failure (exit_code={failure})")},
                })));
            } else {
                out.push(line(&json!({
                    "type": "session.idle", "timestamp": timestamp_ms, "sessionID": sid,
                    "usage": final_usage.to_json(),
                })));
            }
        }
        Protocol::GeminiJson => {
            let mut start = vec![
                ("type", json!("init")),
                ("session_id", json!(sid)),
                ("model", json!("mock-model")),
            ];
            start.extend(mock_extras(info));
            out.push(line(&obj(start)));
            for i in 1..=model_calls {
                out.push(line(&json!({
                    "type": "message", "session_id": sid,
                    "role": "assistant",
                    "content": format!("mock response {i}"),
                    "model_call_index": i,
                    "usage": Usage::after(i).to_json(),
                })));
            }
            if failing {
                out.push(line(&json!({
                    "type": "error", "session_id": sid,
                    "error": format!("mock failure (exit_code={failure})"),
                })));
            } else {
                out.push(line(&json!({
                    "type": "result", "session_id": sid,
                    "response": last_response(model_calls),
                    "stats": final_usage.to_json(),
                })));
            }
        }
    }
    out
}

fn last_response(model_calls: u64) -> String {
    if model_calls == 0 {
        String::new()
    } else {
        format!("mock response {model_calls}")
    }
}

fn cost_usd(u: &Usage) -> f64 {
    u.total() as f64 * 0.001
}

/// FNV-1a 64-bit checksum (test checksum, not cryptographic).
pub fn fnv1a64(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Deterministic binary pattern generator for `--stdout-bytes`.
/// LCG: state = state * 1664525 + 1013904223 (wrapping u32), byte = state >> 24,
/// seeded with 0x12345678.
#[derive(Debug, Clone)]
pub struct PatternGen {
    state: u32,
}

impl PatternGen {
    pub fn new() -> PatternGen {
        PatternGen { state: 0x1234_5678 }
    }

    pub fn next_byte(&mut self) -> u8 {
        self.state = self.state.wrapping_mul(1664525).wrapping_add(1013904223);
        (self.state >> 24) as u8
    }

    /// Fill `buf` with the next pattern bytes; returns their FNV-1a64 hash
    /// update is left to the caller (see `fnv1a64_update`).
    pub fn fill(&mut self, buf: &mut [u8]) {
        for b in buf.iter_mut() {
            *b = self.next_byte();
        }
    }
}

impl Default for PatternGen {
    fn default() -> PatternGen {
        PatternGen::new()
    }
}

/// One FNV-1a64 step over a chunk, given the running hash.
pub fn fnv1a64_update(mut h: u64, data: &[u8]) -> u64 {
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

pub const FNV1A64_INIT: u64 = 0xcbf2_9ce4_8422_2325;

/// Checksum of the first `n` pattern bytes, computed without allocating.
pub fn pattern_checksum(n: u64) -> u64 {
    let mut gen = PatternGen::new();
    let mut h = FNV1A64_INIT;
    let mut remaining = n;
    let mut buf = [0u8; 8192];
    while remaining > 0 {
        let take = std::cmp::min(remaining, buf.len() as u64) as usize;
        gen.fill(&mut buf[..take]);
        h = fnv1a64_update(h, &buf[..take]);
        remaining -= take as u64;
    }
    h
}

/// Cumulative allocation sizes (MiB) for gradual growth: `target` reached
/// in `step`-sized increments, e.g. `alloc_steps(7, 3) == [3, 6, 7]`.
/// With `step == 0` this is a single one-shot step `[target]` (or empty
/// when `target == 0`).
pub fn alloc_steps(target_mb: u64, step_mb: u64) -> Vec<u64> {
    if target_mb == 0 {
        return Vec::new();
    }
    if step_mb == 0 {
        return vec![target_mb];
    }
    let mut out = Vec::new();
    let mut cur = 0u64;
    while cur < target_mb {
        cur = std::cmp::min(target_mb, cur + step_mb);
        out.push(cur);
    }
    out
}

/// Parse a signal spec: name with/without SIG prefix (case-insensitive)
/// or a decimal number in 1..=64. Returns the libc signal number.
pub fn parse_signal(spec: &str) -> Result<i32, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("empty --signal value".to_string());
    }
    if let Ok(n) = trimmed.parse::<i32>() {
        if (1..=64).contains(&n) {
            return Ok(n);
        }
        return Err(format!("signal number {n} out of range (1..=64)"));
    }
    let upper = trimmed.to_ascii_uppercase();
    let name_owned: String = match upper.strip_prefix("SIG") {
        Some(rest) => rest.to_string(),
        None => upper.clone(),
    };
    let name = name_owned.as_str();
    let sig = match name {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "ILL" => libc::SIGILL,
        "TRAP" => libc::SIGTRAP,
        "ABRT" | "IOT" => libc::SIGABRT,
        "BUS" => libc::SIGBUS,
        "FPE" => libc::SIGFPE,
        "KILL" => libc::SIGKILL,
        "USR1" => libc::SIGUSR1,
        "SEGV" => libc::SIGSEGV,
        "USR2" => libc::SIGUSR2,
        "PIPE" => libc::SIGPIPE,
        "ALRM" => libc::SIGALRM,
        "TERM" => libc::SIGTERM,
        "STKFLT" => libc::SIGSTKFLT,
        "CHLD" => libc::SIGCHLD,
        "CONT" => libc::SIGCONT,
        "STOP" => libc::SIGSTOP,
        "TSTP" => libc::SIGTSTP,
        "TTIN" => libc::SIGTTIN,
        "TTOU" => libc::SIGTTOU,
        "URG" => libc::SIGURG,
        "XCPU" => libc::SIGXCPU,
        "XFSZ" => libc::SIGXFSZ,
        "VTALRM" => libc::SIGVTALRM,
        "PROF" => libc::SIGPROF,
        "WINCH" => libc::SIGWINCH,
        "IO" | "POLL" | "LOST" => libc::SIGIO,
        "PWR" => libc::SIGPWR,
        "SYS" => libc::SIGSYS,
        _ => return Err(format!("unknown signal {spec:?}")),
    };
    Ok(sig)
}

/// Extract prompt text from one stream-json input value (already parsed).
/// Returns Ok(None) for skipped lines (type present and not "user").
fn extract_from_value(v: &Value) -> Option<String> {
    fn content_text(v: &Value) -> Option<String> {
        match v {
            Value::String(s) => Some(s.clone()),
            Value::Array(parts) => {
                let mut texts: Vec<String> = Vec::new();
                for p in parts {
                    if let Some(t) = p.get("text").and_then(|t| t.as_str()) {
                        texts.push(t.to_string());
                    }
                }
                if texts.is_empty() {
                    None
                } else {
                    Some(texts.join(""))
                }
            }
            _ => None,
        }
    }
    if let Some(m) = v.get("message") {
        if let Some(c) = m.get("content") {
            if let Some(t) = content_text(c) {
                return Some(t);
            }
        }
    }
    if let Some(c) = v.get("content") {
        if let Some(t) = content_text(c) {
            return Some(t);
        }
    }
    for key in ["prompt", "text"] {
        if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
            return Some(s.to_string());
        }
    }
    None
}

/// Parse stream-json stdin into prompt text (see crate docs for accepted
/// shapes). Non-"user" typed lines are skipped. Errors name the line.
pub fn extract_stream_json_prompt(input: &str) -> Result<String, String> {
    let mut parts: Vec<String> = Vec::new();
    for (idx, raw) in input.lines().enumerate() {
        let line_text = raw.trim();
        if line_text.is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(line_text)
            .map_err(|e| format!("stream-json stdin line {}: invalid JSON: {e}", idx + 1))?;
        if let Some(t) = v.get("type").and_then(|t| t.as_str()) {
            if t != "user" {
                continue;
            }
        }
        match extract_from_value(&v) {
            Some(text) => parts.push(text),
            None => {
                return Err(format!(
                    "stream-json stdin line {}: no prompt text found \
                     (expected message.content, content, prompt or text)",
                    idx + 1
                ))
            }
        }
    }
    Ok(parts.join("\n"))
}

/// Persisted per-session record (`<state-dir>/sessions/<id>.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_id: String,
    pub created_unix_ms: u64,
    pub updated_unix_ms: u64,
    pub turn_count: u64,
    pub total_model_calls: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub last_prompt_len: u64,
    pub last_prompt_preview: String,
}

impl SessionRecord {
    fn new(id: &str, now: u64, prompt_len: usize, preview: &str) -> SessionRecord {
        SessionRecord {
            session_id: id.to_string(),
            created_unix_ms: now,
            updated_unix_ms: now,
            turn_count: 1,
            total_model_calls: 0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            last_prompt_len: prompt_len as u64,
            last_prompt_preview: preview.to_string(),
        }
    }
}

/// Private session state store. See crate docs for layout/permissions.
#[derive(Debug, Clone)]
pub struct SessionStore {
    state_dir: PathBuf,
}

fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("chmod {}: {e}", path.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    if let Ok(md) = fs::symlink_metadata(path) {
        if md.file_type().is_symlink() {
            return Err(format!("refusing symlinked directory {}", path.display()));
        }
        if !md.is_dir() {
            return Err(format!("{} exists and is not a directory", path.display()));
        }
        // Tighten a pre-existing (e.g. caller-created) state dir to private.
        set_mode(path, 0o700)?;
        return Ok(());
    }
    fs::create_dir_all(path).map_err(|e| format!("create {}: {e}", path.display()))?;
    set_mode(path, 0o700)?;
    Ok(())
}

impl SessionStore {
    /// Open (creating if needed) the store rooted at `state_dir`.
    pub fn open(state_dir: &Path) -> Result<SessionStore, String> {
        ensure_private_dir(state_dir)?;
        ensure_private_dir(&state_dir.join("sessions"))?;
        Ok(SessionStore {
            state_dir: state_dir.to_path_buf(),
        })
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    fn file_for(&self, session_id: &str) -> PathBuf {
        self.state_dir
            .join("sessions")
            .join(format!("{session_id}.json"))
    }

    /// Load a session record, if present. Corrupt files are an error.
    pub fn load(&self, session_id: &str) -> Result<Option<SessionRecord>, String> {
        let path = self.file_for(session_id);
        if let Ok(md) = fs::symlink_metadata(&path) {
            if md.file_type().is_symlink() {
                return Err(format!(
                    "refusing symlinked session file {}",
                    path.display()
                ));
            }
        } else {
            return Ok(None);
        }
        let text =
            fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let rec: SessionRecord =
            serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
        Ok(Some(rec))
    }

    /// Save a session record (mode 0600, via a same-dir temp file + rename).
    pub fn save(&self, rec: &SessionRecord) -> Result<(), String> {
        validate_session_id(&rec.session_id)?;
        let path = self.file_for(&rec.session_id);
        if let Ok(md) = fs::symlink_metadata(&path) {
            if md.file_type().is_symlink() {
                return Err(format!(
                    "refusing symlinked session file {}",
                    path.display()
                ));
            }
        }
        let text = serde_json::to_string_pretty(rec)
            .map_err(|e| format!("serialise session {}: {e}", rec.session_id))?;
        let tmp = self.state_dir.join("sessions").join(format!(
            ".tmp-{}-{}",
            rec.session_id,
            std::process::id()
        ));
        fs::write(&tmp, text.as_bytes()).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        set_mode(&tmp, 0o600)?;
        fs::rename(&tmp, &path).map_err(|e| format!("rename to {}: {e}", path.display()))?;
        Ok(())
    }

    /// Begin a turn: load-or-create the record, increment `turn_count`,
    /// update prompt fields, persist immediately. Returns the updated
    /// record plus (resumed, prior_turns).
    pub fn begin_turn(
        &self,
        session_id: &str,
        prompt_len: usize,
        preview: &str,
        now: u64,
    ) -> Result<(SessionRecord, bool, u64), String> {
        match self.load(session_id)? {
            Some(mut rec) => {
                let prior = rec.turn_count;
                rec.turn_count += 1;
                rec.updated_unix_ms = now;
                rec.last_prompt_len = prompt_len as u64;
                rec.last_prompt_preview = preview.to_string();
                self.save(&rec)?;
                Ok((rec, true, prior))
            }
            None => {
                let rec = SessionRecord::new(session_id, now, prompt_len, preview);
                self.save(&rec)?;
                Ok((rec, false, 0))
            }
        }
    }

    /// Finish a turn: add usage totals and persist.
    pub fn complete_turn(
        &self,
        rec: &mut SessionRecord,
        usage: Usage,
        now: u64,
    ) -> Result<(), String> {
        rec.total_model_calls += usage.model_calls;
        rec.total_input_tokens += usage.input_tokens;
        rec.total_output_tokens += usage.output_tokens;
        rec.updated_unix_ms = now;
        self.save(rec)
    }

    /// Most recently updated session record, if any. Unreadable/corrupt
    /// files are skipped.
    pub fn last(&self) -> Option<SessionRecord> {
        let dir = self.state_dir.join("sessions");
        let mut best: Option<SessionRecord> = None;
        let entries = fs::read_dir(&dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let stem = match path.file_stem().and_then(|s| s.to_str()) {
                Some(s) => s.to_string(),
                None => continue,
            };
            if let Ok(Some(rec)) = self.load(&stem) {
                let replace = match &best {
                    None => true,
                    Some(b) => rec.updated_unix_ms >= b.updated_unix_ms,
                };
                if replace {
                    best = Some(rec);
                }
            }
        }
        best
    }
}

/// Resolve the state dir: flag already applied by clap env; then
/// `VIVARIUM_MOCK_STATE_DIR` env (handled by clap), then XDG, then HOME.
pub fn resolve_state_dir(flag_value: &Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(p) = flag_value {
        return Ok(p.clone());
    }
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        if !xdg.is_empty() {
            return Ok(PathBuf::from(xdg).join("vivarium-mock-agent"));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return Ok(PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("vivarium-mock-agent"));
        }
    }
    Err(
        "no state dir: pass --state-dir, set VIVARIUM_MOCK_STATE_DIR/XDG_STATE_HOME, or set HOME"
            .to_string(),
    )
}

/// All session ids known to a store (for tests/diagnostics).
pub fn known_session_ids(store: &SessionStore) -> Vec<String> {
    let mut ids = Vec::new();
    if let Ok(entries) = fs::read_dir(store.state_dir().join("sessions")) {
        for e in entries.flatten() {
            if let Some(stem) = e.path().file_stem().and_then(|s| s.to_str()) {
                ids.push(stem.to_string());
            }
        }
    }
    ids.sort();
    ids
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    // NOTE: expected values below were computed independently of this crate
    // (FNV-1a definition / LCG replayed in a scratch script).

    #[test]
    fn fnv_empty_is_offset_basis() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
    }

    #[test]
    fn fnv_a_known_vector() {
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn pattern_first_bytes_match_lcg() {
        let mut gen = PatternGen::new();
        let first: Vec<u8> = (0..16).map(|_| gen.next_byte()).collect();
        assert_eq!(
            first,
            vec![117, 205, 37, 75, 132, 226, 234, 242, 166, 129, 32, 103, 67, 52, 178, 110]
        );
        // The pattern includes zero bytes in general (just not in byte 0..16).
        let mut gen = PatternGen::new();
        let mut buf = vec![0u8; 8192];
        gen.fill(&mut buf);
        assert!(buf.contains(&0));
    }

    #[test]
    fn pattern_checksum_matches_fnv_of_bytes() {
        let mut gen = PatternGen::new();
        let mut buf = vec![0u8; 1000];
        gen.fill(&mut buf);
        assert_eq!(pattern_checksum(1000), fnv1a64(&buf));
        assert_eq!(pattern_checksum(0), FNV1A64_INIT);
        let mut gen16 = PatternGen::new();
        let mut b16 = vec![0u8; 16];
        gen16.fill(&mut b16);
        assert_eq!(fnv1a64(&b16), 0x9ba5_1881_ab6a_fd26);
    }

    #[test]
    fn usage_after_values() {
        assert_eq!(
            Usage::after(0),
            Usage {
                input_tokens: 0,
                output_tokens: 0,
                model_calls: 0
            }
        );
        assert_eq!(
            Usage::after(3),
            Usage {
                input_tokens: 300,
                output_tokens: 150,
                model_calls: 3
            }
        );
        assert_eq!(Usage::after(3).total(), 450);
    }

    #[test]
    fn session_id_validation() {
        assert!(validate_session_id("abc-123_X.y").is_ok());
        assert!(validate_session_id("x").is_ok());
        assert!(validate_session_id("").is_err());
        assert!(validate_session_id(".hidden").is_err());
        assert!(validate_session_id("..").is_err());
        assert!(validate_session_id("../evil").is_err());
        assert!(validate_session_id("a/b").is_err());
        assert!(validate_session_id("a b").is_err());
        assert!(validate_session_id(&"x".repeat(129)).is_err());
        assert!(validate_session_id(&"x".repeat(128)).is_ok());
    }

    #[test]
    fn uuid_shape_and_bits() {
        let id = format_uuid_v4([0xabu8; 16]);
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        assert!(matches!(&id[19..20], "8" | "9" | "a" | "b"));
        let gen = generate_session_id();
        assert_eq!(gen.len(), 36);
        assert_eq!(gen.matches('-').count(), 4);
    }

    #[test]
    fn prompt_preview_sanitises() {
        assert_eq!(prompt_preview("a\nb\tc"), "a?b?c");
        assert_eq!(prompt_preview(&"x".repeat(100)).len(), 80);
        assert_eq!(prompt_preview("héllo"), "héllo");
    }

    #[test]
    fn parse_signal_names_and_numbers() {
        assert_eq!(parse_signal("TERM").unwrap(), libc::SIGTERM);
        assert_eq!(parse_signal("SIGTERM").unwrap(), libc::SIGTERM);
        assert_eq!(parse_signal("sigterm").unwrap(), libc::SIGTERM);
        assert_eq!(parse_signal("15").unwrap(), 15);
        assert_eq!(parse_signal("USR1").unwrap(), libc::SIGUSR1);
        assert_eq!(parse_signal("SEGV").unwrap(), libc::SIGSEGV);
        assert!(parse_signal("NOPE").is_err());
        assert!(parse_signal("0").is_err());
        assert!(parse_signal("99").is_err());
        assert!(parse_signal("").is_err());
    }

    #[test]
    fn stream_json_prompt_extraction() {
        let input = concat!(
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"hello\"}]}}\n",
            "{\"type\":\"system\",\"subtype\":\"init\"}\n",
            "{\"type\":\"user\",\"message\":{\"content\":\"second\"}}\n",
            "{\"prompt\":\"third\"}\n",
            "\n",
        );
        assert_eq!(
            extract_stream_json_prompt(input).unwrap(),
            "hello\nsecond\nthird"
        );
        assert!(extract_stream_json_prompt("not json\n").is_err());
        assert!(extract_stream_json_prompt("{\"type\":\"user\"}\n").is_err());
        assert_eq!(extract_stream_json_prompt("").unwrap(), "");
    }

    #[test]
    fn args_validation() {
        let base: Args = Args::parse_from(["vivarium-mock-agent"]);
        assert!(base.validate().is_ok());
        let conflict: Args =
            Args::parse_from(["vivarium-mock-agent", "--session-id", "abc", "--resume=xyz"]);
        assert!(conflict.validate().is_err());
        let bad_exit: Args = Args::parse_from(["vivarium-mock-agent", "--exit-code", "300"]);
        assert!(bad_exit.validate().is_err());
        let bad_sig: Args = Args::parse_from(["vivarium-mock-agent", "--signal", "NOPE"]);
        assert!(bad_sig.validate().is_err());
        let tty_stdin: Args = Args::parse_from(["vivarium-mock-agent", "--tty", "--stdin-prompt"]);
        assert!(tty_stdin.validate().is_err());
        let step_no_ms: Args = Args::parse_from([
            "vivarium-mock-agent",
            "--alloc-mb",
            "6",
            "--alloc-step-mb",
            "2",
        ]);
        assert!(step_no_ms.validate().is_err());
        let step_ms_no_step: Args = Args::parse_from(["vivarium-mock-agent", "--step-ms", "50"]);
        assert!(step_ms_no_step.validate().is_err());
        let step_ok: Args = Args::parse_from([
            "vivarium-mock-agent",
            "--alloc-mb",
            "6",
            "--alloc-step-mb",
            "2",
            "--step-ms",
            "50",
            "--reclaimable-mb",
            "4",
        ]);
        assert!(step_ok.validate().is_ok());
    }

    fn sample_info() -> SessionInfo {
        SessionInfo {
            session_id: "sess-1".to_string(),
            resumed: true,
            prior_turns: 2,
            prompt_len: 5,
            prompt_preview: "hello".to_string(),
        }
    }

    #[test]
    fn codex_events_shape() {
        let events = build_events(Protocol::CodexJsonl, &sample_info(), 2, "turn_x", 1000, 0);
        let parsed: Vec<Value> = events
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(parsed[0]["type"], "thread.started");
        assert_eq!(parsed[0]["thread_id"], "sess-1");
        assert_eq!(parsed[1]["type"], "turn.started");
        let completed: Vec<&Value> = parsed
            .iter()
            .filter(|v| v["type"] == "item.completed")
            .collect();
        assert_eq!(completed.len(), 2);
        assert_eq!(completed[1]["usage"]["input_tokens"], 200);
        assert_eq!(parsed.last().unwrap()["type"], "turn.completed");
        assert_eq!(parsed.last().unwrap()["usage"]["model_calls"], 2);
        // Failure swaps the terminal event.
        let failed = build_events(Protocol::CodexJsonl, &sample_info(), 1, "turn_x", 1000, 3);
        assert!(failed.last().unwrap().contains("turn.failed"));
    }

    #[test]
    fn claude_events_shape() {
        let events = build_events(
            Protocol::ClaudeStreamJson,
            &sample_info(),
            1,
            "turn_x",
            1000,
            0,
        );
        let first: Value = serde_json::from_str(&events[0]).unwrap();
        assert_eq!(first["type"], "system");
        assert_eq!(first["subtype"], "init");
        assert_eq!(first["session_id"], "sess-1");
        assert!(first["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "interrupt_receipt_v1"));
        let last: Value = serde_json::from_str(events.last().unwrap()).unwrap();
        assert_eq!(last["type"], "result");
        assert_eq!(last["subtype"], "success");
        assert_eq!(last["result"], "mock response 1");
    }

    #[test]
    fn opencode_error_shape_matches_source() {
        let events = build_events(Protocol::OpencodeJson, &sample_info(), 1, "turn_x", 42, 1);
        let last: Value = serde_json::from_str(events.last().unwrap()).unwrap();
        assert_eq!(last["type"], "error");
        assert_eq!(last["timestamp"], 42);
        assert_eq!(last["sessionID"], "sess-1");
        assert!(last["error"]["type"].is_string());
        assert!(last["error"]["message"].is_string());
    }

    #[test]
    fn gemini_and_plain_shapes() {
        let g = build_events(Protocol::GeminiJson, &sample_info(), 2, "turn_x", 7, 0);
        let first: Value = serde_json::from_str(&g[0]).unwrap();
        assert_eq!(first["type"], "init");
        let last: Value = serde_json::from_str(g.last().unwrap()).unwrap();
        assert_eq!(last["type"], "result");
        assert_eq!(last["response"], "mock response 2");
        assert_eq!(last["stats"]["model_calls"], 2);

        let p = build_events(Protocol::Plain, &sample_info(), 2, "turn_x", 7, 0);
        assert!(p[0].contains("resumed=true prior_turns=2 turn=3"));
        assert!(p
            .iter()
            .any(|l| l.contains("model-call: 2/2 input_tokens=200")));
        assert!(p.last().unwrap().contains("turn: completed"));

        let zero = build_events(Protocol::Plain, &sample_info(), 0, "turn_x", 7, 0);
        assert!(zero.iter().any(|l| l.contains("usage: model_calls=0")));
        assert!(!zero.iter().any(|l| l.contains("model-call:")));
    }

    #[test]
    fn alloc_steps_values() {
        assert_eq!(alloc_steps(7, 3), vec![3, 6, 7]);
        assert_eq!(alloc_steps(6, 2), vec![2, 4, 6]);
        assert_eq!(alloc_steps(5, 10), vec![5]);
        assert_eq!(alloc_steps(5, 0), vec![5]);
        assert!(alloc_steps(0, 3).is_empty());
    }

    #[test]
    fn session_store_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "vivarium-mock-unit-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let store = SessionStore::open(&dir).unwrap();
        let (mut rec, resumed, prior) = store.begin_turn("s1", 5, "hello", 1000).unwrap();
        assert!(!resumed);
        assert_eq!(prior, 0);
        assert_eq!(rec.turn_count, 1);
        store
            .complete_turn(&mut rec, Usage::after(2), 2000)
            .unwrap();
        let (rec2, resumed2, prior2) = store.begin_turn("s1", 3, "hey", 3000).unwrap();
        assert!(resumed2);
        assert_eq!(prior2, 1);
        assert_eq!(rec2.turn_count, 2);
        assert_eq!(rec2.total_model_calls, 2);
        assert_eq!(rec2.total_input_tokens, 200);
        assert_eq!(store.last().unwrap().session_id, "s1");
        assert!(store.load("nope").unwrap().is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
