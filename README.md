<p align="center">
  <img src="./assets/banner.png" alt="Vivarium" width="100%">
</p>

<p align="center"><b>OS-level resource scheduling for AI coding agents.</b></p>

<p align="center">
  <b>English</b> · <a href="README.ko.md">한국어</a> · <a href="README.ja.md">日本語</a> · <a href="README.zh-CN.md">简体中文</a>
</p>

I built Vivarium after repeatedly running out of memory while running coding agents in parallel on WSL2.

Vivarium is a Rust daemon for Linux and WSL2. It reserves memory before launching agents, queues work that cannot fit, and controls managed processes using cgroup v2 and Linux pressure metrics (PSI). It works below the agent rather than relying on prompt instructions or an agent deciding to free memory.

## Features

- **Memory-aware scheduling:** start or queue agents based on available memory and existing reservations.
- **Build gating:** limit concurrent builds, installs and tests.
- **Resource control:** prioritise interactive agents and limit background workloads under pressure.
- **Recovery:** save Git worktree checkpoints before memory-driven eviction and restart agents on their files.
- **Monitoring:** view memory, CPU and agent states in a terminal UI.

## Quick start

Requires Linux or WSL2 with cgroup v2, a systemd user session, tmux, Git and Rust 1.80+.

```sh
git clone https://github.com/Duioolllll/Vivarium.git
cd Vivarium
cargo install --path crates/vivarium-cli --locked
vivarium init --start-daemon
vivarium doctor
```

On WSL2, enable systemd first. If an agent CLI is missing from the daemon's PATH, see the [setup and PATH guide](docs/reference.md#quick-start).

From a Git repository:

```sh
vivarium run codex
vivarium attach <id>    # Ctrl-b d to detach
vivarium top
```

`run` prints the agent ID. Each agent uses a separate Git worktree.

| Agent | Support |
|---|---|
| Codex | Resource control and state hook |
| OpenCode | Resource control |
| Claude Code / Gemini CLI | CLI launch and resource control; dedicated state hooks planned |

## Benchmark

Six synthetic workloads on WSL2, with a 2.5 GiB cgroup limit and no swap:

| | Completed | OOM kills |
|---|---:|---|
| Without Vivarium | At most 4/6 | Yes |
| With Vivarium | 6/6 | 0 |

Scheduling increased total completion time because workloads waited in the queue. This is a synthetic workload on one host, not a guarantee against OOM. See the [v0.1 release notes](https://github.com/Duioolllll/Vivarium/releases/tag/v0.1) for measurements and test conditions.

## Commands

| Command | Action |
|---|---|
| `vivarium init` | Configure the daemon |
| `vivarium run <agent>` | Start or queue an agent |
| `vivarium exec --agent <agent> --worktree <path> -- <cmd>` | Run a command in place under admission (same PID) |
| `vivarium attach <id>` | Open its terminal |
| `vivarium top` / `vivarium ls` | Monitor agents |
| `vivarium stop <id>` | Stop an agent |
| `vivarium resume <id>` | Restart on current files |
| `vivarium restore <id> --cp <n>` | Restore a file checkpoint |
| `vivarium config --edit` | Edit global settings |

## Limitations

- Only agents launched through Vivarium are managed. It does not automatically take over existing sessions.
- Vivarium does not track or resume provider (model) sessions yet. Some features in the v0.2 design documents are not implemented; see the [technical reference](docs/reference.md).
- Checkpoints save tracked files and explicitly configured untracked files, not RAM or model conversation state.
- Docker memory is accounted for, not controlled. Remote Docker, Docker Desktop and endpoint changes have accounting limitations.
- Full cgroup enforcement requires delegation. WSL2 is the tested platform; long-running stress testing is still pending.

## Documentation

[Technical reference](docs/reference.md) · [Configuration](docs/reference.md#configuration) · [Known limits](docs/reference.md#known-limits-in-v01) · [Design (Korean)](docs/design/vivarium-resource-scheduler.md)

Vivarium is an early release. Feedback and reproducible issue reports are welcome.

[Apache License 2.0](LICENSE)
