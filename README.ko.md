<p align="center">
  <img src="./assets/banner.png" alt="Vivarium" width="100%">
</p>




<p align="center"><b>한 컴퓨터에서 AI 코딩 에이전트를 더 많이 실행하고, 메모리 허용과 깨끗한 중지를 함께 사용합니다.</b></p>

<p align="center">
  <a href="#quick-start">빠른 시작</a> ·
  <a href="#how-it-works">작동 방식</a> ·
  <a href="#commands">명령어</a> ·
  <a href="#configuration">설정</a> ·
  <a href="#faq">자주 묻는 질문</a>
</p>

<p align="center">
  <a href="README.md">English</a> ·
  <b>한국어</b> ·
  <a href="README.ja.md">日本語</a> ·
  <a href="README.zh-CN.md">简体中文</a>
</p>

---

코딩 에이전트는 클라우드에서 생각하지만, 빌드, 설치, 테스트는 노트북에서 수행합니다. 몇 개만 동시에 실행해도 메모리가 부족해집니다. OOM killer가 무작위 프로세스를 종료하거나, 전체 데스크톱이 멈춥니다.

Vivarium은 에이전트를 대신 실행하는 작은 데몬입니다. 에이전트를 실행할 공간이 있을 때만 시작하고, 무거운 빌드는 줄을 서서 기다리게 하고, 메모리가 부족해지면 백그라운드 에이전트를 늦추거나 중지하고, 어떤 에이전트든 중지하기 전에 작업을 저장합니다. 에이전트는 Vivarium의 존재를 알 필요가 없습니다.

```sh
vivarium run codex                     # starts now, or waits for room
vivarium run codex --prio background   # yields to the sessions you're watching
vivarium top                           # who is running, how much they use, why something stopped
```

<a id="why-vivarium"></a>

## Vivarium을 사용하는 이유

- **에이전트 변경 없음.** MCP 서버도, 프롬프트 지침도, 기억해야 할 래퍼 스크립트도 없습니다. Vivarium이 에이전트를 실행하고 프로세스 트리 전체를 제어합니다.
- **데스크톱이 계속 응답합니다.** 새 에이전트와 무거운 빌드는 몰려들지 않고 허용(admission)을 기다립니다. 상호작용 세션이 먼저입니다. 허용은 호스트 메모리 압박을 줄이지만 메모리 부족이 절대 일어나지 않음을 보장하지는 않습니다.
- **하나의 메모리 예산.** 에이전트, 빌드(빌드가 남긴 프로세스 포함), 에이전트가 시작한 Docker 컨테이너가 모두 같은 허용 예산에 계산됩니다. 예약은 사용하지 않은 부분만 계산하므로 이미 사용 중인 메모리가 이중으로 계산되지 않습니다. 측정할 수 없는 사용량은 0으로 계산합니다.
- **퇴거 전에 작업을 스냅샷합니다.** 에이전트가 메모리 때문에 중지되기 전에 worktree를 커밋 객체 스냅샷으로 저장합니다(추적 중인 파일과 목록에 올린 추적되지 않은 파일; 모델 대화 상태는 복원되지 않습니다). 큐로 돌아가 공간이 생기면 다시 시작합니다.
- **시작한 것만 건드립니다.** 프로세스는 세 가지 독립 기록이 모두 Vivarium 소속이라고 일치할 때만 제어합니다. 그 외의 것은 건드리지 않습니다.
- **위임 경로에서의 깨끗한 중지.** 에이전트를 중지하면 cgroup 트리 전체가 종료됩니다. 내장 CLI 8종을 대기 상태에서, 그리고 `exec`/DaemonSpawn 워크로드에서 검증했습니다. 프로세스 그룹 대체 경로에서는 그룹을 바꾸는 프로세스가 벗어날 수 있습니다(알려진 제한 사항 참조).

<a id="quick-start"></a>

## 빠른 시작

**요구 사항:** cgroup v2와 systemd 사용자 세션을 갖춘 Linux 또는 WSL2, tmux, git, 그리고 빌드용 Rust 1.80+가 필요합니다.

WSL2에서 systemd가 켜져 있는지 확인합니다. `/etc/wsl.conf`에 다음 내용이 있어야 합니다.

```ini
[boot]
systemd=true
```

**1. 설치**

```sh
git clone https://github.com/Duioolllll/Vivarium.git
cd Vivarium
cargo install --path crates/vivarium-cli
```

**2. 컴퓨터 확인**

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

cgroup 위임이 없으면 Vivarium은 프로세스 그룹으로 대체하고 이 위치에 해당 사실을 알려 줍니다. 측정할 수 없는 값은 0으로 표시하지 않고 사용할 수 없음으로 표시합니다.

