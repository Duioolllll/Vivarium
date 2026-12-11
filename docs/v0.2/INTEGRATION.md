# 하네스 통합 (T3 Code, Orca)

상태: **조사 완료, 구현 전** (2026-12-09)

근거 원문: `.vivarium-dev/v0.2/research/t3code.md`(T3 Code `v0.1.13`, 소스 `bc0f04da`, 설치본과 일치), `orca.md`(Orca 태그 `v1.4.266` `903c91e`, HEAD `eeb8010`).

## 1. 공통 원칙

- 하네스가 가진 것(모델 선택, 작업 분배, 컨텍스트, 세션, 토큰 집계, worktree)은 하네스에 둔다. Vivarium은 OS 수준 승인, 메모리 예약, 격리, 동시성, 압박 대응, 빌드 게이트, 모니터링만 맡는다 (N-8).
- 하네스 worktree는 `workspace.owner = external`. Vivarium은 만들지도, 지우지도, prune·reset하지도 않는다 (I-3). 두 하네스 모두 worker 종료가 worktree를 지우지 않는 것을 확인했다 (T3 §6, Orca §4).
- 실행 중인 T3 Code 인스턴스와 그 DB는 건드리지 않는다 (I-5). 통합 테스트는 별도로 빌드한 인스턴스를 격리된 홈과 포트로 띄워서 한다.
- **같은 PID로 exec**: 두 하네스 모두 provider 프로세스를 PID(와 시작 시각 또는 프로세스 이름)로 추적한다. 래퍼는 fork-wait하지 않고 같은 PID로 실제 CLI를 `exec`한다 (ARCHITECTURE §2.4 InPlaceExec).
- **하네스별 코드 없음**: 두 하네스 모두 같은 Placement 인터페이스를 쓰고, 차이는 아래 capability 표의 값뿐이다 (D44, D67). 래퍼는 capability를 래퍼 파일에 선언한다.

### 하네스 capability (ARCHITECTURE §2.9)

| capability | T3 Code v0.1.13 | Orca v1.4.266 | 근거 |
|---|---|---|---|
| `tracks_pid` | true | true (프로세스 이름·PTY foreground) | R3 §3, R4 §2e |
| `provides_delegated_cgroup` | true (`Delegate=yes` scope) | false | R3 §4, R4 §2 |
| → 선택되는 Placement | **Nested** (probe 통과 시) | **Standalone** + InPlaceExec (상한 있는 조상이 없을 때) | ARCHITECTURE §2.1 |
| `owns_termination` | true (`interruptTurn`, scope `cgroup.kill`) | true (terminal stop, Dispatch 해제) | R3 §5, R4 §3 |
| `accepts_vivarium_kill` | false (Tier A 기본) | false (Tier A 기본) | 조용한 종료를 둘 다 실패로 봄 |
| `evict_callback` | Tier B에서 true | Tier B에서 검토 | |
| `shared_process_workers` | Codex app-server, OpenCode server, Cursor worker 드라이버에서 true | 채팅 app-server 경로에서 UNCONFIRMED | R3 §5 |
| `restart_policy` | `kills_leftovers` (서버 재시작 시 자기 slice 정리) | UNCONFIRMED | R3 §5 |
| `session_id_env` | `T3CODE_THREAD_ID` (드라이버별 UNCONFIRMED) | 없음 (훅으로 env 주입 가능, 터미널만) | R3 §11, R4 §2d |
- **probe 통과**: 하네스가 부르는 버전 확인 등 probe argv와 모르는 argv는 admission 없이 즉시 실제 CLI로 exec. 래퍼는 stdout에 아무것도 쓰지 않는다 (ACP·JSON-RPC·stream-json이 stdout을 쓴다).
- **통합 단계:** Tier A(upstream 무변경 래퍼) → Tier B(하네스 안 runtime backend, 별도 통합 브랜치). Upstream PR은 사용자 승인 뒤 (I-4).

## 2. T3 Code

### 2.1 확인된 사실

