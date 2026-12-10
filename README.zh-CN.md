<p align="center">
  <img src="./assets/banner.png" alt="Vivarium" width="100%">
</p>




<p align="center"><b>在一台机器上运行更多 AI 编程智能体，并配合内存准入与干净停止。</b></p>

<p align="center">
  <a href="#quick-start">快速开始</a> ·
  <a href="#how-it-works">工作原理</a> ·
  <a href="#commands">命令</a> ·
  <a href="#configuration">配置</a> ·
  <a href="#faq">FAQ</a>
</p>

<p align="center">
  <a href="README.md">English</a> ·
  <a href="README.ko.md">한국어</a> ·
  <a href="README.ja.md">日本語</a> ·
  <b>简体中文</b>
</p>

---

编程智能体在云端思考，但构建、安装和测试都在你的笔记本上进行。同时运行多个智能体时内存会耗尽：OOM killer 会随机终止某个进程，或者整个桌面都会卡住。

Vivarium 是一个小型守护进程，它为你运行智能体。它只在有足够空间时才启动智能体，让繁重的构建排队等待，在内存紧张时减慢或停止后台智能体，并在停止任何内容之前保存其工作成果。你的智能体无需知道它的存在。

```sh
vivarium run codex                     # starts now, or waits for room
vivarium run codex --prio background   # yields to the sessions you're watching
vivarium top                           # who is running, how much they use, why something stopped
```

<a id="why-vivarium"></a>

## 为什么选择 Vivarium

- **无需修改智能体。** 无需 MCP 服务器，无需提示词指令，也无需记住包装脚本。Vivarium 启动智能体并控制其整个进程树。
- **你的桌面保持响应。** 新智能体和繁重构建会等待准入，而不是一拥而上。交互式会话优先。准入能降低主机内存压力，但并不保证主机永远不会内存耗尽。
- **一个内存预算。** 智能体、其构建（包括构建遗留的进程）以及它们启动的 Docker 容器都计入同一个准入预算。预留量只计算未使用部分，因此已在使用的内存不会被重复计数；无法测量的使用量按零计算。
- **内存驱逐前先快照工作。** 在因内存原因停止智能体之前，会把其工作树保存为提交快照（已跟踪文件加上列出的未跟踪文件；模型的对话状态不会恢复）。之后它会回到队列，并在有空间时恢复。
- **它只操作自己启动的进程。** 只有三份独立记录一致表明某个进程属于 Vivarium 时，才会控制该进程。其他一切都不会被触碰。
- **委派路径上的干净停止。** 停止智能体会结束其整个 cgroup 进程树；已对八个内置 CLI 的空闲状态以及 `exec`/DaemonSpawn 工作负载进行验证。在进程组回退路径上，改变进程组的进程可以逃逸（见已知限制）。

<a id="quick-start"></a>

## 快速开始

**要求：** 带有 cgroup v2 和 systemd 用户会话的 Linux 或 WSL2、tmux、git，以及用于构建的 Rust 1.80+。

在 WSL2 上，请确保 systemd 已启用：`/etc/wsl.conf` 应包含

```ini
[boot]
systemd=true
```

**1. 安装**

```sh
git clone https://github.com/Duioolllll/Vivarium.git
cd Vivarium
cargo install --path crates/vivarium-cli
```

**2. 检查你的机器**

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

如果缺少 cgroup 委派，Vivarium 会回退到进程组，并在此处告知你。无法测量的值会显示为 unavailable，而绝不会显示为 0。

**或者让安装向导来完成。** `vivarium init` 会打开一个五步终端界面：它会检测这台机器和你 `PATH` 中的智能体 CLI（Codex、OpenCode、Claude Code、Gemini CLI、Copilot、Qwen Code、Cursor、Aider），提出一个资源策略（`conservative`、`balanced` 或 `performance`），让你调整每个智能体的设置，并在写入任何内容之前显示配置。添加 `--start-daemon` 还可以安装并启动 systemd 用户服务。对于脚本，可以使用 `vivarium init --non-interactive --policy balanced --yes`；`--dry-run` 会打印提议的配置而不保存。