**또는 설치 마법사로 진행합니다.** `vivarium init`은 다섯 단계 터미널 UI를 엽니다. 이 컴퓨터와 `PATH`에 있는 에이전트 CLI(Codex, OpenCode, Claude Code, Gemini CLI, Copilot, Qwen Code, Cursor, Aider)를 탐지하고, 리소스 정책(`conservative`, `balanced` 또는 `performance`)을 제안하고, 각 에이전트의 설정을 조정할 수 있게 하고, 아무것도 쓰기 전에 설정을 보여 줍니다. `--start-daemon`을 추가하면 systemd 사용자 서비스도 설치하고 시작합니다. 스크립트에서는 `vivarium init --non-interactive --policy balanced --yes`를 사용합니다. `--dry-run`은 제안된 설정을 저장하지 않고 출력합니다.

**3. 로그인 시 데몬 시작**

```sh
mkdir -p ~/.config/systemd/user
cp crates/vivarium-cli/systemd/vivarium.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now vivarium.service
```

에이전트는 데몬의 `PATH`를 상속합니다. systemd 사용자 서비스는 사용자 매니저의 `PATH`를 받는데, 여기에는 보통 에이전트 CLI와 빌드 도구가 있는 `~/.local/bin`, `~/.cargo/bin` 같은 사용자별 디렉터리가 없습니다. 서비스에 셸의 `PATH`를 지정합니다(WSL에서는 Windows `/mnt/` 디렉터리 제외, [알려진 제한 사항](#known-limits-in-v01) 참조):

```sh
mkdir -p ~/.config/systemd/user/vivarium.service.d
printf '[Service]\nEnvironment="PATH=%s"\n' \
  "$(printf %s "$PATH" | tr ':' '\n' | grep -v '^/mnt/' | paste -sd: | sed 's/%/%%/g')" \
  > ~/.config/systemd/user/vivarium.service.d/path.conf
systemctl --user daemon-reload
systemctl --user restart vivarium.service
```

`sed` 단계는 `%`를 두 배로 만듭니다. 그렇지 않으면 systemd가 이를 지정자로 해석합니다. `"`나 `\`를 포함하는 디렉터리 이름은 수동 이스케이프가 필요합니다.

**4. 에이전트 실행**

```sh
cd ~/code/my-app
vivarium run codex
vivarium attach <id>       # Ctrl-b d to detach
```

각 에이전트는 브랜치 `vivarium/<id>`의 `.vivarium/worktrees/<id>`에 있는 자체 git worktree에서 작업합니다. 따라서 병렬 에이전트가 서로의 파일을 덮어쓰거나 사용자의 체크아웃을 덮어쓰지 않습니다.

<a id="how-it-works"></a>

## 작동 방식

<a id="admission-start-only-what-fits"></a>

### 허용: 수용되는 것만 시작합니다

새로운 에이전트는 예상 메모리가 수용되는 경우에만 시작합니다.

$$
A-H-\sum_{i=1}^{n}\max(0,R_i-U_i)\geq R_{\mathrm{new}}
$$

$`A`$와 $`H`$는 항상 같은 도메인에서 가져옵니다. Vivarium은 모든 도메인 $`d \in D`$를 평가합니다. 호스트와 유한한 `memory.max` 또는 `memory.high`를 가진 설정된 slice(기본값 `vivarium.slice`; 전역 설정의 `slice = "…"`로만 변경 가능) 및 그 조상들이 해당합니다. 가장 엄격한 도메인이 유효 예산을 결정합니다:

$$
B_{\mathrm{eff}}=\min_{d\in D}(A_d-H_d)
$$

$$
B_{\mathrm{eff}}-\sum_{i=1}^{n}\max(0,R_i-U_i)
\geq R_{\mathrm{new}}
$$

구속 도메인에서 가져온 $`A`$와 $`H`$를 사용한 첫 번째 부등식입니다.

| | 의미 | 출처 |
|---|---|---|
| $`A_d`$ | 도메인 $`d`$에서 현재 사용 가능한 메모리 | 호스트: `MemAvailable`. Cgroup: `memory.max`와 `memory.high` 중 유한한 값 중 더 작은 값에서 해당 cgroup의 `memory.current`를 뺀 값입니다. |
| $`H_d`$ | 도메인 $`d`$에서 사용자를 위해 비워 두는 헤드룸 | 기본값으로 도메인 전체의 15%입니다. 호스트는 `MemTotal`, cgroup은 `memory.max`와 `memory.high` 중 유한한 값 중 더 작은 값입니다. 선택적 동적 헤드룸은 $`H_d=\max(m,\ h\,T_d)+\beta\,T_d\,P`$를 사용합니다. 여기서 $`m`$은 바이트 단위의 `headroom_min_mb`이고, $`h`$는 `headroom`이고, $`\beta`$는 `pressure_beta`이고, $`T_d`$는 도메인의 전체 용량이고, $`P`$는 메모리 PSI `some avg10`를 100으로 나눈 뒤 0–1로 제한한 값입니다. |
| $`R_i`$ | 시작 중이거나 실행 중인 에이전트, 빌드 또는 Docker 컨테이너를 위한 예약 | 에이전트 및 빌드 기록이 추정값을 제공합니다. 남아 있는 빌드는 측정된 사용량을 사용할 수 있을 때 이를 예약합니다. Docker는 설정된 컨테이너 추정값을 사용합니다. |
| $`U_i`$ | 예약 $`i`$가 이미 사용 중인 메모리 | 시작 중인 에이전트는 0, 위임된 에이전트와 빌드는 `memory.current`, 컨테이너는 `docker stats`입니다. 없는 사용량은 0으로 계산합니다. |
| $`R_{\mathrm{new}}`$ | 새 에이전트 또는 빌드를 위한 예약 | 기본값으로 과거 실행의 p90 또는 기록이 없을 때 1.5GB입니다. 선택적 추정 설정은 분위수를 선택하고, 이를 `estimate_gamma`로 곱하고, 하한 `estimate_min_mb`를 적용합니다. 기록이 비어 있을 때는 설정된 대체값이 분위수를 대신합니다. |

각 예약의 사용되지 않은 부분만 계산하면 워크로드가 이미 보유한 메모리를 이중으로 계산하지 않습니다. 결정은 한 번에 하나씩 이루어지고, 허용된 에이전트는 즉시 예약되므로 요청이 몰려도 한꺼번에 모두 통과할 수 없습니다. 나머지는 모두 큐에서 대기하며, 상호작용 세션이 백그라운드보다 먼저입니다. 필요한 도메인의 한도나 사용량을 읽을 수 없으면 호스트 수치만으로 허용하지 않고 대기합니다(fail-closed, 사유 `domain_metrics_unavailable`). 측정 실패만으로 실행 중인 작업은 중지하지 않습니다. `vivarium doctor`와 허용 이벤트는 어떤 도메인이 예산을 구속했는지 보고합니다. 다른 작업이 전혀 실행 중이 아니더라도 수용되지 않는 예약, 즉 $`\min_{d\in D}(T_d-H_d)`$보다 큰 예약은 $`T_d`$가 도메인의 전체 용량일 때 무한히 대기하는 대신 에이전트를 실행할 때 거부됩니다.

동적 헤드룸과 추정 인플레이션은 기본적으로 꺼져 있습니다. 선택적 계수는 아직 워크로드로 검증되지 않았습니다. 헤드룸 설정은 데몬 전체에 적용되며 전역 설정에서 읽습니다.

호스트가 구속 도메인일 때, OS가 4GB를 사용하는 16GB 컴퓨터는 헤드룸을 적용한 뒤 에이전트에 9.6GB를 남깁니다. 에이전트당 2.5GB이면 요청 여섯 개 중 세 개는 즉시 시작하고 세 개는 대기합니다.

각 에이전트는 하드 메모리 제한도 받습니다(기본값 추정값의 2×, `hard_limit_factor`). 따라서 폭주하는 에이전트는 먼저 자체 cgroup 제한에 부딪힙니다. 이는 에이전트를 제한할 뿐 호스트 OOM을 보장하지 않습니다.

<a id="build-gate-heavy-commands-take-turns"></a>

### 빌드 게이트: 무거운 명령은 차례대로 실행합니다

`npm install`, `pnpm install`, `* build`, `* test`, `cargo *`는 작은 shim을 통해 라우팅됩니다. 빌드 슬롯(기본값으로 코어의 4분의 1)과 메모리가 비어 있을 때 실행됩니다.

게이트는 포기하고 어쨌든 실행하는 일이 없습니다. 대기 중인 빌드가 몰리면 충돌로 이어지기 때문입니다. 빌드가 90초보다 오래 대기하면 코드 75로 종료하고 명확한 메시지를 표시합니다:

```
vivarium: timed out waiting for memory. Run the same command again to keep your place in line (currently #3).
```

같은 worktree에서 같은 명령을 다시 실행하면 줄에서 순서를 유지합니다.

검증된 위임 에이전트 내부에서는 빌드 프로세스가 에이전트의 워크로드 제한 아래 별도 cgroup에서 실행됩니다. 원래 명령은 종료될 때 빌드 슬롯을 반환합니다. 자손 프로세스가 여전히 실행 중이면 `top`과 `ls`는 cgroup이 비어질 때까지 남아 있는 빌드를 표시합니다. 허용 로직은 그 시간 동안 빌드의 측정된 메모리를 추적합니다. 데몬은 재시작 후 살아 있는 빌드 예약을 복원합니다.

기록은 사용 가능할 때 cgroup 피크 메모리와 CPU 시간을 각 측정의 출처와 함께 기록합니다. 피크에는 cgroup에 집계된 페이지 캐시가 포함되며 프로세스 RSS보다 높을 수 있습니다. 독립 게이트, 위임 없는 에이전트, 오래된 스코프는 프로세스 그룹 대체 방식을 사용합니다. 이 방식은 같은 그룹에서 관찰 가능한 자손 프로세스를 기다리고 기록에 `wait4`를 사용합니다. 그룹을 변경하는 프로세스는 이 대체 방식을 벗어날 수 있고, `wait4`는 병렬 빌드의 피크를 과소평가할 수 있습니다.

<a id="under-pressure-the-right-tool-for-each-resource"></a>

### 압박 상황: 리소스별로 적절한 도구를 사용합니다

| 압박 | Vivarium이 순서대로 수행하는 작업 |
|---|---|
| 메모리 | 새 작업 허용 중지 → 백그라운드 에이전트를 현재 사용량 근처로 제한(공간이 있으면 스왑으로 회수) → 퇴거 |
| CPU | 백그라운드 우선순위 낮추기 → CPU 할당량 설정 → 백그라운드 빌드 프로세스 일시 중지 |
| 디스크 I/O | 지원되는 경우 I/O 가중치 낮추기, 그렇지 않으면 빌드 슬롯 줄이기 |
| 스왑 증가 | 새 작업 허용 중지 후 메모리 압박으로 취급 |

메모리 압박은 일시 중지로 처리하지 않습니다. 일시 중지된 프로세스는 메모리를 모두 유지하기 때문입니다. 일시 중지는 CPU에만 사용하며, 빌드와 테스트 프로세스에만 사용합니다. 모델 응답을 스트리밍 중인 에이전트에는 절대 사용하지 않습니다.

퇴거가 필요하면 유휴 백그라운드 에이전트부터, 그다음 가장 큰 에이전트 순으로 퇴거합니다. 상호작용 세션은 마지막입니다. 에이전트를 중지해도 컨테이너는 중지되지 않으므로 Docker 메모리는 이 순위에서 제외합니다.

Vivarium이 적용하는 모든 제어는 효과가 있었는지 확인하기 위해 cgroup에서 다시 읽어 옵니다. 실패한 작업은 백오프와 함께 재시도합니다. 대상 cgroup이 사라졌으면 작업을 버리고, 에이전트 cgroup에 대한 쓰기 액세스를 잃었으면 `vivarium doctor`에 에이전트가 저하된 것으로 표시합니다. 메모리 제한이 계속 실패하면 Vivarium은 무한히 재시도하는 대신 퇴거로 넘어갑니다. 반복된 실패는 횟수를 포함한 하나의 `enforcement_failed` 이벤트로 보고합니다.

<a id="docker-counted-not-controlled"></a>

### Docker: 제어하지 않고 계산합니다

컨테이너는 에이전트가 아니라 Docker 데몬에 속하므로 Vivarium은 컨테이너를 제한하거나 중지하지 않습니다. 대신 계산합니다. 일치하는 `docker run` 및 `docker compose run` 명령에는 에이전트와 게이트가 라벨로 붙습니다. `docker compose up`과 `start`의 경우 Vivarium은 해당 프로젝트에서 시작하는 컨테이너를 가져옵니다. 데몬은 `docker ps`와 조정되는 Docker 이벤트를 따라 각 컨테이너를 ID로 추적하므로 분리 실행과 재시작 정책 재시작을 모두 다룹니다. 실행 중인 각 컨테이너는 설정된 추정값에서 `docker stats`로 측정한 사용량을 뺀 값을 예약하며, 하한은 0입니다. 컨테이너가 중지되면 예약이 해제됩니다. 예약은 데몬 재시작 후에도 유지됩니다.

Docker에 연결할 수 없으면 새 Docker 명령은 실행 중 게이트 예약을 유지하고, 알려진 컨테이너 예약은 Docker가 다시 응답할 때까지 유지됩니다.

<a id="snapshots-what-comes-back"></a>

### 스냅샷: 돌아오는 내용

퇴거 전에 에이전트의 worktree는 `refs/vivarium/<id>/cp-<n>` 아래 커밋 객체로 저장됩니다. 사용자의 브랜치, 기록, 작업 트리는 건드리지 않습니다.

| 복원됨 | 복원되지 않음 |
|---|---|
| 추적 중인 파일과 `copy_untracked`에 목록에 올린 추적되지 않은 파일 | 모델의 대화 상태, 실행 중인 테스트, 백그라운드 프로세스, 데이터베이스 변경, 외부 API 호출 |

`vivarium resume`는 현재 파일에서 계속 이어집니다. 파일은 `vivarium restore <id> --cp <n>`으로 요청했을 때만 롤백되며, 그 경우에도 현재 상태를 먼저 저장합니다.

<a id="ownership-three-records-must-agree"></a>

### 소유권: 세 가지 기록이 일치해야 합니다

Vivarium은 자체 데이터베이스 기록, tmux 세션 메타데이터, `/proc`(시작 시간, cgroup, 부모 체인)이 모두 일치할 때만 프로세스에 작용합니다. PID 재사용 등으로 하나라도 일치하지 않으면 프로세스를 측정만 하고 시그널은 보내지 않습니다. 데몬 재시작 후에는 어떤 것도 건드리기 전에 모든 에이전트를 이 방식으로 다시 확인합니다.

<a id="commands"></a>

## 명령어

| 명령어 | 수행 작업 |
|---|---|
| `vivarium run <agent> [--prio interactive\|background] [--memory-reserve <크기>] [--memory-max <크기>] [--cpu-max <코어\|%>] [--mode terminal\|stdio\|pty]` | 현재 저장소에서 에이전트를 시작하거나 큐에 넣습니다 |
| `vivarium exec --agent <agent> --worktree <path> -- <cmd>` | 허용(admission) 하에 같은 PID로 실행합니다(tmux 없음) |
| `vivarium ls` | 상태, 우선순위, 사유와 함께 에이전트 목록을 표시합니다 |
| `vivarium top` | 실시간 보기: 상태, 메모리, CPU, 압박, 중지 사유 |
| `vivarium attach <id>` | 에이전트의 터미널을 엽니다 |
| `vivarium stop <id>` | 에이전트와 에이전트가 시작한 모든 것을 중지합니다 |
| `vivarium resume <id>` | 현재 파일로 다시 시작합니다 |
| `vivarium restore <id> --cp <n>` | 현재 상태를 저장한 뒤 스냅샷 `n`으로 롤백합니다 |
| `vivarium gate --class build -- <cmd>` | 빌드 게이트를 통해 명령을 실행합니다(shim이 사용합니다) |
| `vivarium event <type>` | 훅에서 에이전트 상태를 보고합니다 |
| `vivarium events --follow` | 이벤트를 JSONL로 스트리밍합니다 |
| `vivarium doctor` | 이 컴퓨터가 지원하는 기능을 확인합니다 |
| `vivarium init` | 터미널 마법사로 이 컴퓨터를 설정합니다: 정책, 에이전트, 설정, 선택적 systemd 서비스 |
| `vivarium config [--edit]` | 유효한 설정과 각 값의 출처를 표시하거나 전역 설정을 편집합니다(저장 전에 검사합니다) |
| `vivarium daemon` | 데몬을 포그라운드에서 실행합니다 |

<a id="agent-states"></a>

### 에이전트 상태

| 상태 | 의미 |
|---|---|
| `Queued` | 메모리 대기 중 |
| `Starting` | 허용됨; worktree와 터미널을 준비 중입니다(메모리는 이미 예약됨) |
| `Running` | 작업 중 |
| `Gated` | 빌드 슬롯 대기 중 |
| `WaitingInput` | 사용자 입력 필요 |
| `Idle` | 턴 종료 |
| `Throttled` | 압박 상황에서 속도 저하 |
| `Evicted` | 메모리 때문에 중지됨, 스냅샷 저장됨, 큐로 복귀 |
| `Error` | 오류로 종료 |
| `Done` | 완료; worktree 유지 |

종료됐지만 프로세스를 남긴 빌드는 해당 프로세스가 종료될 때까지 측정된 메모리와 함께 에이전트 옆에 남아 있는 빌드로 표시됩니다.

<a id="supported-agents"></a>

### 지원 에이전트

| 에이전트 | 상태 |
|---|---|
| Codex | 실제 CLI에서 L2 검증됨(0.172.0): headless 실행, 구조화 이벤트, 세션 ID, 재개 연속성, 취소, 종료 코드. 터미널 모드에서는 worktree에만 설정되는 `notify` 훅으로도 상태를 보고합니다. Codex 설정은 수정하지 않습니다. |
| Claude Code | 실제 CLI에서 L2 검증됨(2.1.339): headless stream-json 파싱, 세션 ID, 재개 연속성, 취소, 종료 코드. |
| Gemini CLI | 터미널 대기 상태에서 검증됨(트리 포함, 제한, 중지, 재시작). Headless는 차단됨: 검증 호스트에서 로그인되지 않음. |
| OpenCode | 부분 검증: 터미널 대기는 검증됨. Headless 이벤트 파싱과 세션 ID 위치는 확인됐으나 검증 호스트에 연결된 provider가 없어 실제 턴은 미검증입니다. |
| Copilot | 실제 CLI에서 L2 검증됨(배너 1.0.124/세션 1.0.123): headless 실행, 구조화 이벤트, 세션 ID, 재개 연속성, 취소, 종료 코드. |
| Qwen Code | 터미널 대기 상태에서 검증됨. Headless 차단: 검증 호스트에 auth 타입이 설정되지 않음. |
| Cursor | 터미널 대기 상태에서 검증됨. Headless 차단: 검증 호스트에서 로그인되지 않음. |
| Aider | 터미널 대기 상태에서 검증됨. Headless 차단: 검증 호스트에 API 키 없음. Aider에는 upstream에 구조화 출력과 세션 ID가 없습니다. |
| 기타 모든 터미널 CLI | `cmd = "..."`와 함께 `[agents.<name>]`를 추가합니다(generic 어댑터: L1 리소스 제어만). |

위 표의 "검증"은 실제 CLI 자체의 프로토콜을 Vivarium 어댑터 파서로 확인했다는 뜻입니다. Vivarium이 provider 세션 ID를 추적하거나 provider 세션을 직접 재개하는 기능은 아직 없으며 v0.2 이후로 계획되어 있습니다.

모든 에이전트는 동일한 허용, 빌드 게이트, 압박 처리, 스냅샷, 깨끗한 중지를 적용받습니다. 모든 에이전트에 대해 Vivarium은 tmux 창을 읽습니다. 인식된 승인 프롬프트는 `WaitingInput`으로 표시되고, 한동안 활동이 없으면 `Idle`로 표시됩니다. 어떤 에이전트든 자체 훅으로 `vivarium event`를 사용해 상태를 보고할 수 있습니다.

<a id="configuration"></a>

## 설정

전역 설정은 `~/.config/vivarium/vivarium.toml`에 있습니다. 저장소는 `.vivarium/vivarium.toml`에서 이를 재정의할 수 있습니다.

큐잉 후 또는 `vivarium resume`를 포함해 실행 시 Vivarium은 저장된 에이전트 명령과 훅을 현재 전역 설정 및 내장 기본값과 비교합니다. 둘 중 하나라도 다르거나 에이전트 정의가 제거되었으면 실행이 `provider_changed`로 실패합니다. 이전에 신뢰한 정의를 복원하거나 새 에이전트를 시작해 업데이트된 명령 또는 훅을 사용합니다. 재개 시에는 에이전트에 저장된 리소스 설정을 계속 사용합니다.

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

`[gate.build]`의 `fail_open = true`는 의도적으로 거부됩니다.

<a id="integrations"></a>

## 연동

어떤 프로그램이든 `$XDG_RUNTIME_DIR/vivarium.sock`의 로컬 소켓(개행으로 구분된 JSON-RPC 2.0)을 통해 Vivarium을 제어하거나 이벤트 스트림을 따를 수 있습니다:

```sh
vivarium events --follow
```

```json
{"ts":"2026-12-07T10:52:03+09:00","agent":"a3f2","type":"state","from":"Running","to":"Evicted","reason":"memory_psi_full","mem_mb":2140,"snapshot":"cp-1"}
```

이벤트 타입에는 `state`, `build_lingering`, `enforcement_failed`가 포함됩니다.

소켓은 본인 사용자의 연결만 허용합니다. 일반 요청과 오래 지속되는 세션(게이트 대기, `events --follow`, `attach`)은 각각 32개 연결의 별도 풀을 가지므로 대기 중인 빌드가 몰려도 `vivarium ls`가 차단되지 않습니다. 클라이언트는 5초 이내에 첫 요청을 보내야 하고, 일반 연결은 30초 동안 유휴 상태이면 닫히며, 요청 행은 128 KiB로 제한됩니다. 풀이 가득 차면 데몬은 `vivarium daemon is busy, retry`로 응답합니다. 게이트는 대기 제한 내에서 자동으로 재시도합니다.

<a id="faq"></a>

## 자주 묻는 질문

**macOS나 Windows에서도 작동합니까?**
아직 작동하지 않습니다. 현재는 Linux와 WSL2만 지원합니다. macOS는 cgroup이 없어 강제 적용이 약해지지만 계획 중입니다.

**Docker 컨테이너를 제어합니까?**
아니요. 허용 로직에서 컨테이너 메모리를 계산하고 컨테이너는 Docker에 맡깁니다. [Docker: 제어하지 않고 계산합니다](#docker-counted-not-controlled)를 참조합니다.

**빌드가 대기하라는 통보를 받으면 에이전트가 실패합니까?**
게이트는 75(`EX_TEMPFAIL`)로 종료하고 에이전트에게 재시도하라는 메시지를 표시합니다. 재시도하면 줄에서 순서를 유지합니다.

**데몬이 충돌하면 어떻게 됩니까?**
에이전트는 계속 실행됩니다. 데몬이 복귀하면 다시 제어하기 전에 각 에이전트를 재검증합니다.

**에이전트가 중지된 이유를 볼 수 있습니까?**
예. `vivarium top`과 `vivarium ls`가 사유를 표시하고, 모든 상태 변경은 `vivarium events`에 있습니다.

<a id="contributing"></a>

## 기여

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -- --ignored   # real cgroups, gate and Docker; needs a systemd user session
```

워크스페이스에는 여섯 개의 크레이트가 있습니다. `vivarium-core`(스케줄링 로직, I/O 없음), `vivarium-sys`(Linux 플랫폼 계층), `vivarium-daemon`(소켓 API, SQLite, 스케줄러 루프), `vivarium-providers`(CLI별 어댑터), `vivarium-mock-agent`(테스트 에이전트), `vivarium-cli`(`vivarium` 바이너리)입니다. 설계 문서는 [`docs/design`](docs/design/vivarium-resource-scheduler.md)(한국어)에 있습니다.

---

<a id="notice"></a>

## 공지

- **초기 릴리스.** v0.1은 첫 릴리스입니다. 명령어, 설정, 소켓 API는 1.0 전에 변경될 수 있습니다. 잃으면 안 되는 작업을 보호하는 유일한 수단으로 의존하지 마십시오. 평소대로 작업을 커밋하십시오.
- **플랫폼 범위.** WSL2(kernel 6.18, tmux 3.6, systemd 사용자 세션)에서 테스트했습니다. 다른 Linux 배포판도 작동할 것으로 예상하지만 아직 테스트하지 않았습니다. WSL2에서는 I/O 컨트롤러가 위임되지 않으므로 디스크 압박은 빌드 슬롯을 줄이는 방식으로만 처리하고, Windows 호스트 쪽 메모리 압박은 보이지 않습니다.
- **벤치마크는 아직 하나입니다.** [v0.1 릴리스 노트](https://github.com/Duioolllll/Vivarium/releases/tag/v0.1)에는 WSL2 호스트에서 실행한 종단 간 측정 하나가 있습니다. 스왑 없는 2560 MiB slice에서 에이전트 여섯 개를 실행했습니다. Vivarium 없이는 여섯 개 중 최대 네 개만 끝났고, 나머지는 메모리가 부족해 종료되었습니다. Vivarium을 사용하면 여섯 개 모두 OOM 종료 없이 끝났고, 에이전트가 큐에서 기다린 만큼 시간이 더 걸렸습니다. 한 호스트의 합성 워크로드 하나에 대한 결과이며, OOM 종료를 막는다는 보장이 아닙니다. 각 제어 메커니즘은 따로 측정하기도 했습니다([결과](docs/spike-results/003-ownership-resource.md)). 다른 스케줄러와의 비교는 공개하지 않았습니다.
- **알려진 공백.** `WaitingInput`에 대한 데스크톱 알림은 아직 구현하지 않았습니다. 유휴 개발 서버 탐지도 구현하지 않았으므로 메모리 대응은 스로틀링에서 바로 퇴거로 넘어갑니다. Docker 추적은 WSL2의 네이티브 Docker로만 테스트했습니다. Docker Desktop과 원격 Docker 엔드포인트는 테스트하지 않았습니다.
- **선택적 튜닝은 검증되지 않았습니다.** 동적 헤드룸(`dynamic_headroom`, `pressure_beta`)과 추정 인플레이션(`estimate_quantile`, `estimate_gamma`)은 기본적으로 꺼져 있습니다. 계수는 아직 실제 워크로드로 검증하지 않았습니다.
- **장기 스트레스 테스트는 아직입니다.** v0.1은 테스트 스위트, 실제 cgroup 테스트, 스모크 실행으로 확인했습니다([릴리스 노트](https://github.com/Duioolllll/Vivarium/releases/tag/v0.1)). 장시간 스트레스 테스트는 아직 실행하지 않았습니다.
- **라이선스.** Vivarium은 [Apache License 2.0](LICENSE) 라이선스로 제공됩니다.

<a id="known-limits-in-v01"></a>

### v0.1의 알려진 제한 사항

- **WSL `PATH` shim.** 에이전트를 실행할 때마다 데몬은 자체 `PATH`의 모든 디렉터리를 스캔하고 일치하는 각 실행 파일마다 shim을 씁니다. 기본 패턴인 `* build`와 `* test`에서는 찾은 모든 실행 파일이 대상입니다. 대화형 WSL 셸에서 시작한 데몬은 보통 `PATH`에 `/mnt/c` 아래 Windows 디렉터리를 포함하므로 그곳의 파일 수천 개를 확인하는 데 시간이 오래 걸립니다. 한 WSL2 호스트에서는 shim 6,822개와 에이전트 시작당 약 21 s가 사용되었고, `/mnt/` 디렉터리를 제거하면 shim 약 1,370개와 0.6 s였습니다. 데몬은 `/mnt/`를 제외하되 에이전트에 필요한 Linux 디렉터리는 유지하는 `PATH`로 시작합니다(3단계에서 systemd 서비스에 이 방법을 보여 줍니다). 트레이드오프는 `dotnet.exe` 같은 Windows 실행 파일이 에이전트 내부에서 찾지도 빌드 게이트를 적용받지도 않는다는 점입니다. 스캔 제한은 아직 구현되지 않았습니다(캐시 계획, D59/D90).
- **용량 감소 후에도 살아남는 예약.** 에이전트가 큐에 들어간 뒤 허용 용량이 줄어들면, 예를 들어 cgroup 제한이 낮아졌으면 예약은 거부되지도 실패하지도 않습니다. 에이전트는 `Queued` 상태를 유지하고 줄에서 순서를 유지하며 사유 `reservation_exceeds_capacity (Reservation of … MiB exceeds admission capacity of … MiB. Lower memory_reserve_mb, raise the cgroup memory limit, or reduce headroom.)`를 표시합니다. 용량이 허용할 때만 다시 허용될 수 있습니다. 계속 대기하고 싶지 않으면 `vivarium stop <id>`로 중지합니다.
- **Docker 데몬은 ID가 아니라 소켓으로 구분합니다.** Vivarium은 Docker 데몬에 도달하는 소켓이나 컨텍스트로 데몬을 인식합니다. 추적 중인 컨테이너를 시작할 때 사용한 컨텍스트나 소켓이 컨테이너가 여전히 실행 중일 때 다른 데몬에 도달하면, 예를 들어 컨텍스트나 소켓 심볼릭 링크를 다시 지정한 경우, 해당 데몬의 컨테이너 목록에는 그 컨테이너가 포함되지 않습니다. 이 호스트의 데몬에 대해서는 컨테이너의 cgroup에 프로세스가 남아 있는 동안 Vivarium이 예약을 유지합니다. cgroup을 여기서 볼 수 없는 컨테이너(원격 데몬, Docker Desktop의 VM)나 사용자 지정 cgroup 부모를 사용하는 컨테이너는 예약이 일찍 해제될 수 있고, 동일한 전체 ID의 컨테이너를 목록에 올리는 대체 데몬 때문에 계산이 중단될 수 있습니다. 반대로 그런 전환 후에는 같은 컨테이너에 가끔 두 번 계산될 수 있습니다. 데몬을 ID로 식별하는 기능은 v0.2에 계획되어 있습니다.
- **시작 중인 에이전트 중지.** `Starting` 에이전트에 대한 `vivarium stop`은 이미 실행 중인 시작 단계(shim 설치 포함)를 중단하지 않습니다. 취소는 시작 단계 사이에서만 확인하기 때문입니다. 중지는 해당 단계가 끝날 때 적용됩니다. WSL 데몬의 `PATH`에 Windows 디렉터리가 있으면 측정상 최대 약 17 s가 걸렸고, `PATH`를 줄이면 1초보다 훨씬 짧았습니다. 데몬은 각 중지 요청에 최대 240 s를 주고, 기본값으로 CLI는 응답을 최대 270 s까지 기다립니다(`VIVARIUM_RPC_TIMEOUT_SECS`로 이 값을 높일 수 있고, `0`이면 비활성화합니다). CLI가 기다리기를 중단해도 중지 요청은 데몬에 기록된 상태로 남습니다.