| 항목 | 내용 | 근거 |
|---|---|---|
| 구조 | 서버(Node, Effect) + 클라이언트. provider 드라이버는 `BUILT_IN_DRIVERS`에 하드코딩, 플러그인 메커니즘 없음 | SOURCE `apps/server/src/provider/builtInDrivers.ts:33-45` |
| 실행 파일 경로 설정 | 인스턴스별 `binaryPath`를 Codex, Claude, OpenCode, Antigravity, Grok, Fx, Kiro, Pi, Muse가 따른다. ACP Registry(Copilot 등)는 `commandPath` | SOURCE (보고서 §3) |
| 래퍼가 안 먹는 경우 | Cursor V2 (SDK worker, `binaryPath`는 죽은 V1 필드), Codex managed 모드, OpenCode 외부 `serverUrl`. Antigravity·ACP Registry는 basename(`agy`, `copilot`)으로 분기하므로 래퍼 파일 이름을 실제 이름과 같게. Claude는 `binaryPath`가 스크립트 확장자면 node로 실행하므로 확장자 없는 실행 파일로 | SOURCE §3 |
| scope | provider 실행마다 `systemd-run --user --scope --property=Delegate=yes --property=OOMPolicy=stop`으로 `t3code-<name>-<id>.scope`를 만들고 `app-t3code-agents-<hash>.slice` 아래 둔다. `app-t3code-agents.slice`에 RAM 기반 `MemoryHigh/MemoryMax` (이 호스트: 3.79 GiB / 5.68 GiB) | SOURCE `agentScope.ts:94,219-248`, LOCAL `systemctl --user show` |
| 종료 | 턴 취소 = 프로토콜 `interruptTurn`. 막힌 에이전트는 자기 scope에 `cgroup.kill`. 공유 scope는 그렇게 죽이지 않음 | SOURCE `agentScope.ts:364-428` |
| 재시작 | 서버 재시작 시 자기 slice의 남은 에이전트를 먼저 멈춘다 (같은 worktree에서 두 복사본 방지) | SOURCE `agentScope.ts:134-163` |
| 공유 프로세스 | Codex app-server, OpenCode server, Cursor worker는 여러 thread가 한 프로세스를 같이 씀 → **thread가 아니라 서버 단위로만** 스케줄·측정 가능 | SOURCE §5 |
| 리소스 모니터 | Rust 사이드카 `t3-resource-monitor` (protocol v3 NDJSON over stdio, PID 트리 CPU/RSS/IO) → Settings → Maintenance → Diagnostics. cgroup 필드 없음 | LOCAL 설치본 `resource-monitor/linux-x64`, SOURCE §8 |
| 기여 | 새 provider, 확장·플러그인, UI 개편 PR은 대체로 자동 종료. 버그 수정 환영, fork 허용 | SOURCE `CONTRIBUTING.md:8-31,44-80` |

### 2.2 Tier A: `binaryPath` 래퍼 (upstream 무변경)

```
T3 서버 ─▶ systemd-run --scope (t3code-claude-<id>.scope, Delegate=yes)
              └─▶ binaryPath = ~/.local/share/vivarium/t3code/claude   (래퍼, 확장자 없음)
                    └─ vivarium exec --integration t3code --adapter claude -- /home/…/.local/bin/claude "$@"
                         ├─ probe argv → 즉시 exec 실제 claude
                         └─ 세션 argv → reserve·admission → scope 안에 vivarium/workload 생성·이동 → 같은 PID로 exec
```

- Placement는 Nested (ARCHITECTURE §2.1, probe 결과로 결정). T3의 scope와 slice 한도는 그대로이고, Vivarium은 그 안의 `vivarium/` 하위 트리만 소유한다. probe가 실패하면(SP-3) 78로 거절하거나, 래퍼에 `--on-refusal=direct`를 넣었으면 그대로 실행하고 Adopt(관찰)로 등록 — T3 scope에서 빼내는 Standalone으로 바꾸지 않는다 (상위 한도 우회, D61).
- 래퍼 생성: `vivarium integrate t3code --agents claude,codex,opencode` 가 래퍼 파일을 만들고 **T3 설정에 넣을 경로를 출력만** 한다. T3 설정 파일이나 DB를 직접 쓰지 않는다 (I-5). 사용자가 T3 UI에서 `binaryPath`를 바꾼다. (**v0.2 미구현**: `vivarium integrate` 명령과 exec의 `--integration`/`--adapter` 플래그는 아직 없다.)
- 데몬 장애 시: 래퍼 기본값을 사용자에게 묻는다 (`--on-daemon-unavailable=fail|direct`). T3가 데몬 장애로 멈추지 않게 하려면 `direct` (ARCHITECTURE §2.5, D55).
- thread 매핑: 환경의 `T3CODE_THREAD_ID`가 있으면 `harness.session_id`로 기록 (드라이버별 존재 여부 UNCONFIRMED → SP-5).
- 공유 서버 드라이버(Codex app-server, OpenCode server)는 서버 프로세스 하나가 워커 하나다. 서브에이전트별 값은 `unavailable`.
- 축출: Nested 워커는 기본 `evictable = false`. 메모리 압박 시 `memory.high` 스로틀과 새 admission 차단만 한다. T3 쪽에서 보면 provider가 느려질 뿐 죽지 않는다.

### 2.3 Tier B: T3 안 runtime backend (통합 브랜치)

