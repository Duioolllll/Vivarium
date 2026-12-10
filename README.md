<p align="center">
  <img src="./assets/banner.png" alt="Vivarium" width="100%">
</p>





<p align="center"><b>Run more AI coding agents on one machine, with memory admission and clean stops.</b></p>

<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="#how-it-works">How it works</a> ·
  <a href="#commands">Commands</a> ·
  <a href="#configuration">Configuration</a> ·
  <a href="#faq">FAQ</a>
</p>

<p align="center">
  <b>English</b> ·
  <a href="README.ko.md">한국어</a> ·
  <a href="README.ja.md">日本語</a> ·
  <a href="README.zh-CN.md">简体中文</a>
</p>

---

Coding agents think in the cloud, but they build, install and test on your laptop. Run a few at once and memory runs out: the OOM killer takes a random process, or the whole desktop stalls.

Vivarium is a small daemon that runs your agents for you. It starts an agent only when there is room for it, holds heavy builds in line, slows down or stops background agents when memory gets tight, and saves their work before it stops anything. Your agents do not need to know it exists.

```sh
vivarium run codex                     # starts now, or waits for room
vivarium run codex --prio background   # yields to the sessions you're watching
vivarium top                           # who is running, how much they use, why something stopped
```

## Why Vivarium

- **No agent changes.** No MCP server, no prompt instructions, no wrapper scripts to remember. Vivarium launches the agent and controls its whole process tree.
- **Room before noise.** New agents and heavy builds wait for admission instead of piling on; interactive sessions go first. Admission reduces host memory pressure; it does not guarantee the host can never run out of memory.
- **One memory budget.** Agents, their builds (including processes a build leaves behind) and Docker containers they start are counted in the same admission budget. A reservation counts only its unused portion, so memory already in use is not counted twice; usage that cannot be measured counts as zero.
- **Work is snapshotted before memory eviction.** Before an agent is stopped for memory, its worktree is saved as a commit snapshot (tracked files plus listed untracked files; the model's conversation is not restored). It goes back to the queue and resumes when there is room again.
- **It only touches what it started.** A process is controlled only when three independent records agree it belongs to Vivarium. Everything else is left alone.
- **Clean stops in the delegated path.** Stopping an agent ends its whole cgroup tree, verified for the eight built-in CLIs at idle and for `exec`/DaemonSpawn workloads. On the process-group fallback path, a process that changes groups can escape (see Known limits).

## Quick start

**Requirements:** Linux or WSL2 with cgroup v2 and a systemd user session, tmux, git, and Rust 1.80+ to build.

On WSL2, make sure systemd is on: `/etc/wsl.conf` should contain

```ini
[boot]
systemd=true
```

**1. Install**

```sh
git clone https://github.com/Duioolllll/Vivarium.git
cd Vivarium
cargo install --path crates/vivarium-cli
```

**2. Check your machine**

```sh
vivarium doctor
```

```
cgroup v2               available
delegated (mem/pids/cpu/io) true/true/true/false
memory.reclaim          available
PSI                     available
admission memory        4462788608 bytes (bound by MemAvailable)
tmux                    available
git                     available
inside git repo         available
process control         cgroup v2
daemon socket           available
```

If cgroup delegation is missing, Vivarium falls back to process groups and tells you so here. Values it cannot measure are shown as unavailable, never as 0.

**Or let the setup wizard do it.** `vivarium init` opens a five-step terminal UI: it detects this machine and the agent CLIs on your `PATH` (Codex, OpenCode, Claude Code, Gemini CLI, Copilot, Qwen Code, Cursor, Aider), proposes a resource policy (`conservative`, `balanced` or `performance`), lets you adjust each agent's settings, and shows the config before it writes anything. Add `--start-daemon` to install and start the systemd user service as well. For scripts, use `vivarium init --non-interactive --policy balanced --yes`; `--dry-run` prints the proposed config without saving it.

**3. Start the daemon at login**

```sh
mkdir -p ~/.config/systemd/user
cp crates/vivarium-cli/systemd/vivarium.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now vivarium.service
```

Agents inherit the daemon's `PATH`. A systemd user service gets the user manager's `PATH`, which usually lacks per-user directories such as `~/.local/bin` and `~/.cargo/bin` where agent CLIs and build tools live. Give the service your shell's `PATH` (without Windows `/mnt/` directories on WSL; see [Known limits](#known-limits-in-v01)):

```sh
mkdir -p ~/.config/systemd/user/vivarium.service.d
printf '[Service]\nEnvironment="PATH=%s"\n' \
  "$(printf %s "$PATH" | tr ':' '\n' | grep -v '^/mnt/' | paste -sd: | sed 's/%/%%/g')" \
  > ~/.config/systemd/user/vivarium.service.d/path.conf
systemctl --user daemon-reload
systemctl --user restart vivarium.service
```

The `sed` step doubles `%`, which systemd would otherwise read as a specifier. Directory names that contain `"` or `\` need manual escaping.

**4. Run an agent**

```sh
cd ~/code/my-app
vivarium run codex
vivarium attach <id>       # Ctrl-b d to detach
```

Each agent works in its own git worktree at `.vivarium/worktrees/<id>` on branch `vivarium/<id>`, so parallel agents never write over each other or over your checkout.

## How it works

### Admission: start only what fits

A new agent starts only when its expected memory fits:

$$
A-H-\sum_{i=1}^{n}\max(0,R_i-U_i)\geq R_{\mathrm{new}}
$$

$`A`$ and $`H`$ always come from the same domain. Vivarium evaluates every domain $`d \in D`$: the host and each of the configured slice (`vivarium.slice` by default; settable only in the global config as `slice = "…"`) and its ancestors that has a finite `memory.max` or `memory.high`. The tightest domain sets the effective budget:

$$
B_{\mathrm{eff}}=\min_{d\in D}(A_d-H_d)
$$

$$
B_{\mathrm{eff}}-\sum_{i=1}^{n}\max(0,R_i-U_i)
\geq R_{\mathrm{new}}
$$

This is the first inequality with $`A`$ and $`H`$ taken from the binding domain.

| | Meaning | Source |
|---|---|---|
| $`A_d`$ | memory available now in domain $`d`$ | Host: `MemAvailable`. Cgroup: the lower finite value of `memory.max` and `memory.high`, minus that cgroup's `memory.current`. |
| $`H_d`$ | headroom kept free for you in domain $`d`$ | 15% of the domain's total by default: `MemTotal` for the host, the lower finite value of `memory.max` and `memory.high` for a cgroup. Optional dynamic headroom uses $`H_d=\max(m,\ h\,T_d)+\beta\,T_d\,P`$, where $`m`$ is `headroom_min_mb` in bytes, $`h`$ is `headroom`, $`\beta`$ is `pressure_beta`, $`T_d`$ is the domain's total, and $`P`$ is memory PSI `some avg10` divided by 100 and clamped to 0–1. |
| $`R_i`$ | reservation for a starting or running agent, build, or Docker container | Agent and build history supplies the estimate. A lingering build reserves its measured usage when available. Docker uses the configured container estimate. |
| $`U_i`$ | memory already in use by reservation $`i`$ | Zero for starting agents, `memory.current` for delegated agents and builds, and `docker stats` for containers. Missing usage counts as zero. |
| $`R_{\mathrm{new}}`$ | reservation for a new agent or build | By default, p90 of past runs or 1.5GB without history. The optional estimate settings select a quantile, multiply it by `estimate_gamma`, and apply the floor `estimate_min_mb`. The configured fallback takes the quantile's place when history is empty. |

Counting only the unused portion of each reservation avoids double-counting memory workloads already hold. Decisions happen one at a time and an admitted agent is reserved immediately, so a burst of requests cannot all slip through at once. Everything else waits in a queue, interactive before background. If a required domain's limit or usage cannot be read, new work waits instead of being admitted on host figures alone (fail-closed, reason `domain_metrics_unavailable`); running work is not stopped for measurement failure alone. `vivarium doctor` and admission events report which domain bound the budget. A reservation that could not fit even with nothing else running, larger than $`\min_{d\in D}(T_d-H_d)`$ where $`T_d`$ is the domain's total, is rejected when you run the agent instead of waiting forever.

Dynamic headroom and estimate inflation are off by default. The optional coefficients have yet to be validated against workloads. Headroom settings apply daemon-wide and are read from the global configuration.

When the host is the binding domain, a 16GB machine with 4GB used by the OS leaves 9.6GB for agents after headroom. At 2.5GB per agent, three of six requests start right away and three wait.

Each agent also gets a hard memory cap (2× its estimate by default, `hard_limit_factor`), so a runaway agent hits its own cgroup limit first. This bounds the agent; it is not a guarantee against host-level OOM.

### Build gate: heavy commands take turns

`npm install`, `pnpm install`, `* build`, `* test` and `cargo *` are routed through a small shim. They run once a build slot (by default a quarter of your cores) and memory are free.

The gate never gives up and runs anyway: that is how a crowd of waiting builds turns into a crash. If a build waits longer than 90 seconds it exits with code 75 and a clear message:

```
vivarium: timed out waiting for memory. Run the same command again to keep your place in line (currently #3).
```

Running the same command in the same worktree again keeps its place in line.

Inside a verified delegated agent, build processes run in a separate cgroup under the agent's workload cap. The original command returns the build slot when it exits. If descendants are still running, `top` and `ls` show a lingering build until its cgroup empties. Admission tracks the build's measured memory during that time. The daemon restores live build reservations after a restart.

History records cgroup peak memory and CPU time when available, together with the source of each measurement. The peak includes charged page cache and can be higher than process RSS. Standalone gates, agents without delegation, and older scopes use the process-group fallback. It waits for observable descendants in the same group and uses `wait4` for history. A process that changes groups can escape this fallback, and `wait4` can undercount the peak of a parallel build.

### Under pressure: the right tool for each resource

| Pressure | What Vivarium does, in order |
|---|---|
| Memory | stop admitting new work → cap background agents near their current usage (and reclaim to swap if there is room) → evict |
| CPU | lower background priority → set a CPU quota → pause background build processes |
| Disk I/O | lower I/O weight where supported, otherwise fewer build slots |
| Swap growth | stop admitting new work, then treat it as memory pressure |

Memory pressure is never handled by pausing: a paused process keeps all its memory. Pausing is used only for CPU, and only on build and test processes, never on an agent that is streaming a model response.

When eviction is needed, idle background agents go first, then the largest ones. Interactive sessions go last. Docker memory is left out of this ranking, because stopping an agent does not stop its containers.

Every control Vivarium applies is read back from the cgroup to confirm it took effect. A failed action is retried with backoff; if the target cgroup is gone the action is dropped, and if write access to the agent's cgroup is lost the agent is marked as degraded in `vivarium doctor`. When capping memory keeps failing, Vivarium moves on to eviction instead of retrying forever. Repeated failures are reported as one `enforcement_failed` event with a count.

### Docker: counted, not controlled

Containers belong to the Docker daemon, not to your agent, so Vivarium never limits or stops them. It does count them. Matched `docker run` and `docker compose run` commands are labelled with the agent and gate; for `docker compose up` and `start`, Vivarium picks up the containers that start in that project. The daemon follows Docker events, reconciled with `docker ps`, to track each container by ID, so detached runs and restart-policy restarts are covered. Each running container reserves its configured estimate minus its measured usage from `docker stats`, floored at zero, and the reservation is released when the container stops. Reservations survive a daemon restart.

If Docker cannot be reached, a new Docker command keeps its gate reservation while it runs, and known container reservations are kept until Docker answers again.

### Snapshots: what comes back

Before eviction, the agent's worktree is saved as a commit object under `refs/vivarium/<id>/cp-<n>`. Your branches, history and working tree are not touched.

| Restored | Not restored |
|---|---|
| Tracked files, and untracked files you list in `copy_untracked` | The model's conversation state, running tests, background processes, database changes, external API calls |

`vivarium resume` continues on the current files. Files are only rolled back when you ask for it with `vivarium restore <id> --cp <n>`, and even then the current state is saved first.

### Ownership: three records must agree

Vivarium acts on a process only when its own database record, the tmux session metadata, and `/proc` (start time, cgroup, parent chain) all match. If any of them disagree, for example because a PID was reused, the process is measured but never signalled. After a daemon restart, every agent is re-checked this way before anything is touched.

## Commands

| Command | What it does |
|---|---|
| `vivarium run <agent> [--prio interactive\|background] [--memory-reserve <size>] [--memory-max <size>] [--cpu-max <cores\|%>] [--mode terminal\|stdio\|pty]` | Start an agent in the current repo, or queue it |
| `vivarium exec --agent <agent> --worktree <path> -- <cmd>` | Run a command in place under admission (same PID, no tmux) |
| `vivarium ls` | List agents with state, priority and reason |
| `vivarium top` | Live view: state, memory, CPU, pressure, why it stopped |
| `vivarium attach <id>` | Open the agent's terminal |
| `vivarium stop <id>` | Stop an agent and everything it started |
| `vivarium resume <id>` | Start it again on its current files |
| `vivarium restore <id> --cp <n>` | Save the current state, then roll back to snapshot `n` |
| `vivarium gate --class build -- <cmd>` | Run a command through the build gate (used by the shims) |
| `vivarium event <type>` | Report agent state from a hook |
| `vivarium events --follow` | Stream events as JSONL |
| `vivarium doctor` | Check what this machine supports |
| `vivarium init` | Set up this machine with a terminal wizard: policy, agents, config, optional systemd service |
| `vivarium config [--edit]` | Show the effective config with where each value comes from, or edit the global config (checked before it is saved) |
| `vivarium daemon` | Run the daemon in the foreground |

### Agent states

| State | Meaning |
|---|---|
| `Queued` | Waiting for memory |
| `Starting` | Admitted; worktree and terminal are being prepared (memory is already reserved) |
| `Running` | Working |
| `Gated` | Waiting for a build slot |
| `WaitingInput` | Needs you |
| `Idle` | Finished its turn |
| `Throttled` | Slowed down under pressure |
| `Evicted` | Stopped for memory, snapshot saved, back in the queue |
| `Error` | Exited with an error |
| `Done` | Finished; worktree kept |

A build that has exited but left processes running is shown next to its agent as a lingering build, with its measured memory, until those processes exit.

### Supported agents

| Agent | Status |
|---|---|
| Codex | L2 verified on the real CLI (0.172.0): headless execution, structured events, session id, resume continuity, cancellation, exit codes. In terminal mode, state also comes from its `notify` hook, set in the worktree only; your Codex config is never modified |
| Claude Code | L2 verified on the real CLI (2.1.339): headless stream-json parsing, session id, resume continuity, cancellation, exit codes |
| Gemini CLI | Terminal mode verified at idle (tree contained, limits, stop, restart). Headless is blocked: not logged in on the verification host |
| OpenCode | Partial: terminal idle verified; headless events parse and the session id is located, but no provider is connected on the verification host (free-model limit), so real turns are unverified |
| Copilot | L2 verified on the real CLI (1.0.124 banner / 1.0.123 session): headless execution, structured events, session id, resume continuity, cancellation, exit codes |
| Qwen Code | Terminal mode verified at idle. Headless blocked: no auth type configured on the verification host |
| Cursor | Terminal mode verified at idle. Headless blocked: not logged in on the verification host |
| Aider | Terminal mode verified at idle. Headless blocked: no API key on the verification host. Aider has no structured output or session id upstream |
| Any other terminal CLI | Add `[agents.<name>]` with `cmd = "..."` (generic adapter: L1 resource control only) |

"Verified" above describes the real CLI's own protocol (checked against Vivarium's adapter parsers). Vivarium does not yet track provider session ids or resume provider sessions itself; that is planned after v0.2.

Every agent gets the same admission, build gate, pressure handling, snapshots and clean stops. For every agent, Vivarium reads the tmux pane: a recognised approval prompt shows as `WaitingInput`, and no activity for a while shows as `Idle`. Any agent's own hooks can report states with `vivarium event`.

## Configuration

Global settings live in `~/.config/vivarium/vivarium.toml`. A repo can override them in `.vivarium/vivarium.toml`.

At launch, including after queueing or `vivarium resume`, Vivarium checks the saved agent command and hooks against the current global configuration and built-in defaults. If either differs or the agent definition was removed, the launch fails with `provider_changed`. Restore the previous trusted definition or start a new agent to use the updated command or hooks. Resuming continues to use the agent's saved resource settings.

```toml
slice = "vivarium.slice"     # workload slice name (global config only)

[admission]
headroom = 0.15              # share of each memory domain kept free for you
dynamic_headroom = false
headroom_min_mb = 0
pressure_beta = 0.0
default_estimate_mb = 1500   # estimate for an agent with no history
estimate_quantile = 0.90
estimate_gamma = 1.0
estimate_min_mb = 0
max_agents = 8
hard_limit_factor = 2.0      # memory cap = estimate x 2

[pressure.memory]
psi_some_avg10 = 10          # stop admitting new work
psi_full_avg10 = 5           # start evicting

[pressure.cpu]
psi_some_avg10 = 40          # pause background builds
thaw_after_s = 30

[gate.build]
tokens = "auto"              # max(1, cores / 4)
max_wait_s = 90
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

`fail_open = true` in `[gate.build]` is rejected on purpose.

## Integrations

Anything can drive Vivarium over its local socket at `$XDG_RUNTIME_DIR/vivarium.sock` (newline-delimited JSON-RPC 2.0), or follow its event stream:

```sh
vivarium events --follow
```

```json
{"ts":"2026-12-07T10:52:03+09:00","agent":"a3f2","type":"state","from":"Running","to":"Evicted","reason":"memory_psi_full","mem_mb":2140,"snapshot":"cp-1"}
```

Event types include `state`, `build_lingering` and `enforcement_failed`.

The socket only accepts connections from your own user. Ordinary requests and long-lived sessions (gate waits, `events --follow`, `attach`) have separate pools of 32 connections each, so a pile of waiting builds can never lock out `vivarium ls`. A client must send its first request within 5 seconds, ordinary connections close after 30 seconds idle, and request lines are capped at 128 KiB. When a pool is full the daemon answers `vivarium daemon is busy, retry`; the gate retries automatically within its wait limit.

## FAQ

**Does it work on macOS or Windows?**
Not yet. Linux and WSL2 today. macOS is planned with weaker enforcement, since it has no cgroups.

**Does it control Docker containers?**
No. It counts their memory in admission and leaves them to Docker. See [Docker: counted, not controlled](#docker-counted-not-controlled).

**Will an agent fail when a build is told to wait?**
The gate exits with 75 (`EX_TEMPFAIL`) and a message telling the agent to retry. Retrying keeps its place in line.

**What happens if the daemon crashes?**
Agents keep running. When the daemon comes back it re-verifies each one before taking control again.

**Can I see why an agent was stopped?**
Yes. `vivarium top` and `vivarium ls` show the reason, and every state change is in `vivarium events`.

## Contributing

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -- --ignored   # real cgroups, gate and Docker; needs a systemd user session
```

The workspace has six crates: `vivarium-core` (scheduling logic, no I/O), `vivarium-sys` (Linux platform layer), `vivarium-daemon` (socket API, SQLite, scheduler loop), `vivarium-providers` (per-CLI adapters), `vivarium-mock-agent` (test agent) and `vivarium-cli` (the `vivarium` binary). The design document is in [`docs/design`](docs/design/vivarium-resource-scheduler.md) (Korean).

---

## Notice

- **Early release.** v0.1 is the first release. Commands, configuration and the socket API may change before 1.0. Do not rely on it as the only safeguard for work you cannot afford to lose; commit your work as usual.
- **Platform coverage.** Tested on WSL2 (kernel 6.18, tmux 3.6, systemd user session). Other Linux distributions are expected to work but have not been tested yet. On WSL2 the I/O controller is not delegated, so disk pressure is handled with fewer build slots only, and memory pressure on the Windows host side is not visible.
- **One benchmark so far.** The [v0.1 release notes](https://github.com/Duioolllll/Vivarium/releases/tag/v0.1) include one end-to-end run on a WSL2 host: six agents in a 2560 MiB slice with no swap. Without Vivarium, at most 4 of 6 finished; the others were killed when memory ran out. With Vivarium, 6 of 6 finished with no OOM kills, and took longer because agents waited in the queue. This is one synthetic workload on one host, not a guarantee that OOM kills are prevented. Each control mechanism was also measured on its own ([results](docs/spike-results/003-ownership-resource.md)). No comparison with other schedulers has been published.
- **Known gaps.** Desktop notifications for `WaitingInput` are not implemented yet. Idle dev server detection is not implemented, so memory response goes from throttling straight to eviction. Docker tracking was tested with native Docker on WSL2 only; Docker Desktop and remote Docker endpoints are untested.
- **Optional tuning is unvalidated.** Dynamic headroom (`dynamic_headroom`, `pressure_beta`) and estimate inflation (`estimate_quantile`, `estimate_gamma`) are off by default. Their coefficients have not been validated against real workloads yet.
- **No long-running stress test yet.** v0.1 was checked with the test suite, real-cgroup tests and a smoke run ([release notes](https://github.com/Duioolllll/Vivarium/releases/tag/v0.1)). Long-running stress tests have not been run yet.
- **License.** Vivarium is licensed under the [Apache License 2.0](LICENSE).

### Known limits in v0.1

- **WSL `PATH` shims.** At each agent launch the daemon scans every directory on its own `PATH` and writes a shim for each matching executable — with the default `* build` and `* test` patterns, every executable it finds. A daemon started from an interactive WSL shell usually has Windows directories under `/mnt/c` on its `PATH`, and checking thousands of files there is slow. On one WSL2 host this meant 6,822 shims and about 21 s per agent start, against about 1,370 shims and 0.6 s with the `/mnt/` directories removed. Start the daemon with a `PATH` that leaves out `/mnt/` but keeps the Linux directories your agents need (step 3 shows this for the systemd service). The trade-off: Windows executables such as `dotnet.exe` are then neither found nor build-gated inside agents. Limiting the scan is not yet implemented (scan cache planned, D59/D90).
- **Reservations outliving a capacity drop.** If admission capacity drops after an agent has queued — e.g. because a cgroup limit was lowered — the reservation is neither rejected nor failed: the agent stays `Queued`, keeps its place in line, and shows the reason `reservation_exceeds_capacity (Reservation of … MiB exceeds admission capacity of … MiB. Lower memory_reserve_mb, raise the cgroup memory limit, or reduce headroom.)`. It can be admitted again only when capacity allows; stop it with `vivarium stop <id>` if you do not want to keep waiting.
- **Docker daemons are told apart by socket, not by identity.** Vivarium recognises a Docker daemon by the socket or context it reaches it through. If the context or socket a tracked container was started through later reaches a different daemon while the container still runs (for example a repointed context or socket symlink), that daemon's container list does not include it. For a daemon on this host, Vivarium keeps the reservation while the container's cgroup is still populated. For containers whose cgroups are not visible here (remote daemons, Docker Desktop's VM) or that use a custom cgroup parent, the reservation can be released early, and a replacement daemon that lists a container with the same full ID can stop the charge. In the other direction, the same container can occasionally be charged twice after such a switch. Identifying daemons by their ID is planned for v0.2.
- **Stopping a starting agent.** `vivarium stop` on a `Starting` agent does not interrupt the launch step already running — shim installation included, because cancellation is checked only between launch steps. The stop takes effect when that step finishes. With Windows directories on a WSL daemon's `PATH` this took up to about 17 s in our measurements, against well under a second with a trimmed `PATH`; the daemon gives each stop request up to 240 s, and by default the CLI waits up to 270 s for the reply (`VIVARIUM_RPC_TIMEOUT_SECS` can raise this, `0` disables it). If the CLI stops waiting, the stop stays recorded in the daemon.
