# Vivarium CLI

A per-user daemon on Linux or WSL2 that runs coding agents in git worktrees and manages memory reservations and the build queue. Install with `cargo install --path crates/vivarium-cli`, then run `vivarium doctor` to check cgroup delegation, PSI, tmux and git.

`vivarium daemon` runs in the foreground. To start it at login, copy the [user service](systemd/vivarium.service) to `~/.config/systemd/user/vivarium.service`, then run `systemctl --user daemon-reload` and `systemctl --user enable --now vivarium.service`. The daemon accepts newline-delimited JSON-RPC 2.0 requests on `$XDG_RUNTIME_DIR/vivarium.sock`.

| Command | What it does |
| --- | --- |
| `vivarium run codex --prio background` | Start an agent in the current git repository, or queue it. The default priority is `interactive`. |
| `vivarium ls` | Show agent ID, state, priority and reason. |
| `vivarium top` | Live memory, CPU, pressure type and reason. Press `q` to quit. |
| `vivarium attach <id>` | Attach this terminal to the agent. Detach with tmux's default `Ctrl-b d`. |
| `vivarium gate --class build -- cargo test` | Reserve a token and memory, then run the command. On timeout it exits with 75; retrying the same command in the same worktree keeps its place in line. |
| `vivarium event <type>` | Send a state signal from inside an agent. The agent is identified by `VIVARIUM_AGENT_ID`. |
| `vivarium events --follow` | Print stored and new events as JSONL. |
| `vivarium stop <id>` | Stop a verified agent and all its descendants. |
| `vivarium resume <id>` | Resume the agent on its current worktree, through admission. |
| `vivarium restore <id> --cp <n>` | Archive a stopped agent's current worktree as a new checkpoint, then restore checkpoint `n`. |
| `vivarium doctor` | Check resource control support, tmux, git and the daemon connection. |

Configuration is read from `$XDG_CONFIG_HOME/vivarium/vivarium.toml` (default `~/.config/vivarium/vivarium.toml`) and the repository's `.vivarium/vivarium.toml`. Agent definitions and host-wide settings belong in the global config. A repository can add build and Docker match patterns, shorten the build gate wait, increase the Docker reserve, set higher memory reservation floors or stricter memory and CPU caps for known agents, and select relative paths to copy without parent traversal. Other repository settings raise a config error. CLI resource flags take precedence. The SQLite store defaults to `~/.local/state/vivarium/vivarium.sqlite3`.

`run` prepends shims to the agent's PATH. The Codex notify hook is written to the agent worktree's config and applied with `-c` at launch. Worktrees created by the CLI live at `.vivarium/worktrees/<id>` in the original repository.

To use OpenCode, add this to the global config and run `vivarium run opencode`:

```toml
[agents.opencode]
cmd = "opencode"
```