T3에는 플러그인 메커니즘이 없으므로 Tier B는 **T3 fork의 통합 브랜치**에서 한다. Upstream 제출은 사용자 승인 뒤이고, 기여 정책상 기능 PR은 닫힐 가능성이 높다는 점을 감안한다.

1. `AgentScope.wrap()`(모든 드라이버가 거치는 지점) 옆에 Vivarium 백엔드 선택지: 켜져 있으면 TS SDK로 `reservation.reserve`/`claim`을 하고, 래퍼 대신 직접 `vivarium exec`를 prefix로 붙인다. 드라이버마다 `binaryPath`를 바꿀 필요가 없어지고 Cursor V2 같은 우회 경로도 같은 지점에서 처리할 수 있는지 확인.
2. `worker.evict_requested` 구독 → T3의 정상 정리 경로(`interruptTurn` → 세션 해제)로 축출을 수행 → Nested 워커도 축출 후보가 될 수 있다.
3. `ResourceTelemetry` 수집 경로에 Vivarium 스냅샷 병합 (§2.4).

### 2.4 GUI Resource Monitor (T3)

- 가장 작은 변경: 서버의 `ResourceTelemetry`가 Electron 지표를 병합하는 것과 같은 방식으로 Vivarium `telemetry.snapshot`/`subscribe`를 `pid + startTime` 키로 병합 (SOURCE `ResourceTelemetry.ts:330-352`, `Model.ts:125-134`). scope 이름(`t3code-<name>-…`)으로 `provider-root` 분류.
- 화면: 기존 Diagnostics 화면과 디자인 시스템을 그대로 쓰고, N-9 항목(시스템 카운터, CPU·메모리 시계열, 워커별, 대기열·admission 사유, 압박, 장애·복구 이력, 연결 상태, unsupported 표시)을 추가. 예약과 실사용은 다른 열·다른 선으로.
- upstream 변경 없이 가능한 것: Vivarium 자체 화면(`vivarium top`, 또는 독립 웹 대시보드)에서 T3 scope → PID → thread를 상관시켜 보여 주기.

### 2.5 검증 (I-6)

격리된 T3 빌드(`v0.1.13`) + Vivarium `feat/v0.2` 데몬으로, Claude·Codex·OpenCode 드라이버 각각:

| 항목 | 방법 |
|---|---|
| provider 시작 | 래퍼 경유 세션 시작, 워크로드 PID = T3가 기록한 PID |
| 요청-응답·스트리밍 | 짧은 프롬프트 1회, 스트림 이벤트 수와 최종 결과가 래퍼 없을 때와 같은 형식 |
| stderr | provider stderr가 그대로 T3에 도착, Vivarium 출력 없음 |
| 취소 | T3 턴 취소 → provider 정상 처리, Vivarium 상태 갱신 |
| 정상 종료·비정상 종료 | 세션 종료, `kill -9` → T3가 보는 종료 원인과 Vivarium 이력 일치 |
| memory admission | 데몬 예약을 채워 둔 상태에서 새 세션 → 대기 후 시작, 대기 사유가 텔레메트리에 보임 |
| 자원 강제 | `memory.max` 초과 합성 부하 → `workload` cgroup 안에서만 OOM, T3 서버 무사 |
| worktree 보존 | 모든 시나리오 뒤 worktree와 미커밋 변경 그대로 |
| 데몬 복구 | 세션 중 데몬 재시작 → 워크로드 유지, 소유권 재검증, 텔레메트리 재개 |

## 3. Orca

### 3.1 확인된 사실

| 항목 | 내용 | 근거 |
|---|---|---|
| 정체 | Stably AI의 "ADE", MIT, 공개 소스 `github.com/stablyai/orca`. Electron/React + terminal daemon + orcad | SOURCE |
| 이 호스트 | **현재 Orca 실행 파일 없음** (`orca-ide` 미발견, 로그는 2026-11-25에서 끝남). 이전 기록상 1.4.266 | LOCAL |
| 실행 경로 | 터미널(TUI) 실행: PTY + 셸 줄. 채팅(구조화) 실행: 직접 spawn, stdio/ACP 또는 app-server | SOURCE §2a·2b |
| 명령 재정의 | 에이전트별 Command override(`agentCmdOverrides`): 터미널은 셸 줄로, 채팅은 binary + prefixArgs로 받는다. `dsh`·`antigravity`·`kiro` 채팅은 설정을 무시 | SOURCE §2c |
| 플러그인 훅 | `agent.launch.before`로 터미널 실행 명령·env를 실행마다 바꿀 수 있음 (약 2 s 뒤 fail-open, dispatch id는 안 보임, 채팅 적용 UNCONFIRMED) | SOURCE §2d |
| 워커 모델 | Run → Task → Dispatch → 터미널 또는 채팅. `worker_done` 뒤 약 2분 후 자동 해제. 조용한 종료는 Dispatch 실패. "Terminal closed by operator request"는 운영자 종료 | SOURCE §3 |
| worktree | 1.4.266 정리 규칙은 기본 전부 off. worker 정지·해제는 worktree를 지우지 않음 | SOURCE §4 |
| OS 경계 | Windows 로컬 작업 공간의 에이전트는 Windows 프로세스 → Linux cgroup 제어 불가. WSL 호스트(orcad) 또는 Linux `orca serve`/SSH 호스트의 에이전트만 대상 | SOURCE §5 |
| 자동화 | `orca-ide` CLI가 JSON 출력과 `--retry-request` 멱등성을 제공. 내부 WS/RPC는 비공개 | SOURCE §6 |
| GUI 확장 | 플러그인 패널·상태 표시줄 가능. 플러그인 워커의 네트워크·소켓 접근은 UNCONFIRMED | SOURCE §7 |

