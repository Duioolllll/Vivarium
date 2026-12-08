# Vivarium

**AI coding agents share your machine without exhausting it.**

Model inference runs in the cloud, but builds, dependency installs, tests and dev servers run on your laptop. Start more than three coding agents on a 16GB machine and you get OOM kills and frozen desktops. Vivarium is a resource-aware runtime that sits underneath your agents and decides who runs, who waits, who gets throttled and who gets evicted, so the machine stays responsive.

It works without the agents' cooperation: no MCP server, no prompt instructions. It owns the whole agent process tree, from launch to termination, and keeps your work when it has to stop something.

> **Status: v0.1 pre-release.** Linux and WSL2 only. Tested on WSL2 (kernel 6.18, tmux 3.6, systemd user manager). The head-to-head benchmark against other schedulers has not been run yet; see [Roadmap](#roadmap).

## What it does

- **Admission control.** A new agent starts only if the memory it is expected to need fits:

  ```
  A - H - \sum_{i=1}^{n} \max(0,\ R_i - U_i) \ge R_{new}
  ```

  `A` is `MemAvailable`, `H` a protected headroom (15% of RAM by default), `R_i` the expected peak of running agent *i* (p90 of its history, 1.5GB if unknown), `U_i` its current usage. Decisions are serialized and an admitted job is reserved immediately, so a burst of requests cannot all slip through. Everything else waits in a queue, interactive sessions first.
- **Per-agent cgroups.** Each agent gets its own cgroup v2 scope, tmux session and git worktree. A hard `memory.max` (2× the estimate) keeps a runaway agent's OOM inside its own cgroup instead of taking down the host.
- **Build gate.** Heavy commands (`npm install`, `* build`, `* test`, `cargo *`) go through a PATH shim and need a concurrency token plus an admission check. There is no fail-open: on timeout the command exits with 75 (`EX_TEMPFAIL`) and a retry keeps its place in line.
- **Pressure response by type.** Memory pressure: block new work → cap `memory.high` near current usage (reclaim only when swap has room) → evict. CPU pressure: lower `cpu.weight` → `cpu.max` → freeze child processes (never the agent's main process while it is streaming). Memory pressure never uses freeze, because a frozen process keeps its memory.
- **Eviction without losing work.** Before an agent is stopped, Vivarium snapshots its worktree to `refs/vivarium/<id>/cp-<n>` without touching your branch history or working tree. The evicted job goes back to the queue and restarts when the same admission check passes.
- **Ownership you can trust.** Vivarium only controls a process when three records agree: its own SQLite record, the tmux session metadata, and `/proc` (start time, cgroup, ancestry). Anything else is measured, never signalled. Stopping an agent leaves zero descendants, including double-forked `setsid` grandchildren. After a daemon crash, agents are re-identified the same way before anything is touched.

## Why another scheduler?

Several tools already queue or limit agent workloads. Vivarium's bet is depth of control at the agent level:

| | Unit of control | Needs agent cooperation | Queue + eviction |
|---|---|---|---|
| Command queues (aq, qex) | a submitted command | yes | queue |
| Agent Guard | process caught by a connector | no | not documented |
| FIREFIGHTER | delegated heavy job | yes | pause or requeue |
| Rota | resource request | yes | queue |
| **Vivarium** | **the whole agent process tree** | **no** | **yes, with worktree snapshots** |

These are claims from each project's README (checked 2026-12-07), not measurements. The benchmark below is how we intend to back ours up.

## Requirements

- Linux or WSL2 with cgroup v2 and a systemd user manager (on WSL2, `[boot] systemd=true` in `/etc/wsl.conf`)
- tmux and git
- Rust 1.80+ to build

Without cgroup delegation Vivarium falls back to process groups and `/proc` accounting, and `vivarium doctor` says so. Metrics it cannot read are shown as unavailable, never as 0.

## Install

```sh
cargo install --path crates/vivarium-cli
vivarium doctor
```

Example on WSL2:

```
cgroup v2               available
delegated (mem/pids/cpu/io) true/true/true/false
memory.reclaim          available
PSI                     available
tmux                    available
git                     available
inside git repo         available
process control         cgroup v2
daemon socket           available
```

WSL2 does not delegate the io controller, so disk I/O pressure is handled by shrinking the build gate instead of `io.weight`.

Run the daemon at login:

```sh
mkdir -p ~/.config/systemd/user
cp crates/vivarium-cli/systemd/vivarium.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now vivarium.service
```

## Usage

```sh
cd your-repo
vivarium run codex                      # interactive by default
vivarium run codex --prio background
vivarium ls
vivarium top                            # state, memory, CPU, pressure, why it stopped
vivarium attach <id>
vivarium stop <id>
vivarium resume <id>                    # restart on the current worktree
vivarium restore <id> --cp <n>          # archive current state, then roll back
vivarium events --follow                # JSONL for other orchestrators
```

Events look like this:

```json
{"ts":"2026-12-07T10:52:03+09:00","agent":"a3f2","type":"state","from":"Running","to":"Evicted","reason":"memory_psi_full","mem_mb":2140,"snapshot":"cp-1"}
```

Other tools can drive Vivarium over the same Unix socket (`$XDG_RUNTIME_DIR/vivarium.sock`, newline-delimited JSON-RPC 2.0). Full command reference: [crates/vivarium-cli/README.md](crates/vivarium-cli/README.md).

### Supported agents

- **Codex**: state from its `notify` hook, written to worktree-local config only. Your provider config is never changed.
- **OpenCode**: add to `.vivarium/vivarium.toml`:

  ```toml
  [agents.opencode]
  cmd = "opencode"
  ```

Claude Code and Gemini CLI are planned after their hook surfaces are mapped.

## Configuration

`~/.config/vivarium/vivarium.toml`, overridden per repo by `.vivarium/vivarium.toml`:

```toml
[admission]
headroom = 0.15              # H: share of RAM always kept free
default_estimate_mb = 1500   # R when there is no history
max_agents = 8
hard_limit_factor = 2.0      # memory.max = R x 2

[pressure.memory]
psi_some_avg10 = 10          # block new runs
psi_full_avg10 = 5           # start evicting

[pressure.cpu]
psi_some_avg10 = 40          # freeze child processes
thaw_after_s = 30

[gate.build]
tokens = "auto"              # max(1, cores/4)
max_wait_s = 90
fail_open = false            # true is rejected
match = ["npm install", "pnpm install", "* build", "* test", "cargo *"]

[external.docker]
match = ["docker build *", "docker run *", "docker compose *"]
reserve_mb = 2048            # Docker is reserved for, not controlled

[agents.codex]
cmd = "codex"
hooks = "codex-notify"

[worktree]
copy_untracked = [".env", ".env.local"]
```

## What a snapshot can and cannot bring back

| Restored | Not restored |
|---|---|
| Tracked files, and untracked files listed in `copy_untracked` | The model session, running tests, background processes, database changes, external API side effects |

`resume` never rewinds your files. Rolling back only happens when you run `restore` with an explicit `--cp`.

## How it was validated

Every enforcement mechanism was measured on WSL2 before it was built into the Rust runtime (S3 experiments in [`spike/s3`](spike/s3), results in [`docs/spike-results/003-ownership-resource.md`](docs/spike-results/003-ownership-resource.md)):

| Mechanism | Measured |
|---|---|
| Freeze a 96MiB process | memory stays 99MiB → 99MiB, which is why memory pressure never freezes |
| `memory.reclaim` 32M | 32MiB moved to swap; with swap disabled, `EAGAIN` and 0 freed |
| `memory.high` | growth capped at ~160MiB, but allocation slows only 2–6% |
| Eviction via `cgroup.kill` | 158–160MiB released in ~100ms |
| OOM in a 64MiB cgroup | contained (`oom_kill` ≥ 1), host and probe keep running |
| Stop an agent tree with an escaped `setsid` grandchild | 0 descendants left |
| Mismatched ownership (stale start time, wrong token, wrong cgroup) | 0 signals sent |
| Daemon `kill -9` and restart | agents re-identified, then stopped with 0 left |

The Rust workspace: `cargo test --workspace` (59 tests), `cargo clippy --workspace --all-targets -- -D warnings`, and five integration tests that run against real cgroups:

```sh
cargo test -p vivarium-sys --test platform -- --ignored
```

## Roadmap

- **v0.1** (this release): Linux/WSL2, Codex and OpenCode, admission, build gate, pressure response, eviction with snapshots, `top`, event API.
- **Benchmark**: six agents doing install → feature → test on a mid-size Next.js monorepo, on 16GB Linux and 16GB WSL2, against unlimited agents, a fixed limit of 2, qex, aq and FIREFIGHTER. Pass bar: zero host OOMs, zero lost work, zero leftover descendants, daemon under 50MB and 1% CPU.
- **v0.2**: macOS (pressure-level admission; weaker enforcement, documented as such), checkpoint after every agent turn, `adopt` for already-running processes, orchestrator integrations.
- **v0.3**: file-based handoff between agents, team server.

Known gaps in v0.1: idle dev server detection is not implemented yet, so memory response goes straight from throttling to eviction; the 16GB benchmark has not been run (development VM has ~7.6GiB).

## Design

The full design (Korean): [docs/design/vivarium-resource-scheduler.md](docs/design/vivarium-resource-scheduler.md).

## License

Apache-2.0 (proposed; final choice pending, see the design doc's open questions).
