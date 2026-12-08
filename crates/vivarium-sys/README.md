# Linux platform

Construct `LinuxPlatform::new(runtime_dir)` with a short private runtime path, for example a subdirectory of `$XDG_RUNTIME_DIR`. Keep this path stable across daemon restarts. Binary entrypoints using this constructor must dispatch `vivarium_sys::pane_entrypoint()` before normal CLI argument parsing. Embedders can supply the standalone `vivarium-pane` executable with `LinuxPlatform::with_pane_executable`.

Use `worktree::create` before launch. `launch_agent` returns an ownership record for the daemon to persist and pass to `register_ownership`. `launch_agent_with_registration` accepts a callback to persist the record before the pane can run the workload. After a daemon restart, register the persisted records and use `audit` or `check_ownership` to inspect them. Control always rechecks the SQLite record against the runtime evidence, tmux session and procfs. Attach with `tmux -S <record.tmux_socket> attach-session -t <record.tmux_session>`.

`worktree::snapshot` returns a checkpoint number. `worktree::restore` returns the number of the checkpoint that it saved immediately before applying the requested one. Both operate in the agent's linked worktree. The snapshot keeps the staged tree and includes files selected by `copy_untracked`. Restore applies Git's file updates and restores the captured index. The checkpoint remains accessible if an update fails.

`doctor::detect()` inspects the host and user manager without writing to cgroups. In process-group fallback, current memory is the sum of resident pages for live descendants. Shared pages can be counted more than once. Fallback CPU time and process count describe the processes present at the time of the sample. Memory peaks, swap usage, OOM counters and per-agent PSI are unavailable in this mode.

The delegated freezer moves verified descendants into a child cgroup and keeps the main workload runnable. New descendants started directly by the main process initially inherit its cgroup. An additional freeze call will move those descendants. The dedicated pane reaps detached descendants across both modes. If the pane dies prematurely or evidence disagrees, the daemon can report the remaining processes through its audit.

## Verification

Run from the workspace root:

```sh
cargo test -p vivarium-sys
cargo test -p vivarium-sys --test platform -- --ignored --nocapture
cargo clippy -p vivarium-sys -- -D warnings
```

The ignored tests require tmux and Python 3. For delegated tests, the user systemd manager must be running with memory, CPU and pids delegation. Each delegated test creates a uniquely named transient `agent-vivarium-test-*.scope` with `Delegate=yes` in `vivarium.slice`. The fixture stops the scope on exit, including when an assertion fails. Tests use private temporary runtime directories and Git repositories.