### 3.2 Tier A: Command override 래퍼

- 대상: **WSL 또는 Linux 실행 호스트**의 터미널 워커 (가능성 높음), 채팅 워커 (중간, 에이전트별 확인).
- Placement는 Standalone + InPlaceExec (Orca는 자체 위임 scope를 만들지 않음). `systemd-run --user --scope`를 거쳐 같은 PID로 exec하므로 프로세스 이름과 PTY foreground 판정이 유지된다. Orca의 terminal daemon이 상한 있는 slice 아래에 있으면 `parent_limit_escape`로 거절된다 (실측 필요).
- 한계: Command override는 에이전트 전역 설정이라 사람이 직접 연 탭도 래핑된다. 실행마다 구분하려면 `agent.launch.before` 훅으로 env 표시를 넣는다 (터미널만).
- Windows 로컬 작업 공간: `unsupported`로 표시하고 래핑하지 않는다 (C9).

### 3.3 Tier B: `orca-ide` CLI 미러 adapter

- `orca-harness`의 OrcaAdapter처럼 Run/Task 상태를 `worker-show/list --json`으로 읽어 Vivarium 워커와 상관시킨다. Vivarium이 Orca 워커를 시작·정지하지는 않는다 (Orca가 기록 시스템).
- Upstream 패치 제안(승인 뒤): 플러그인 host API에 `resources.read` 또는 소켓 접근, 실행 호스트별 `resourceBackend: none|vivarium` 선택지.

### 3.4 GUI (Orca)

- 1순위: 플러그인 패널 (플러그인 워커가 Vivarium 소켓에 접근할 수 있는지 10줄짜리 probe 플러그인으로 먼저 확인).
- 접근할 수 없으면: Orca 밖의 Vivarium 대시보드 + upstream 패치 제안. 이 경우 Orca GUI 통합은 **BLOCKED**로 기록하고 사용자 결정 (MASTER_SPEC Q2).

### 3.5 선행 조건과 검증

- Orca 설치 복구 필요 (현재 없음). 복구 뒤 `orca-ide status`, `agent installed`, 에이전트별 Command override 실측.
- 검증 항목은 T3 §2.5와 같고, Orca 종료 원인 문자열(정상, `kill -9`, 패널 닫기)과 Vivarium 이력을 대조한다.

## 4. 열린 확인 항목 (스파이크)

| ID | 내용 | 영향 |
|---|---|---|
| SP-3 | 위임 scope 안에서 payload가 `cgroup.subtree_control`을 켜고 하위 cgroup을 만들 수 있는지, systemd가 되돌리지 않는지 (관찰한 T3 scope의 `subtree_control`은 비어 있었음). 실행 중인 T3 scope가 아니라 **직접 만든 테스트용 위임 scope**로 실측 | **통과 (2026-12-10, L3, L5)**. T3의 `OOMPolicy`는 provider마다 다름(L4: claude=stop, opencode=continue) → 실행마다 probe: 컨트롤러 활성화·한도·부모 한도 우선·leaf kill·속성 변경 뒤 유지·하네스 stop 시 정리 모두 확인. 단 `OOMPolicy=stop`이면 leaf OOM이 scope 전체를 멈춤 → Nested 한도는 기본 `memory.high` (D77) |
| SP-5 | 드라이버별 `T3CODE_THREAD_ID` 존재, 공유 서버의 최초 실행 cwd, 드라이버별 probe argv 목록 | 세션 매핑과 probe 통과 규칙 |
| SP-6 | Orca 플러그인 워커의 소켓 접근 | Orca GUI 범위 |
| — | `systemd-run --user --scope`가 같은 PID로 exec하는지 | **확인됨** (LOCAL 2026-12-09: `bash` PID 33949 → scope 안 `sh` PID 33949, cgroup `app.slice/vivarium-sp0c-33949.scope`) |