**3. 在登录时启动守护进程**

```sh
mkdir -p ~/.config/systemd/user
cp crates/vivarium-cli/systemd/vivarium.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now vivarium.service
```

智能体会继承守护进程的 `PATH`。systemd 用户服务会获得用户管理器的 `PATH`，其中通常缺少智能体 CLI 和构建工具所在的按用户划分的目录，例如 `~/.local/bin` 和 `~/.cargo/bin`。请为该服务设置你 shell 的 `PATH`（在 WSL 上不包含 Windows 的 `/mnt/` 目录；参见[已知限制](#known-limits-in-v01)）：

```sh
mkdir -p ~/.config/systemd/user/vivarium.service.d
printf '[Service]\nEnvironment="PATH=%s"\n' \
  "$(printf %s "$PATH" | tr ':' '\n' | grep -v '^/mnt/' | paste -sd: | sed 's/%/%%/g')" \
  > ~/.config/systemd/user/vivarium.service.d/path.conf
systemctl --user daemon-reload
systemctl --user restart vivarium.service
```

`sed` 步骤会将 `%` 双写，因为 systemd 否则会将其读取为说明符。包含 `"` 或 `\` 的目录名需要手动转义。

**4. 运行智能体**

```sh
cd ~/code/my-app
vivarium run codex
vivarium attach <id>       # Ctrl-b d to detach
```

每个智能体都在其自己的 git 工作树中工作，路径为 `.vivarium/worktrees/<id>`，分支为 `vivarium/<id>`，因此并行运行的智能体永远不会相互覆盖，也不会覆盖你的检出目录。

<a id="how-it-works"></a>

## 工作原理

<a id="admission-start-only-what-fits"></a>

### 准入：只启动能放得下的内容

只有当新智能体的预期内存能放得下时，它才会启动：

$$
A-H-\sum_{i=1}^{n}\max(0,R_i-U_i)\geq R_{\mathrm{new}}
$$

$`A`$ 和 $`H`$ 始终来自同一域。Vivarium 会评估每个域 $`d \in D`$：主机，以及已配置的 slice（默认为 `vivarium.slice`；只能在全局配置中用 `slice = "…"` 修改）及其祖先中具有有限 `memory.max` 或 `memory.high` 的那些域。最严格的域决定有效预算：

$$
B_{\mathrm{eff}}=\min_{d\in D}(A_d-H_d)
$$

$$
B_{\mathrm{eff}}-\sum_{i=1}^{n}\max(0,R_i-U_i)
\geq R_{\mathrm{new}}
$$

这就是第一个不等式，其中 $`A`$ 和 $`H`$ 取自约束域。

| | 含义 | 来源 |
|---|---|---|
| $`A_d`$ | 域 $`d`$ 当前可用的内存 | 主机：`MemAvailable`。Cgroup：`memory.max` 与 `memory.high` 中较低的有限值，减去该 cgroup 的 `memory.current`。 |
| $`H_d`$ | 在域 $`d`$ 中为你保留的空闲余量 | 默认情况下为该域总量的 15%：主机为 `MemTotal`，cgroup 为 `memory.max` 与 `memory.high` 中较低的有限值。可选的动态余量使用 $`H_d=\max(m,\ h\,T_d)+\beta\,T_d\,P`$，其中 $`m`$ 是以字节为单位的 `headroom_min_mb`，$`h`$ 是 `headroom`，$`\beta`$ 是 `pressure_beta`，$`T_d`$ 是该域的总量，$`P`$ 是内存 PSI `some avg10` 除以 100 并钳制到 0–1 的结果。 |
| $`R_i`$ | 正在启动或正在运行的智能体、构建或 Docker 容器的预留量 | 智能体和构建历史提供估算值。持续存在的构建在可用时会预留其测量的用量。Docker 使用已配置的容器估算值。 |
| $`U_i`$ | 预留 $`i`$ 已占用的内存 | 正在启动的智能体为零，已委派的智能体和构建为 `memory.current`，容器为 `docker stats`。缺少的用量按零计。 |
| $`R_{\mathrm{new}}`$ | 新智能体或构建的预留量 | 默认情况下为过去运行的 p90，没有历史时为 1.5GB。可选的估算设置会选择一个分位数，将其乘以 `estimate_gamma`，并应用下限 `estimate_min_mb`。当历史为空时，已配置的回退值将取代分位数。 |

只计算每个预留量中未使用的部分，可以避免重复计算工作负载已经占用的内存。决策逐一进行，被准入的智能体会立即预留，因此一波请求不会全部同时通过。其他一切都在队列中等待，交互式优先于后台。如果无法读取必需域的限制或使用量，新的工作会等待，而不是仅凭主机数值获准（fail-closed，原因 `domain_metrics_unavailable`）；仅因测量失败不会停止正在运行的工作。`vivarium doctor` 和准入事件会报告哪个域约束了预算。如果某个预留量即使在没有其他任何内容运行的情况下也放不下——即大于 $`\min_{d\in D}(T_d-H_d)`$，其中 $`T_d`$ 是该域的总量——那么在你运行该智能体时就会被拒绝，而不会无限期等待。

动态余量和估算膨胀默认关闭。这些可选系数尚未针对实际工作负载进行验证。余量设置适用于整个守护进程，并从全局配置中读取。

当主机是约束域时，一台操作系统占用 4GB 的 16GB 机器在扣除余量后还剩 9.6GB 可供智能体使用。按每个智能体 2.5GB 计算，六个请求中有三个会立即启动，另外三个等待。

每个智能体还会获得一个硬性内存上限（默认为其估算值的 2×，`hard_limit_factor`）。因此失控的智能体会先撞上自己的 cgroup 上限。这限制的是智能体，并不保证主机不会发生 OOM。

<a id="build-gate-heavy-commands-take-turns"></a>

### 构建门禁：繁重命令轮流执行

`npm install`、`pnpm install`、`* build`、`* test` 和 `cargo *` 会通过一个小型垫片路由。它们只有在构建槽位（默认为你核心数的四分之一）和内存都空闲时才会运行。

门禁绝不会放弃等待然后直接运行：大量等待的构建正是这样变成崩溃的。如果构建等待超过 90 秒，它会以代码 75 退出，并给出一条明确的消息：

```
vivarium: timed out waiting for memory. Run the same command again to keep your place in line (currently #3).
```

在同一工作树中再次运行同一命令可以保留其排队位置。

在一个已验证的已委派智能体内部，构建进程会在智能体工作负载上限下、一个单独的 cgroup 中运行。原始命令退出时，构建槽位会被释放。如果子进程仍在运行，`top` 和 `ls` 会显示一个持续存在的构建，直到其 cgroup 为空。在此期间，准入逻辑会跟踪该构建测量到的内存。守护进程在重启后会恢复仍在进行的构建预留。

历史在可用时会记录 cgroup 的峰值内存和 CPU 时间，以及每项测量的来源。峰值包括计入 cgroup 的页缓存，可能高于进程 RSS。独立门禁、没有委派的智能体以及较旧的作用域使用进程组回退。它会等待同一组内可观察的后代进程，并使用 `wait4` 记录历史。改变进程组的进程可以逃脱这个回退，而 `wait4` 可能会低估并行构建的峰值。

<a id="under-pressure-the-right-tool-for-each-resource"></a>

### 压力之下：为每种资源选择合适的工具

| 压力 | Vivarium 按顺序采取的操作 |
|---|---|
| 内存 | 停止准入新工作 → 将后台智能体上限限制在接近其当前用量处（如果有空间则回收到交换区）→ 驱逐 |
| CPU | 降低后台优先级 → 设置 CPU 配额 → 暂停后台构建进程 |
| 磁盘 I/O | 在支持的地方降低 I/O 权重，否则减少构建槽位 |
| 交换区增长 | 停止准入新工作，然后将其作为内存压力处理 |

内存压力绝不会通过暂停来处理：被暂停的进程会保留其全部内存。暂停只用于 CPU，并且只针对构建和测试进程，绝不会针对正在流式接收模型响应的智能体。

需要驱逐时，先驱逐空闲的后台智能体，然后是占用最大的那些。交互式会话最后处理。Docker 内存不参与此排名，因为停止智能体并不会停止其容器。

Vivarium 施加的每个控制都会从 cgroup 回读，以确认是否已生效。失败的操作会以退避策略重试；如果目标 cgroup 已不存在，该操作会被放弃；如果失去了对智能体 cgroup 的写权限，该智能体会在 `vivarium doctor` 中被标记为已降级。当内存上限限制持续失败时，Vivarium 会转而进行驱逐，而不是无限重试。重复失败会作为一个带有计数的 `enforcement_failed` 事件报告。

<a id="docker-counted-not-controlled"></a>

### Docker：计数，但不控制

容器属于 Docker 守护进程，而不是你的智能体，因此 Vivarium 永远不会限制或停止它们。但它会计数它们。匹配的 `docker run` 和 `docker compose run` 命令会标注智能体和门禁；对于 `docker compose up` 和 `start`，Vivarium 会接管在该项目中启动的容器。守护进程会跟踪 Docker 事件，并与 `docker ps` 对账，按 ID 跟踪每个容器，因此分离运行和重启策略重启都被覆盖。每个运行中的容器会预留其已配置的估算值减去其从 `docker stats` 测量到的用量（下限为零），当容器停止时预留会被释放。预留可以在守护进程重启后保留。

如果无法连接到 Docker，新的 Docker 命令在运行期间会保留其门禁预留，已知的容器预留也会保留，直到 Docker 再次响应。

<a id="snapshots-what-comes-back"></a>

### 快照：哪些内容会恢复

在驱逐之前，智能体的工作树会被保存为 `refs/vivarium/<id>/cp-<n>` 下的一个提交对象。你的分支、历史和工作树都不会被触碰。

| 恢复的内容 | 不恢复的内容 |
|---|---|
| 已跟踪文件，以及你在 `copy_untracked` 中列出的未跟踪文件 | 模型的对话状态、正在运行的测试、后台进程、数据库变更、外部 API 调用 |

`vivarium resume` 会在当前文件上继续工作。只有当你使用 `vivarium restore <id> --cp <n>` 请求时，文件才会被回滚，而且即使如此，也会先保存当前状态。

<a id="ownership-three-records-must-agree"></a>

### 所有权：三份记录必须一致

Vivarium 只在自己的数据库记录、tmux 会话元数据以及 `/proc`（启动时间、cgroup、父进程链）全部匹配时才会操作某个进程。如果其中任何一项不一致，例如 PID 被复用，该进程只会被测量，而绝不会被发送信号。守护进程重启后，每个智能体都会在触碰任何内容之前以这种方式重新检查。

<a id="commands"></a>

## 命令

| 命令 | 功能 |
|---|---|
| `vivarium run <agent> [--prio interactive\|background] [--memory-reserve <大小>] [--memory-max <大小>] [--cpu-max <核数\|%>] [--mode terminal\|stdio\|pty]` | 在当前仓库中启动智能体，或将其排队 |
| `vivarium exec --agent <agent> --worktree <path> -- <cmd>` | 在准入下以相同 PID 原地运行命令（无 tmux） |
| `vivarium ls` | 列出智能体及其状态、优先级和原因 |
| `vivarium top` | 实时视图：状态、内存、CPU、压力、停止原因 |
| `vivarium attach <id>` | 打开智能体的终端 |
| `vivarium stop <id>` | 停止智能体及其启动的一切 |
| `vivarium resume <id>` | 在其当前文件上再次启动它 |
| `vivarium restore <id> --cp <n>` | 保存当前状态，然后回滚到快照 `n` |
| `vivarium gate --class build -- <cmd>` | 通过构建门禁运行命令（由垫片使用） |
| `vivarium event <type>` | 从钩子报告智能体状态 |
| `vivarium events --follow` | 以 JSONL 形式流式输出事件 |
| `vivarium doctor` | 检查这台机器支持什么 |
| `vivarium init` | 使用终端向导设置这台机器：策略、智能体、配置、可选的 systemd 服务 |
| `vivarium config [--edit]` | 显示生效配置及每个值的来源，或编辑全局配置（保存前会检查） |
| `vivarium daemon` | 在前台运行守护进程 |

<a id="agent-states"></a>

### 智能体状态

| 状态 | 含义 |
|---|---|
| `Queued` | 等待内存 |
| `Starting` | 已准入；正在准备工作树和终端（内存已预留） |
| `Running` | 正在工作 |
| `Gated` | 等待构建槽位 |
| `WaitingInput` | 需要你处理 |
| `Idle` | 已完成本轮任务 |
| `Throttled` | 在压力下已减速 |
| `Evicted` | 因内存被停止，快照已保存，回到队列 |
| `Error` | 以错误退出 |
| `Done` | 已完成；工作树保留 |

一个已经退出但仍留有进程运行的构建，会在其智能体旁边显示为持续存在的构建，并显示其测量到的内存，直到那些进程退出。

<a id="supported-agents"></a>

### 支持的智能体

| 智能体 | 状态 |
|---|---|
| Codex | 已在真实 CLI 上验证 L2（0.172.0）：无头执行、结构化事件、会话 ID、恢复连续性、取消、退出码。在终端模式下，状态还来自仅设置在工作树中的 `notify` 钩子；你的 Codex 配置不会被修改 |
| Claude Code | 已在真实 CLI 上验证 L2（2.1.339）：无头 stream-json 解析、会话 ID、恢复连续性、取消、退出码 |
| Gemini CLI | 已验证终端模式空闲状态（进程树包含、限制、停止、重启）。无头模式被阻断：验证主机上未登录 |
| OpenCode | 部分验证：终端空闲已验证。无头事件解析和会话 ID 位置已确认，但验证主机上没有连接的提供商（免费模型上限），因此真实回合尚未验证 |
| Copilot | 已在真实 CLI 上验证 L2（横幅 1.0.124／会话 1.0.123）：无头执行、结构化事件、会话 ID、恢复连续性、取消、退出码 |
| Qwen Code | 已验证终端模式空闲状态。无头模式被阻断：验证主机上未配置认证类型 |
| Cursor | 已验证终端模式空闲状态。无头模式被阻断：验证主机上未登录 |
| Aider | 已验证终端模式空闲状态。无头模式被阻断：验证主机上没有 API 密钥。Aider 上游没有结构化输出和会话 ID |
| 任何其他终端 CLI | 添加带 `cmd = "..."` 的 `[agents.<name>]`（通用适配器：仅 L1 资源控制） |

上表中的“已验证”指用 Vivarium 适配器的解析器检查了真实 CLI 自身的协议。Vivarium 目前还不会自行跟踪提供方的会话 ID 或恢复提供方的会话，这计划在 v0.2 之后实现。

每个智能体都获得相同的准入、构建门禁、压力处理、快照和干净停止。对于每个智能体，Vivarium 都会读取 tmux 窗格：被识别的批准提示会显示为 `WaitingInput`，一段时间没有活动会显示为 `Idle`。任何智能体自己的钩子都可以通过 `vivarium event` 报告状态。

<a id="configuration"></a>

## 配置

全局设置位于 `~/.config/vivarium/vivarium.toml` 中。仓库可以在 `.vivarium/vivarium.toml` 中覆盖这些设置。

启动时，包括排队后或 `vivarium resume` 时，Vivarium 会将已保存的智能体命令和钩子与当前全局配置以及内置默认值进行检查。如果任一项不同，或者智能体定义已被移除，启动会以 `provider_changed` 失败。请恢复先前受信任的定义，或启动一个新智能体以使用更新后的命令或钩子。恢复时仍会继续使用该智能体已保存的资源设置。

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

`fail_open = true` 在 `[gate.build]` 中的设置会被有意拒绝。

<a id="integrations"></a>

## 集成

任何内容都可以通过其本地套接字 `$XDG_RUNTIME_DIR/vivarium.sock`（换行分隔的 JSON-RPC 2.0）驱动 Vivarium，或跟踪其事件流：

```sh
vivarium events --follow
```

```json
{"ts":"2026-12-07T10:52:03+09:00","agent":"a3f2","type":"state","from":"Running","to":"Evicted","reason":"memory_psi_full","mem_mb":2140,"snapshot":"cp-1"}
```

事件类型包括 `state`、`build_lingering` 和 `enforcement_failed`。

该套接字只接受来自你自己用户的连接。普通请求和长连接会话（门禁等待、`events --follow`、`attach`）各有独立的 32 个连接池，因此大量等待的构建永远不会让 `vivarium ls` 无法连接。客户端必须在 5 秒内发送其第一个请求，普通连接在空闲 30 秒后关闭，请求行上限为 128 KiB。当池已满时，守护进程会回复 `vivarium daemon is busy, retry`；门禁会在其等待限制内自动重试。

<a id="faq"></a>

## FAQ

**它能在 macOS 或 Windows 上运行吗？**
还不能。目前支持 Linux 和 WSL2。macOS 计划中会有较弱的强制执行，因为它没有 cgroup。

**它会控制 Docker 容器吗？**
不会。它在准入时计入它们的内存，并将它们留给 Docker 管理。参见 [Docker：计数，但不控制](#docker-counted-not-controlled)。

**构建被告知等待时，智能体会失败吗？**
门禁会以 75（`EX_TEMPFAIL`）退出，并附带一条告诉智能体重试的消息。重试可以保留其排队位置。

**守护进程崩溃时会发生什么？**
智能体会继续运行。当守护进程恢复后，它会在重新接管之前重新验证每个智能体。

**我能看到智能体被停止的原因吗？**
可以。`vivarium top` 和 `vivarium ls` 会显示原因，每次状态变化都在 `vivarium events` 中。

<a id="contributing"></a>

## 参与贡献

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -- --ignored   # real cgroups, gate and Docker; needs a systemd user session
```

该工作区有六个 crate：`vivarium-core`（调度逻辑，无 I/O）、`vivarium-sys`（Linux 平台层）、`vivarium-daemon`（套接字 API、SQLite、调度循环）、`vivarium-providers`（各 CLI 适配器）、`vivarium-mock-agent`（测试智能体）和 `vivarium-cli`（即 `vivarium` 二进制文件）。设计文档位于 [`docs/design`](docs/design/vivarium-resource-scheduler.md)（韩语）。

---

<a id="notice"></a>

## 注意事项

- **早期版本。** v0.1 是第一个发布版本。在 1.0 之前，命令、配置和套接字 API 可能会发生变化。请不要把它作为你无法承受丢失的工作的唯一保障；请像往常一样提交你的工作。
- **平台覆盖。** 已在 WSL2 上测试（内核 6.18、tmux 3.6、systemd 用户会话）。其他 Linux 发行版预计可以工作，但尚未测试。在 WSL2 上，I/O 控制器没有被委派，因此磁盘压力只会通过减少构建槽位来处理，而 Windows 主机侧的内存压力不可见。
- **目前只有一个基准测试。** [v0.1 发布说明](https://github.com/Duioolllll/Vivarium/releases/tag/v0.1) 中包含一次在 WSL2 主机上的端到端测量：在一个无交换空间、限制为 2560 MiB 的 slice 中运行六个智能体。不使用 Vivarium 时，六个中最多只有四个完成，其余因内存耗尽被杀死。使用 Vivarium 时，六个全部完成且没有 OOM kill，但由于智能体在队列中等待，耗时更长。这只是一台主机上的一个合成工作负载，并不保证能防止 OOM kill。每种控制机制也单独测量过（[结果](docs/spike-results/003-ownership-resource.md)）。尚未发布与其他调度器的比较。
- **已知缺口。** `WaitingInput` 的桌面通知尚未实现。空闲开发服务器检测尚未实现，因此内存响应会从限流直接跳到驱逐。Docker 跟踪只在 WSL2 上的原生 Docker 上测试过；Docker Desktop 和远程 Docker 端点尚未测试。
- **可选调优尚未验证。** 动态余量（`dynamic_headroom`、`pressure_beta`）和估算膨胀（`estimate_quantile`、`estimate_gamma`）默认关闭。它们的系数尚未针对真实工作负载进行验证。
- **尚未进行长时间压力测试。** v0.1 已通过测试套件、真实 cgroup 测试和冒烟测试进行验证（[发布说明](https://github.com/Duioolllll/Vivarium/releases/tag/v0.1)）。长时间压力测试尚未进行。
- **许可证。** Vivarium 依据 [Apache License 2.0](LICENSE) 获得许可。

<a id="known-limits-in-v01"></a>

### v0.1 中的已知限制

- **WSL `PATH` 垫片。** 在每次智能体启动时，守护进程会扫描其自身 `PATH` 上的每个目录，并为每个匹配的可执行文件写入一个垫片——在默认的 `* build` 和 `* test` 模式下，就是它找到的每个可执行文件。从交互式 WSL shell 启动的守护进程通常在其 `PATH` 中有 `/mnt/c` 下的 Windows 目录，检查那里的数千个文件会很慢。在一台 WSL2 主机上，这意味着 6,822 个垫片，每次智能体启动约需 21 s，而移除 `/mnt/` 目录后约为 1,370 个垫片和 0.6 s。请使用一个省略 `/mnt/` 但保留智能体所需的 Linux 目录的 `PATH` 启动守护进程（第 3 步展示了 systemd 服务的做法）。权衡是：Windows 可执行文件（例如 `dotnet.exe`）随后既不会被找到，也不会在智能体内部被构建门禁。限制扫描范围尚未实现（计划缓存，D59/D90）。
- **预留量在容量下降后依然存活。** 如果智能体排队后准入容量下降——例如因为 cgroup 限制被降低——该预留既不会被拒绝也不会失败：智能体保持 `Queued` 状态，保留其排队位置，并显示原因 `reservation_exceeds_capacity (Reservation of … MiB exceeds admission capacity of … MiB. Lower memory_reserve_mb, raise the cgroup memory limit, or reduce headroom.)`。只有当容量允许时，它才能再次被准入；如果你不想继续等待，请使用 `vivarium stop <id>` 停止它。
- **Docker 守护进程靠套接字区分，而不是靠身份。** Vivarium 通过连接它时所使用的套接字或上下文来识别一个 Docker 守护进程。如果某个已跟踪容器启动时所使用的上下文或套接字后来连接到一个不同的守护进程，而该容器仍在运行（例如上下文被重新指向或套接字符号链接被替换），那个守护进程的容器列表就不会包含它。对于本主机上的守护进程，只要该容器的 cgroup 仍然有人占用，Vivarium 就会保留预留。对于其 cgroup 在此处不可见的容器（远程守护进程、Docker Desktop 的虚拟机），或使用自定义 cgroup 父级的容器，预留可能会被提前释放，而一个列出具有相同完整 ID 的容器的替代守护进程可能导致不再计入。反过来，在这样的切换之后，同一容器偶尔可能会被重复计入。按 ID 识别守护进程计划在 v0.2 中实现。
- **停止正在启动的智能体。** 对处于 `Starting` 状态的智能体执行 `vivarium stop` 不会中断已经在运行的启动步骤——包括垫片安装，因为取消只在启动步骤之间检查。停止会在该步骤完成时生效。在我们的测量中，WSL 守护进程的 `PATH` 中有 Windows 目录时，这需要长达约 17 s，而使用精简的 `PATH` 时则远少于一秒；守护进程为每个停止请求提供最长 240 s，而默认情况下 CLI 会等待回复最长 270 s（`VIVARIUM_RPC_TIMEOUT_SECS` 可以调高这个值，`0` 表示禁用）。如果 CLI 停止等待，该停止请求仍会记录在守护进程中。
