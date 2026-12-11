# Vivarium v0.2 아키텍처

상태: **구현 반영 중(Phase 2 완료, Phase 3 예정)** · 요구 사항 ID는 [MASTER_SPEC_V0.2.md](MASTER_SPEC_V0.2.md) 기준

## 1. 계층

```
 하네스 (T3 Code, Orca, 스크립트)        CLI / TUI (vivarium run, top, ...)
        │  TS SDK · Python SDK                  │
        ▼                                        ▼
 ┌─────────────────────── JSON-RPC 2.0 over Unix socket (본인 UID, 0600) ───────────────────────┐
 │  api.* (버전·capability)  reservation.*  worker.*  telemetry.*  policy.*  provider.*  (v0.1 메서드 유지; 대부분 **v0.2 미구현**, §8 참조) │
 └───────────────────────────────────────────────┬──────────────────────────────────────────────┘
                                                 ▼
 ┌──────────────────────────── vivarium-daemon ────────────────────────────┐
 │ Engine (단일 스케줄러 스레드)                                            │
 │   Reservation 상태 기계 ── Admission (core) ── Pressure (core) ── Gate    │
 │   Telemetry Hub (스냅샷 + 순번 이벤트, 구독자별 유한 버퍼)               │
 │   Store (SQLite WAL, synchronous=FULL)                                  │
 │ Workers (launch / stop / evict / monitor / pressure)                     │
 │   Placement(Standalone|Nested|Adopt) × Launch × I/O                     │
 │   ProviderRegistry: adapter 선택, capability, 명령 구성, 이벤트 변환     │
 └───────────────┬─────────────────────────────────┬────────────────────────┘
                 ▼                                 ▼
        vivarium-sys (Platform)            vivarium-providers (adapter들)
        cgroup v2, systemd scope,          codex, claude, gemini, opencode,
        /proc, pidfd, tmux, worktree        copilot, aider, cursor, qwen, generic
```

새 crate는 `vivarium-providers` 하나다 (P-1). Admission, Scheduler, Platform은 provider를 모른다. provider 이름으로 분기하는 코드는 이 crate 밖에 두지 않는다 (CI에서 `grep`으로 검사).

## 2. 실행: Placement × Launch × I/O (R-1, PL-*)

v0.1의 `Backend` trait(`engine.rs:61`)과 `OwnershipRecord`(`core/lib.rs:293`)는 tmux 전용 필드를 가진다. v0.2는 실행을 세 축으로 나누고, 하네스 이름이 아니라 **하네스 capability + 실행 시점 cgroup 환경 검사**로 조합을 고른다. 특정 하네스용 분기는 두지 않는다 (D44, 2026-12-09 승인).

| 축 | 값 | 뜻 |
|---|---|---|
| **Placement** (cgroup 계층에서 어디, 누구 소유) | `Standalone` · `Nested` · `Adopt` | 아래 §2.1 |
| **Launch** (프로세스를 어떻게 만드나) | `Terminal`(tmux) · `InPlaceExec`(같은 PID로 exec) · `DaemonSpawn`(데몬이 만들고 fd 전달) · `None`(이미 실행 중) | §2.4 |
| **I/O** (provider가 보는 입출력) | `Tty`(tmux 또는 PTY) · `Stdio` | §2.5 |

허용 조합: Standalone × {Terminal, InPlaceExec, DaemonSpawn}, Nested × {InPlaceExec}, Adopt × {None}. 나머지는 계약에서 막는다.

### 2.1 Placement 전략

```rust
enum PlacementKind { Standalone, Nested, Adopt }

trait PlacementStrategy {
    fn kind(&self) -> PlacementKind;
    /// 실행 전 검사. 부작용 없음. 실패하면 진단 코드 목록 (§2.6).
    fn probe(&self, ctx: &PlacementContext) -> Result<PlacementPlan, Vec<Diagnostic>>;
    /// 워크로드 코드가 돌기 전에 cgroup을 만들고 컨트롤러·한도를 쓰고 다시 읽어 확인 (R-3).
    fn prepare(&self, plan: &PlacementPlan, limits: &Limits) -> Result<PreparedCgroup>;
    /// admission 도메인: 이 워크로드가 속하는 모든 조상 한도 (§2.2).
    fn admission_domains(&self, plan: &PlacementPlan) -> Vec<DomainRef>;
    /// U_i를 읽는 단 하나의 cgroup (§2.3).
    fn accounting_node(&self, plan: &PlacementPlan) -> AccountingNode;
    /// Vivarium이 쓰기·kill할 수 있는 가장 바깥 cgroup. 그 위는 절대 쓰지 않음.
    fn control_boundary(&self, plan: &PlacementPlan) -> Option<CgroupRef>;
    /// 종료 책임 (§2.7).
    fn responsibility(&self, plan: &PlacementPlan) -> Responsibility;
    /// 데몬 재시작·하네스 재시작 뒤 재검증과 정리 (§2.8).
    fn recover(&self, record: &OwnershipRecord) -> RecoveryAction;
}
```

| 전략 | cgroup | Vivarium이 쓸 수 있는 범위 | 쓰는 경우 |
|---|---|---|---|
| **Standalone** | Vivarium 소유 scope (`<설정한 slice>/agent-<id>.scope`) | scope 전체 | `vivarium run`, `worker.start`, 그리고 **위임 scope도 상한 있는 조상도 없는** 호출자의 `exec` |
| **Nested** | 호출자의 위임된 cgroup 안 하위 트리 `<host>/vivarium/workload` | `<host>/vivarium` 이하만. `<host>`의 `cgroup.subtree_control`은 하위 트리를 만들기 위해 한 번 켜는 것만 허용 | 호출자가 위임 cgroup의 유일한 프로세스일 때 (예: T3 Code의 provider scope) |
| **Adopt** | 기존 프로세스의 현재 cgroup (옮기지 않음) | 없음 (관찰 전용). 그 cgroup이 Vivarium이 만든 것이고 소유 증명이 맞을 때만 제어로 승격 | `vivarium adopt <pid>`, 데몬 장애 중 `direct`로 실행된 하네스 워크로드, 공유 서버 프로세스 |

**선택 알고리즘** (`exec`, `worker.start` 공통, 하네스 이름을 보지 않음):

1. 요청에 `placement`가 고정되어 있으면 그 전략의 `probe`만 실행. 실패하면 거절.
2. 하네스 capability(§2.9)가 `tracks_pid = true`면 Launch는 `InPlaceExec`만 허용 (PID 유지).
3. 호출자 cgroup 검사: 위임된 cgroup이고(§2.6 조건) 호출자가 그 안의 유일한 프로세스면 → **Nested**.
4. 호출자 cgroup이 위임은 아니지만 조상 중 `memory.max`/`memory.high`가 유한한 곳이 있으면 → Standalone으로 옮기면 그 한도를 벗어나므로(§2.2) **거절** (`parent_limit_escape`). 정책 `placement.allow_parent_limit_escape = true`(전역 설정 전용)일 때만 Standalone 허용, 이벤트 기록.
5. 그 밖에는 → **Standalone**.
6. 이미 실행 중인 프로세스를 등록하는 요청은 → **Adopt**.

### 2.2 상위 cgroup 한도 우회 방지

- 워크로드를 하네스가 걸어 둔 한도(조상 slice의 `memory.max`/`memory.high`/`cpu.max`/`pids.max`) **밖으로 옮기지 않는다.** Nested는 구조상 그 안에 있고, Standalone은 §2.1 4단계에서 막는다.
- Vivarium은 `control_boundary` 위의 어떤 cgroup 파일에도 쓰지 않는다. 하네스 scope·slice의 한도, `cgroup.kill`, `cgroup.procs`는 건드리지 않는다 (Nested의 `<host>/cgroup.subtree_control`에 컨트롤러를 켜는 것만 예외이고, 이것은 위임 받은 쪽(payload)의 권한이다).
- 자식에 쓰는 `memory.max`는 커널이 조상 한도로 이미 잘라 쓰지만, 사용자에게 보이는 값이 실제와 다르지 않도록 **유효 한도 = min(요청값, 조상 경로의 가장 작은 유한 한도)**를 계산해 텔레메트리에 함께 표시한다.
- admission 도메인 = 워크로드 cgroup의 **모든 조상** 중 유한 한도가 있는 곳 + 호스트 (v0.1 D29를 Nested까지 일반화). `A_d - H_d`가 가장 작은 도메인이 결정한다. 하네스 slice가 가장 빡빡하면 그 한도 안에서만 admission한다.

### 2.3 부모·자식 중복 집계 방지

규칙:

1. 예약 하나 = `accounting_node` 하나. U_i는 그 cgroup의 `memory.current`만 쓴다.
2. 두 예약의 accounting node는 **서로 조상·자손이 될 수 없다.** 등록할 때 검사하고, 겹치면 두 번째를 거절한다 (`accounting_overlap`). 예: 하네스 scope 전체를 adopt한 상태에서 그 안에 Nested 워커를 만들면 거절하거나, adopt를 측정 전용(예약 없음)으로 바꾼다.
3. 빌드 cgroup(`workload/builds/<id>`)은 v0.1처럼 에이전트 예약 안의 하위 항목으로만 센다 (별도 R_i가 아님, v0.1 VIV-001/005 수정 유지).
4. 도메인 계산: 도메인 d의 `A_d`는 그 cgroup의 실측(`limit - memory.current`)이라 하위의 실사용이 이미 들어 있다. 그래서 도메인 d에 대해 더하는 것은 **d의 자손인 예약의 미사용분** `max(0, R_i - U_i)`뿐이다. d 밖의 예약은 d에 넣지 않는다 (v0.1은 도메인이 하나의 사슬이라 문제가 없었지만, Nested가 생기면 도메인이 트리가 된다).
5. Docker 컨테이너는 v0.1처럼 자기 cgroup으로 따로 센다. Nested 워커가 띄운 컨테이너도 워커의 R에 넣지 않는다.

이 규칙은 단위 테스트(트리 모양 도메인 + 예약 조합 행렬)와 실제 cgroup 테스트(중첩된 slice에서 합성 부하)로 검증한다.

### 2.4 Launch

- **Terminal:** v0.1 그대로 (Standalone, tmux, `OwnershipLeg::Terminal`). 기본 실행 방식 유지 (R-7).
- **InPlaceExec:** `vivarium exec`가 admission·준비를 끝낸 뒤 **같은 PID로** 실제 CLI를 `exec`한다. Standalone이면 `systemd-run --user --scope`를 거친다 (scope 모드는 fork하지 않고 자기 프로세스를 새 scope에 넣은 뒤 명령을 exec한다 — LOCAL 확인 2026-12-09, PID 33949 유지). Nested면 자기 위임 cgroup 안의 하위 cgroup으로 자신을 옮긴 뒤 exec한다. PID, stdio, 제어 터미널, 시그널, 종료 코드가 호출자가 보던 그대로다. probe argv(버전 확인 등)와 모르는 argv는 admission 없이 바로 exec한다. 래퍼는 stdout에 아무것도 쓰지 않는다.
- **DaemonSpawn:** 데몬이 Vivarium scope 안에 supervisor를 만들고, 호출자의 stdio fd를 `SCM_RIGHTS`로 받아 그대로 준다. 데몬·클라이언트는 바이트를 복사하지 않는다 (바이너리 안전, backpressure 없음). supervisor는 v0.1 pane supervisor 확장(subreaper, GO 전 exec 금지, 종료 상태 파일). 클라이언트는 시그널을 `worker.signal`로 넘기고, 소켓이 끊기면 데몬이 adapter `on_client_loss`(기본 SIGTERM → 유예 → `cgroup.kill`) 적용. **v0.2 미구현**: 어댑터 trait에 `on_client_loss` 훅은 아직 없다. 재연결은 `worker.attach_client(worker_id, lease)`. PID가 바뀌므로 `tracks_pid` 하네스에는 쓰지 않는다. Node는 `SCM_RIGHTS`를 기본으로 못 받으므로 TS SDK는 `vivarium exec` 자식 프로세스를 쓴다.

**DaemonSpawn 구현 요구 (SP-1·SP-2·SP-4에서 발견, D45·D46·D70과 모순 없음):** supervisor는 exec 전에 상속된 `SIG_IGN`(특히 SIGPIPE)을 기본값으로 되돌린다; PTY 세션을 공유하는 동안 supervisor는 job-control 시그널을 무시하고, 워크로드를 전경 프로세스 그룹으로 만들 때 `tcsetpgrp` 주변에서 SIGTTOU를 무시한다; argv는 끝까지 바이트로 다룬다(`args_os`, 비 UTF-8 허용); 데몬 재시작 뒤 supervisor는 namespace init으로 재부모화되므로 회수는 상태 파일 sweep으로 한다.

### 2.5 I/O

- `Stdio`: 위 Launch 그대로 (파이프가 그대로 이어짐).
- `Tty`: InPlaceExec는 호출자의 PTY를 그대로 물려받는다. Standalone 대화형 실행 중 tmux를 쓰지 않는 경우(`vivarium run --mode pty`)는 데몬이 `openpty`로 PTY를 만들어 slave를 supervisor의 제어 터미널로 주고 master fd를 클라이언트에 돌려준다. 중계와 SIGWINCH → `TIOCSWINSZ`는 클라이언트가 한다. 데몬은 바이트 경로에 없다. 끊기면 master를 보관 후 hangup하는 정책(`pty.hold_s`)은 **v0.2 미구현**이다.

### 2.6 위임·컨트롤러 검사와 거절 진단

`probe`가 확인하는 것 (Nested 기준, Standalone은 v0.1 doctor 검사 + 2.1의 4단계):

| 검사 | 방법 | 실패 코드 |
|---|---|---|
| cgroup v2 단일 계층 | `/proc/self/mountinfo`의 cgroup2 | `cgroup_v1` |
| 위임 여부 | cgroup 경로의 마지막 이름(unit 이름)으로 `systemctl --user show -p Delegate -p DelegateControllers <unit>` (시간 제한 있는 실행). systemd 밖에서 위임된 cgroup은 `placement.delegated_roots`(전역 설정)에 명시한 경로만 인정. cgroupfs xattr는 이 호스트에서 일반 사용자에게 보이지 않았다 (LOCAL 2026-12-09: T3 scope에서 `listxattr` 결과 없음, `Delegate=yes DelegateControllers=cpu cpuset io memory pids`) | `not_delegated` |
| 소유 UID | 디렉터리와 `cgroup.procs`, `cgroup.subtree_control`, `cgroup.kill`의 소유자 = 본인 UID, 쓰기 가능 | `foreign_owner` |
| 유일한 프로세스 | `cgroup.procs`에 자기 PID만 (내부 프로세스 금지 규칙 때문에 하위 트리를 만들려면 필요) | `not_sole_process` |
| 일반 도메인 cgroup | `cgroup.type = domain` (threaded 불가) | `threaded_cgroup` |
| 컨트롤러 | 대상의 `cgroup.controllers`에 `memory`, `cpu` (`pids`, `io`는 있으면 사용) | `controller_missing:<name>` |
| 컨트롤러 켜기 | `cgroup.subtree_control`에 `+memory +cpu` 쓰고 다시 읽기, 하위 `workload`의 `memory.max` 쓰고 다시 읽기 | `controller_enable_failed` |
| 유지 | 모니터 tick마다 컨트롤러와 한도를 다시 읽음. 사라지면 워커를 `degraded`로 표시하고 이벤트 | (런타임) `controller_lost` |
| 실행 파일 | Windows 실행 파일(`/mnt/<드라이브>/…`, PE 헤더) | `windows_binary` |
| systemd user | Standalone InPlaceExec에 필요한 user manager | `no_systemd_user` |

거절은 조용히 약하게 동작하지 않는다는 뜻이다 (O-8): `exec`는 **종료 코드 78(EX_CONFIG)**와 stderr 한 줄(`vivarium: refused: <code>: <설명과 해결 방법>`)로 끝나고, 데몬이 없을 때는 75. `vivarium doctor --placement` 플래그와 `api.capabilities` 메서드는 **v0.2 미구현**이다(현재 `vivarium doctor`는 호스트 검사만 제공한다). 하네스 래퍼에서 실패 시 직접 실행을 원하면 `--on-refusal=direct`를 래퍼 파일에 명시해야 하고, 그때 워크로드는 Adopt(관찰 전용)로 등록된다.

### 2.7 소유권과 종료 책임

| 전략 | 프로세스 소유 | cgroup 소유 | 종료 책임 | Vivarium이 할 수 있는 것 |
|---|---|---|---|---|
| Standalone | Vivarium | Vivarium scope | Vivarium (stop, evict) | 전부 (v0.1과 같음) |
| Nested | 하네스 (부모 = 하네스) | 호스트 cgroup = 하네스, `<host>/vivarium` 이하 = Vivarium | **하네스**. Vivarium은 한도·스로틀만. kill은 하네스 capability `accepts_vivarium_kill` 또는 Tier B의 `evict_requested` 처리 등록이 있을 때만, 그리고 `<host>/vivarium/workload`까지만 | `memory.high`(기본), `memory.max`(옵트인, §2.11), `memory.reclaim`, `cpu.max`, `cpu.weight`, freeze(빌드 자식만, v0.1 규칙). 하네스 unit 속성은 바꾸지 않음 |
| Adopt | 원래 주인 | 원래 주인 | 원래 주인 | 측정·표시. 제어 승격 조건 충족 시에만 Standalone 수준 |

종료가 겹칠 때: 하네스가 자기 scope를 `cgroup.kill`하면 Vivarium의 하위 트리도 같이 사라진다. Vivarium은 이것을 정상 종료(`ended_by = harness`)로 기록하고 예약을 해제한다. Vivarium이 축출로 `workload`를 죽인 경우는 `ended_by = vivarium_evict`로 기록하고, Tier B 하네스에는 사전에 `evict_requested`를, Tier A에서는 사후 이벤트를 보낸다.

### 2.8 하네스 종료·재시작과 정리

**v0.2 미구현**: `harness.register/heartbeat/unregister`와 `state.resync` RPC는 아직 없다. 현재는 `vivarium-cli` 클라이언트만 사용한다.

- **하네스 등록:** `harness.register{name, instance_id, capabilities}` → `harness_lease`(무작위 토큰) + heartbeat 주기. Tier A 래퍼는 등록하지 않아도 되고, 이 경우 워커는 `harness = unregistered:<환경에서 읽은 이름>`으로 묶인다.
- **하네스 연결이 끊기면** (heartbeat 없음 `harness.lease_ttl_s`, 기본 30 s):
  - 그 하네스의 `Requested`/`Queued`/`Reserved` 예약 → 해제 (아직 프로세스가 없으므로 안전).
  - `Starting`/`Active` 워커 → Vivarium이 죽이지 않는다 (종료 책임은 하네스, §2.7). 상태를 `harness_lost`로 표시하고 계속 측정.
  - 워커 cgroup이 비면(`cgroup.events populated=0`) 또는 사라지면 → 예약 해제 (v0.1 D7: 긍정 증거로만 해제).
- **하네스가 재시작해서 다시 등록하면** 같은 `instance_id` + 이전 `harness_lease`로 `state.resync` → 살아 있는 자기 워커를 다시 묶는다. T3처럼 재시작 때 남은 에이전트를 먼저 멈추는 하네스는 그 결과(cgroup 비워짐)를 위 규칙으로 정리한다.
- **데몬이 재시작하면:** SQLite의 각 워커를 전략별 `recover`로 다시 검증 (§3). 증명이 맞으면 계속, 맞지 않으면 관찰 전용. 예약은 워크로드가 살아 있는 동안 유지 (재시작 중에 이중 admission 없음: 복구가 끝나기 전에는 새 admission을 받지 않는다, v0.1 규칙).
- **고아 정리:** 주기적 reconcile이 "예약은 있는데 cgroup이 없음/비어 있음"을 찾아 해제하고, "Vivarium이 만든 하위 cgroup인데 DB 기록이 없음"은 비어 있으면 지우고 프로세스가 있으면 Adopt(관찰)로 올린다.

### 2.9 하네스 capability

하네스는 이름이 아니라 capability로 기술한다. Tier A 래퍼는 래퍼 파일에 선언하고, Tier B는 `harness.register`로 보낸다.

| capability | 뜻 | 쓰임 |
|---|---|---|
| `tracks_pid` | 하네스가 provider PID를 추적 | Launch = InPlaceExec 강제 |
| `provides_delegated_cgroup` | provider마다 위임 cgroup을 준다 | Nested 후보 (실제 판정은 probe) |
| `owns_termination` | 하네스가 provider를 직접 정리 | 기본 true. Nested 종료 책임 |
| `accepts_vivarium_kill` | Vivarium이 축출로 죽여도 됨 | Nested 축출 허용 |
| `evict_callback` | `evict_requested`를 받아 스스로 정리 | Nested 축출을 하네스 경로로 |
| `accepts_scope_termination` | Vivarium이 건 `memory.max`의 OOM이 하네스 scope 전체 종료로 이어질 수 있음을 수용 | `accepts_vivarium_kill`과 함께 있을 때만 Nested `memory.max` 허용 (§2.11) |
| `shared_process_workers` | 한 프로세스가 여러 thread/서브에이전트를 섬김 | 측정 단위 = 프로세스, 하위 단위 `unavailable` |
| `restart_policy` | `kills_leftovers` / `keeps_running` | 재시작 정리 방식 문서화 |
| `session_id_env` | 세션 ID를 담은 환경 변수 이름 | 텔레메트리 계층 매핑 |

T3 Code와 Orca의 값은 조사 결과로 [INTEGRATION.md](INTEGRATION.md)에 표로 둔다. 새 하네스도 이 표만 채우면 같은 Placement 인터페이스를 쓴다.

### 2.10 Adopt 재검증

`adopt <pid>` (또는 장애 중 `direct`로 실행된 워크로드 등록) 순서 (**v0.2 미구현**: `vivarium adopt` 명령은 아직 없다):

1. 프로세스 식별: `/proc/<pid>/stat` start ticks, boot_id, `/proc/<pid>/cgroup` 경로와 그 cgroup inode, 실행 파일, 본인 UID인지.
2. 트리: 같은 cgroup의 `cgroup.procs`와 `/proc/*/stat` 부모 사슬로 자손 목록.
3. 사용량: 프로세스가 cgroup을 혼자(자손 포함) 차지하면 그 cgroup의 `memory.current`(정확). 다른 프로세스와 cgroup을 같이 쓰면 트리 PSS 합(근사)으로 표시하고 `approximate`로 표기. **근사값은 admission의 U로 쓰지 않는다** (U = 0으로 둬 과소 예약 방지).
4. 중복 집계 검사 (§2.3 규칙 2).
5. 기록: 관찰 전용 + 예약 0 (사용자가 `--reserve`를 주면 그 값, U 규칙은 위와 같음).
6. 매 tick 재검증: 1번 식별자 중 하나라도 바뀌면(PID 재사용, cgroup 이동) 즉시 등록 해제하고 이벤트. 제어 승격은 2.1 표의 조건일 때만.

### 2.11 Nested 메모리 정책 (D77, 2026-12-10 승인)

**전제.** Nested에서 호스트 cgroup의 생명주기 정책은 하네스 것이다. Vivarium은 하네스 unit의 `OOMPolicy`, `MemoryMax`, `MemoryHigh` 등 어떤 속성도 바꾸지 않는다 (`set-property`, drop-in, D-Bus 호출 모두 금지). SP-3 실측(DECISIONS L3): 호스트 scope가 `OOMPolicy=stop`이면 `vivarium/workload` 안의 커널 OOM kill 하나로 systemd가 **하네스 scope 전체**를 멈춘다. systemd는 unit cgroup의 계층 `memory.events`를 보므로 하위 cgroup으로 숨길 수 없다.

**기본 정책 = admission + `memory.high` + 선제적 압박 대응.** Nested 워커의 예약은 admission 도메인 트리(§2.3)로 막고, 워크로드 leaf에는 `memory.high`만 건다. `memory.max`는 기본 비활성이다.

**`memory.high`는 절대 상한이 아니다.** `memory.high`를 넘으면 커널이 그 cgroup의 할당을 회수·지연시킬 뿐, 할당 자체를 거부하지는 않는다. 회수할 수 없는 메모리(익명 메모리 + swap 0)가 계속 늘면 사용량은 `memory.high`를 넘어 계속 오르고, **조상 cgroup의 `memory.max`(예: T3 agents slice)에 닿으면 그 조상에서 커널 OOM이 난다.** 그 결과는 하네스의 `OOMPolicy`대로(예: `stop`이면 scope 전체 종료)이며 Vivarium은 이를 막을 수단이 없다. 따라서 Vivarium은 Nested에서 **OOM 방지를 보장하지 않는다.** 확률을 낮출 뿐이며, 문서·CLI·API 어디에서도 보장으로 표현하지 않는다.

**`memory.max` 옵트인.** 워크로드 leaf의 `memory.max`는 하네스가 다음 두 capability를 **모두** 선언했을 때만 쓴다: `accepts_vivarium_kill`(워커 강제 종료 수용)과 `accepts_scope_termination`(그 OOM이 하네스 scope 전체 종료로 이어질 수 있음을 수용). 하나라도 없으면 설정 `placement.nested.memory_max`가 켜져 있어도 거절하고 진단 `hard_limit_not_accepted`를 낸다. probe는 호스트 unit의 `OOMPolicy`를 읽어 `placement.probe` 결과(`host_oom_policy`)와 텔레메트리에 싣는다.

**압박 감지 (도메인마다, 1 s tick).** 대상 = 호스트 cgroup과 그 위의 유한 한도 조상 전부(§2.3 도메인).

| 지표 | 원천 | 쓰임 |
|---|---|---|
| 사용량 | `memory.current` | 여유 = 한도 − 사용량 |
| 한도 | `memory.max`, `memory.high` (`max`는 무한) | 유한한 것 중 가장 낮은 값이 유효 한도 |
| 이벤트 | `memory.events`의 `high`, `max`, `oom`, `oom_kill` 증가분 | `high` 증가 = 스로틀 중, `max` 증가 = 상한 회수 실패 직전, `oom_kill` = 이미 OOM |
| PSI | 그 cgroup의 `memory.pressure` (`some`/`full` avg10) | 회수 지연 정도 |

읽을 수 없는 지표(권한, 파일 없음, PSI 비활성)는 0이 아니라 `{"unavailable": "<reason>"}`으로 기록한다 (T-2). **사용량이나 한도를 읽을 수 없는 도메인은 `unknown` 상태**로 두고, 그 도메인으로 새 워커를 admission하지 않는다 (fail-closed, 진단 `domain_metrics_unavailable`). PSI만 없으면 나머지 지표로 판정하고 판정 근거에 PSI `unavailable`을 남긴다.

**압박 단계와 대응 순서.** 기준값은 설정 키이며 기본값은 측정 전 제안값이다 (D57: 벤치마크 전에는 기본값 확정 안 함).

| 단계 | 진입 조건 (하나라도) | 대응 (앞 단계 대응 유지) |
|---|---|---|
| Elevated | 여유 < 유효 한도의 20 %, PSI some avg10 ≥ 10 | 1. 신규 워커 실행 제한 (그 도메인 admission 대기) · 2. Build gate 동시성 축소 |
| High | 여유 < 10 %, `memory.events.high` 증가, PSI full avg10 ≥ 5 | 3. 메모리 회수 (워크로드 leaf `memory.reclaim`, 커널 미지원이면 `unavailable`) · 4. `memory.high` 하향으로 큰 워커부터 스로틀 |
| Critical | 여유 < 5 %, `memory.events.max` 증가, High 상태에서 회수 실패(3·4 뒤에도 여유 미회복) | 5. 체크포인트 저장 (W-1·W-2 규칙, 커밋 객체만) · 6. 하네스에 종료 또는 재개 요청 (`evict_requested`/`pause_requested` 이벤트, `evict_callback` 하네스) · 7. **명시적으로 허용된 경우에만** 워커 종료 (`accepts_vivarium_kill`, `<host>/vivarium/workload`까지만, `ended_by = vivarium_evict`) |

7을 할 수 없으면 Vivarium은 6에서 멈추고 상태를 `critical_unresolved`로 보고한다. 이후 조상 한도 OOM이 나면 그건 하네스 정책의 결과다.

**`memory.high` 초과 = 사실상 정지 (SP-3b, K).** swap 0에서 익명 메모리가 leaf `memory.high`를 넘으면 커널 스로틀로 10 MiB당 할당 시간이 0.1 s → 5 s → 56 s로 늘고 PSI full이 ~98 %가 된다. 300 s 동안 조상 한도(400 MiB)의 절반에도 닿지 않았다. 그래서: (1) leaf `memory.high`는 정상 동작에서 닿지 않도록 예약량 위에 여유를 두고 건다 (기본 `R × placement.nested.high_margin`, 제안 1.25); (2) leaf PSI full avg10 ≥ `pressure.stall_full_avg10`(제안 50)가 `pressure.stall_s`(제안 30 s) 이상 이어지거나 `memory.events.high`가 오르는데 사용량이 내려가지 않으면 그 워커는 **Critical(정지 상태)** 로 보고 체크포인트 + 하네스 요청 단계로 간다 — 조상 OOM을 기다리지 않는다; (3) 스로틀로 멈춘 워커를 "정상 실행 중"으로 표시하지 않는다 (텔레메트리 `throttled_stall`). 위 1.25 · 50 · 30 s는 **검증되지 않은 초기 휴리스틱**이며 실제 워크로드 측정 뒤 확정한다 (D57).

**`throttled_stall` 판정 (D88).** PSI 하나로 정하지 않는다. 같은 창(`pressure.stall_s`)에서 네 신호를 함께 본다: (a) leaf PSI full avg10, (b) 작업 진행 — adapter가 주는 진행 신호(출력 바이트·이벤트·CPU 시간 증가)가 멈췄는지, (c) `memory.events.high` 증가량, (d) 사용량 변화(오르지도 내리지도 않고 `memory.high` 근처에 머묾). (a)와 (c)가 임계를 넘고 (b)·(d) 중 하나 이상이 정지를 가리킬 때만 `throttled_stall`. 진행 신호를 줄 수 없는 adapter는 (b)를 `unavailable`로 두고 판정 근거에 남긴다.

**하네스 요청 무응답·미지원 (D88).** `evict_requested`/`pause_requested`는 `harness.request_timeout_s`(기본 30 s, 휴리스틱) 안에 ack가 없거나 하네스가 `evict_callback`이 없으면: Vivarium은 죽이지 않는다 (`accepts_vivarium_kill`이 없을 때). 그 워커를 `critical_unresolved`로 표시하고, 그 도메인의 신규 admission을 계속 막고, 이벤트·텔레메트리·`vivarium ls`/`top`으로 사용자에게 알리고 (`vivarium status` 명령은 **v0.2 미구현**), 요청을 지수 간격으로 다시 보낸다(최대 `harness.request_retries`). `accepts_vivarium_kill`이 있으면 체크포인트 결과와 무관하게 유예 뒤 leaf만 종료한다(v0.1 D9의 "체크포인트 필수"는 Vivarium이 소유한 Standalone 워커에만 적용, Nested 강제 종료는 하네스가 미리 수용한 경우).

**체크포인트 실패·타임아웃 (D88).** 체크포인트(커밋 객체 생성)는 압박 중에 실패하거나 멈출 수 있다. 별도 프로세스로 `checkpoint.timeout_s`(기본 20 s)를 걸고, 그 프로세스는 가능하면 압박받는 leaf 밖(Vivarium manager cgroup)에서 돌린다. 실패·타임아웃이면 부분 객체를 남기지 않고(임시 ref 삭제), 결과를 `checkpoint_failed{reason}`으로 기록하고 다음 단계로 간다 — 체크포인트 실패를 성공으로 쓰지 않고, 실패했다고 대응을 멈추지도 않는다. Standalone 축출은 v0.1 D9대로 체크포인트 실패 시 축출하지 않고 `critical_unresolved`.

**`OOMPolicy=continue`의 OOM (D88).** supervisor·scope가 살아 있어도 워커 프로세스가 OOM kill되면 그 워커는 **실패**다 (`ended_by = oom`, 종료 상태 = 실패, 하네스에 실패 이벤트). 예약은 leaf `populated=0`(긍정 증거)에서 해제하고, supervisor 생존을 작업 성공으로 기록하지 않는다. 같은 leaf에 남은 자손이 있으면 그 자손이 사라질 때까지 예약 유지. 사후 `Result=success`는 `--collect`된 scope에서 믿을 수 없으므로 OOM 판정은 `oom_kill` 증가분과 journal로 한다.

**검증 구분.** 모든 Spike(SP-1~SP-5, SP-3b)는 Runtime 구현 뒤 같은 시나리오의 자동화된 회귀 테스트로 다시 검증한다 (D83). 이 절의 근거는 두 층으로 나눠 기록한다 (EVIDENCE.md): K = 커널·systemd 거동 실측 (SP-3, SP-3b; Vivarium 코드 없이), P = Vivarium 정책 구현 검증 (PL-10, Phase 2 구현 뒤). K가 통과했다고 P를 통과로 쓰지 않는다. `OOMPolicy=stop`과 `continue`의 실제 차이는 K로 기록한다.

**OOM 뒤 정리.** 도메인의 `oom_kill` 증가를 보면: (a) 호스트 cgroup이 사라졌거나 `populated=0`이면 그 안 예약을 모두 해제하고 워커를 `ended_by = harness_oom_policy`로 닫는다; (b) 호스트가 살아 있고 workload leaf만 비었으면 그 워커만 `ended_by = oom`으로 닫는다; (c) 둘 다 아니면 예약 유지 + 이벤트. 해제는 v0.1 D7처럼 긍정 증거로만 한다.

### 2.12 TOCTOU와 실행 중 재검증 (D80)

probe 결과를 실행 순간까지 믿지 않고, 최초 결과도 실행 내내 믿지 않는다.

**probe 지문.** `placement.probe`는 판정과 함께 지문을 남긴다: 호출자 cgroup에서 루트까지 각 노드의 (경로, inode, 소유 UID, `cgroup.type`), 유한 한도 조상의 `memory.max`·`memory.high`, 호스트 unit의 `Delegate`·`DelegateControllers`·`OOMPolicy`, 호스트의 `cgroup.controllers`, 호출자의 유일 프로세스 여부.

**실행 직전 재검증 (prepare).**
1. 호스트 cgroup 디렉터리를 `O_PATH|O_DIRECTORY`로 열고 `fstat` inode가 지문과 같은지 본다. 이후 모든 쓰기(`mkdir`, `cgroup.procs`, `subtree_control`, 한도)는 이 dirfd 기준 `openat`/`mkdirat`으로 한다 (경로 바꿔치기·rename 경쟁 차단).
2. 지문 전체를 다시 읽는다. 하나라도 다르면 실행을 거부하고 `placement_changed:<항목>`으로 진단한다 (CLI 78, RPC -32015). 상위 한도가 줄어 admission이 더 이상 성립하지 않으면 `admission.on_capacity_lost` 정책(대기 또는 거절)을 따른다.
3. 자기를 leaf로 옮긴 뒤 `/proc/self/cgroup`이 기대 경로인지 확인하고 exec한다.
4. 남는 창(마지막 확인 ~ exec, 마이크로초 단위)에서 일어난 변경은 아래 실행 중 재검증의 첫 tick이 잡는다. 이 창을 없앴다고 주장하지 않는다.

**실행 중 재검증 (매 tick, 1 s).** 조상 한도 파일·`memory.events`·호스트 cgroup inode와 소유자·leaf의 `cgroup.controllers`를 다시 읽는다. `OOMPolicy`·`Delegate`는 `systemctl show`가 fork를 요구하므로 `placement.recheck_unit_s`(기본 10 s)마다, 가능하면 D-Bus `PropertiesChanged` 구독으로 즉시 갱신한다. 변경 시:
- 상위 한도 변경 → 도메인 A 재계산, 초과 예약이면 §2.11 압박 대응 (즉시 kill 없음), 이벤트 `policy_changed`.
- `OOMPolicy` 변경 → `host_oom_policy` 갱신, Nested `memory.max`를 쓰고 있었다면 capability 조건(§2.11)을 다시 판정해 맞지 않으면 leaf `memory.max`를 `max`로 되돌린다.
- 위임 해제·소유자 변경·컨트롤러 소실 → `controller_lost`, 그 워커는 관찰 전용으로 내리고 그 호스트로의 새 admission 거절.

### 2.13 플랫폼 capability (D81)

Platform Backend(PLATFORM_BACKEND.md)는 `PlatformCapabilities`로 기능마다 `supported` / `unsupported` / `unavailable{reason}`을 보고한다. 항목: `hard_memory_limit`, `soft_memory_limit`, `memory_reclaim`, `cpu_limit`, `freeze`, `kill_tree`, `domain_pressure`, `host_pressure`, `delegated_nesting`, `process_start_identity`, `exit_notification`. Linux 기능을 모든 플랫폼이 가진다고 가정하지 않는다. 기능마다 필수 capability 집합을 정의하고, 빠지면 실행을 거부하거나 그 기능을 끄고 `platform_capability_missing:<cap>`으로 진단한다 (예: Standalone 강제 한도는 `hard_memory_limit` 필수, Nested는 `delegated_nesting` 필수). **admission만으로는 OOM 방지가 보장되지 않는다** (측정 지연, 예측 밖 급증, 관리 밖 프로세스). macOS(v0.3)는 커널 강제 메모리 한도가 없으므로 `hard_memory_limit = unsupported`이며 Vivarium은 macOS에서 메모리 상한을 강제한다고 표기하지 않는다.

## 3. 소유권 (INV-6 개정, S-1·S-2)

| 레그 | 증명 요소 (모두 일치해야 제어) |
|---|---|
| Terminal (Standalone) | SQLite 기록 + tmux 세션 메타데이터의 owner token + `/proc`(pid, start ticks, cgroup, 부모 사슬) — v0.1과 같음 |
| Supervised (Standalone + DaemonSpawn, Pty) | SQLite 기록(generation) + supervisor `/proc` 식별자(pid + start ticks) + 같은 boot_id + Vivarium scope 경로와 inode + supervisor 환경의 `VIVARIUM_OWNER_NONCE` = DB nonce |
| InPlace (Standalone/Nested + InPlaceExec) | SQLite 기록(generation) + 워크로드 `/proc` 식별자(pid + start ticks) + 같은 boot_id + Vivarium이 만든 cgroup(Standalone scope 또는 `<host>/vivarium/workload`)의 경로와 inode + 워크로드 환경의 nonce = DB nonce |
| Observed (Adopt) | 제어 없음. §2.10의 식별자로 "같은 프로세스인지"만 판정 |

```rust
struct OwnershipRecord {
    agent: AgentId, generation: u64,
    owner_nonce: [u8; 32], boot_id: Uuid,
    root_pid: u32, root_start_ticks: u64,
    cgroup: String, cgroup_inode: u64,      // Vivarium의 control_boundary
    host_cgroup: Option<String>,            // Nested: 하네스 cgroup (쓰지 않음, 검증에만)
    worktree: PathBuf, workspace_owner: WorkspaceOwner,
    placement: PlacementKind, launch: LaunchKind,
    leg: OwnershipLeg,                      // Terminal | Supervised | InPlace | Observed
}
```

현재 `OwnershipRecord` 구조체는 v0.1 형태 그대로이며, 위 스케치의 새 필드(`generation`/`boot_id`/`cgroup_inode`/`host_cgroup`/`placement`/`launch`/`leg`/`owner_nonce`)는 **v0.2 미구현**이다. v0.2 소유권 행은 daemon store에 별도 보관한다.

- pidfd는 데몬 프로세스 안에서만 쓴다. 재시작 뒤에는 위 요소로 다시 검증한 다음 `pidfd_open`한다.
- 호출자가 주는 `worker_id`, `agent`, PID, cgroup 경로 하나만으로는 소유 증명이 아니다. API 변경 요청은 `worker_id` + **lease token**(§4).
- 하나라도 어긋나면 관찰 전용. 이벤트 `ownership_unverified`와 doctor에 표시.
- InPlace에서 데몬 재시작 뒤 종료 코드는 알 수 없다 (부모는 하네스). 이력에는 `exit_code = unavailable`과 `memory.events`의 `oom_kill`만 남는다.
- 기존 DB 행은 `placement = Standalone`, `launch = Terminal`, `leg = Terminal`로 옮기고 새 필드는 `unknown`. unknown이 있는 행은 v0.1 3중 일치 규칙을 그대로 쓴다.

**위협 모델:** 같은 UID의 악성 프로세스는 범위 밖이다 (같은 UID는 이미 서로를 ptrace할 수 있다). 지키는 대상은 (1) 실수로 남의 프로세스를 죽이는 것 (PID 재사용, cgroup 경로 재사용, 재부팅 뒤 stale 기록, 하네스 cgroup 침범), (2) 하네스 한도 우회, (3) 신뢰할 수 없는 저장소 설정이 실행 명령이나 정책을 바꾸는 것(D30), (4) 느리거나 악의적인 소켓 클라이언트가 데몬을 멈추는 것이다.

## 4. 예약과 워커 상태 기계 (A-2~A-4, C1)

하나의 상태 기계를 예약 API와 워커 API가 같이 쓴다.

```
Requested ─admission 대기─▶ Queued ─fit─▶ Reserved ─claim─▶ Starting ─GO─▶ Active ─exit/stop─▶ Released
    │                         │              │                  │                │
    └─reject(용량 초과)        ├─cancel────────┼─cancel/TTL만료───┼─실패──▶ Failed   ├─evict─▶ Evicted ─▶ Queued
                               └─capacity_lost (A-10)             └─stop──▶ Stopping ─▶ Released
```

- **Reserved는 admission의 R_i에 들어간다** (U_i = 0). claim은 같은 예약을 Starting으로 옮길 뿐 새 R을 더하지 않는다 → 이중 예약 없음 (A-4).
- **lease token:** reserve/worker.start 응답으로 받는 무작위 토큰. claim, cancel, signal, stop, release에 필요. 소켓 UID 확인에 더한 두 번째 열쇠다 (H-2).
- **멱등성:** 모든 변경 요청은 `idempotency_key`(클라이언트 생성, 최대 128 B)를 받는다. 같은 키 + 같은 파라미터 = 이전 응답 재생, 같은 키 + 다른 파라미터 = 오류. 키는 SQLite에 24 시간 보관 (v0.1 `request_id`를 일반화).
- **TTL:** Reserved는 `ttl_s`(기본 60, 최대 600) 안에 claim하지 않으면 Expired → 해제. Active 예약은 TTL로 해제하지 않는다. 워크로드 종료 또는 소유권 정합 뒤에만 해제 (O-10).
- **generation:** 모든 완료·이벤트는 generation을 가진다. 더 오래된 generation의 완료는 버린다 (v0.1 규칙 유지).
- **크기 상한:** 대기열 길이 `api.max_queued`(기본 256), 요청 1줄 128 KiB(v0.1), 문자열 필드 길이 상한, 클라이언트당 미결 예약 상한.
- **용량 상실 (A-10):** 대기 중 예약이 `T_eff - H`를 넘게 되면 `capacity_lost` 상태로 표시하고 이벤트를 보낸다. 정책 `admission.on_capacity_lost = "wait" | "reject"` (기본 `wait`, v0.1 동작 유지).
- **공정성 (A-8):** v0.1에 이미 있는 것: 큰 head 예약을 작은 예약이 앞지르는 backfill과 그 상한 `admission.backfill_limit`(기본 3, `admission.rs:822`) — head 기아는 이것으로 막힌다. v0.2에 더하는 것: interactive가 계속 들어오면 background가 무한히 밀리는 문제. background 요청이 `scheduler.aging_s`(제안 기본 300)를 넘게 기다리면 interactive와 같은 순위로 올린다. 기존 순서를 바꾸는 정책이므로 기본 off로 넣고 벤치마크 뒤 기본값을 정한다 (C7).

Admission 식은 바꾸지 않는다: `A - H - \sum_{i=1}^{n} \max(0,\ R_i - U_i) \ge R_{new}` (A-1). 바뀌는 것은 R_i 목록에 Reserved 예약이 들어간다는 점뿐이다.

## 5. Provider Adapter (P-1~P-5)

```rust
trait ProviderAdapter: Send + Sync {
    fn id(&self) -> &'static str;                         // "claude", "codex", "generic", ...
    fn detect(&self, env: &DetectEnv) -> Detection;      // 설치 위치, 버전, 걸린 시간 (bounded)
    fn capabilities(&self, d: &Detection) -> Capabilities; // 아래 표, 버전별
    fn build(&self, req: &LaunchRequest) -> Result<LaunchPlan>; // argv(인자 배열), env 허용 목록, 모드, cwd
    fn session(&self) -> SessionSupport;                 // 세션 ID를 어디서 얻나, 재개 지원 여부
    fn resume(&self, req: &ResumeRequest) -> Result<ResumePlan, ResumeUnsupported>; // 검증된 세션 재개 argv (D91, 기본 구현은 NotSupported)
    fn translate(&self, src: EventSource, line: &[u8]) -> Option<ProviderEvent>; // 상태 이벤트
    fn stop_plan(&self) -> StopPlan;                      // 프로토콜 취소 → SIGINT → SIGTERM → cgroup.kill 순서와 대기
}
```

- **capability 값:** `supported` / `unsupported`(upstream에 없음) / `unavailable`(이 호스트에서 감지·측정 불가) / `unverified`(있다고 문서에 있으나 테스트 안 됨). 항목: `headless`, `pty_required`, `structured_output`, `session_id`, `resume`, `turn_events`, `waiting_input_signal`, `protocol_cancel`, `hooks`.
- **명령 구성은 인자 배열만** 다룬다. 셸 문자열을 만들지 않는다 (R-2). 사용자 정의 `cmd` 문자열(v0.1)은 v0.1과 같이 **나누지 않고 그대로 argv[0](실행 파일 경로)으로** 쓰며 셸을 거치지 않는다. v0.1은 `cmd`를 분해한 적이 없으므로(`integration.rs` `prepare_command`), 분해하면 공백이 든 경로(`/mnt/c/Program Files/...`)가 깨진다 (2026-12-10 Phase 1 리뷰에서 정정). 인자는 `args`로 따로 준다.
- **환경 변수:** 기본은 데몬 환경의 허용 목록 + provider가 선언한 키 이름(값은 데몬/클라이언트 환경에서 그대로). 하네스가 넘긴 env는 `exec`에서는 클라이언트 프로세스의 env 전체를 기본으로 쓴다 (하네스 동작 보존). 저장소 설정은 env를 바꾸지 못한다.
- **이벤트 변환 위치:** 데몬은 Stdio의 바이트 경로에 없다. 그래서 (1) Terminal: 기존 capture-pane, (2) 훅: `vivarium event`(모든 모드), (3) Stdio/Pty에서 Vivarium이 소비자인 경우만 supervisor가 stdout을 읽는다(`--output` 옵션은 **v0.2 미구현**). 하네스가 소비자인 경우 하네스가 `worker.report`로 상태를 알려 준다 (L3).
- **generic adapter:** 사용자 정의 CLI용. 모든 L2 capability가 `unsupported`. L1은 전부 동작 (P-5).
- adapter 목록과 버전별 capability는 조사·테스트 결과로 채운다: [PROVIDER_COMPATIBILITY.md](PROVIDER_COMPATIBILITY.md).

## 6. 설정 (C12, C13)

`[agents.<name>]`을 확장한다. 새 최상위 테이블은 만들지 않는다.

```toml
[agents.claude]
# adapter/args/mode 키는 **v0.2 미구현**이다(현재는 섹션 이름과 cmd만 사용한다).
cmd = "claude"                  # v0.1 호환 (분해하지 않음, 셸 없음)
memory_reserve_mb = 1024
memory_max_mb = 2048
cpu_max = 2.0
```

- `cmd`, `hooks`는 **전역 설정 전용** (D30에 추가). 저장소 설정에 있으면 키 이름을 담은 오류. `adapter`, `args`, `mode` 키는 **v0.2 미구현**이며, 현재 설정에 넣으면 거부된다(unknown key).
- 자원 키는 D30 tighten-only 규칙 그대로.
- `policy.set` API는 전역 설정과 같은 신뢰 수준(본인 UID)이지만 **실행 중 워커의 한도는 바꾸지 않고** 다음 admission부터 적용 (D16, C11). API로 provider를 등록하는 기능은 없다.

## 7. 텔레메트리 (T-1~T-5)

- **수집:** 데몬의 1 s 모니터 tick에서 한 번 수집해 스냅샷을 만든다. 클라이언트 수와 무관하게 비용이 일정하다.
- **계층:** `Host → Harness → Session → Worker` (+ Worker 아래 `Build`, `Docker`). 모든 레코드는 `path`로 위치를 가진다. 하네스 없이 실행한 워커는 `harness = "vivarium-cli"`. 세션 ID를 모르면 `session = null`이고 그 단계 합계는 `unavailable`. 공유 프로세스 하네스(`shared_process_workers`)는 Worker가 프로세스 단위이고 Session 아래 여러 논리 서브에이전트를 나누지 않는다.
- **집계:** 상위 단계의 값은 하위의 합이 아니라 **실측**이 있으면 실측을 쓴다 (Host = `/proc/meminfo`·PSI, Harness = 하네스 cgroup이 있으면 그 `memory.current`, 없으면 소속 워커 합을 `derived`로 표시). 같은 프로세스를 두 단계에서 세지 않도록 §2.3 규칙을 그대로 쓴다.
- **스키마** (`schema_version = 1`):

```json
{"schema":1,"seq":81234,"ts":"2026-12-10T01:02:03.456Z",
 "path":{"host":"<sha256(machine-id) 앞 16자>","harness":"t3code:<instance>","session":"<thread id>","worker":"a3f2"},
 "scope":"worker","placement":"nested",
 "metrics":{
   "memory_current_bytes":{"value":734003200},
   "memory_reserved_bytes":{"value":1073741824},
   "memory_limit_effective_bytes":{"value":2147483648,"bound_by":"app-t3code-agents.slice"},
   "cpu_percent":{"unavailable":"no cgroup cpu.stat"}}}
```

  수치는 `{"value":…}` 또는 `{"unavailable":"이유"}`. 0으로 대체하지 않는다. 근사값은 `{"value":…,"approximate":true}`. 예약(`reserved`)과 실사용(`current`)은 항상 다른 키.
- **메서드:** `telemetry.snapshot`(전체 트리 + 현재 `seq`), `telemetry.subscribe{after_seq, filter:{harness?, session?, worker?}}`, `telemetry.history{path, window}`(데몬 메모리 링 버퍼, 기본 15분 × 1 s). **v0.2 미구현**: 이 메서드들은 아직 없으며, 내부 스냅샷 타입만 core에 존재한다.
- **느린 구독자:** 구독자마다 유한 큐(기본 1024). 넘치면 `{"type":"resync_required","seq":N}`를 한 번 보내고 끊는다. 스케줄러 스레드는 구독자에 쓰지 않는다. v0.1 장기 연결 풀(32) 상한 유지 (T-3).
- `events.follow`(v0.1)는 그대로 두고 같은 seq 공간을 쓴다.

## 8. 하네스 API (H-1, H-2)

| 메서드 | 설명 |
|---|---|
| `api.version` | `{api: "2", min_client: "1", daemon: "0.2.0", capabilities: [...]}` — v0.1 클라이언트는 이 메서드를 부르지 않아도 기존처럼 동작 |
| `api.capabilities` | 플랫폼(cgroup 위임, PSI, io 위임), 실행 모드, adapter 목록과 capability |
| `reservation.reserve` / `.claim` / `.cancel` / `.release` / `.status` / `.subscribe` | §4 |
| `worker.start` | reserve + claim + launch. `{adapter|agent, argv?, cwd, workspace:{path, owner:"external"}, mode, resources?, harness:{name, session_id, task_id}, idempotency_key}` |
| `worker.stop` / `.signal` / `.status` / `.list` / `.report` / `.attach_client` | |
| `worker.map_session` | 하네스 세션 ID ↔ worker ID ↔ provider 세션 ID |
| `policy.get` / `policy.set` | 다음 admission부터 적용하는 정책 값 (§6) |
| `telemetry.snapshot` / `.subscribe` / `.history` | §7 |
| `provider.list` / `provider.detect` | adapter 감지 결과 (bounded, 캐시) |
| `harness.register` / `.heartbeat` / `.unregister` | 하네스 등록과 capability 선언 (§2.8, §2.9) |
| `placement.probe` | 호출자 환경에서 전략별 가능 여부와 진단 코드 (doctor와 같은 검사) |
| `worker.adopt` | §2.10 |
| `state.resync` | 재연결한 하네스용: 자기 lease로 소유한 워커와 예약 전체 |

오류 코드는 v0.1의 `-32001 BUSY` 유지에 더해 `-32010 OWNERSHIP`, `-32011 LEASE`, `-32012 IDEMPOTENCY_CONFLICT`, `-32013 CAPACITY`, `-32014 UNSUPPORTED`, `-32015 PLACEMENT_REFUSED`(data에 진단 코드 목록), `-32016 ACCOUNTING_OVERLAP`를 둔다.

**v0.2 미구현**: 위 메서드 중 현재 구현은 v0.1 메서드와 `worker.start/signal/status/attach_client`, `gate.*`, `events.follow`, `attach`뿐이다. 나머지는 Phase 3 설계안이다.

**SDK (H-3): v0.2 미구현.** `sdk/typescript`·`sdk/python` 디렉터리는 아직 없다. 스키마는 `docs/v0.2/api/telemetry.schema.json`만 존재한다.

## 9. 하네스 통합 경계 (I-1~I-6)

자세한 내용은 [INTEGRATION.md](INTEGRATION.md). 원칙만:

- Tier A: 하네스가 이미 제공하는 설정(예: provider 실행 파일 경로)에 `vivarium exec` 래퍼를 끼운다. upstream 변경 없음. 버전 확인 호출(`--version`)은 admission 없이 통과.
- Tier B: 하네스 안에 "Vivarium runtime backend" adapter (SDK 사용). 별도 통합 브랜치, upstream PR은 사용자 승인 뒤 (I-4).
- 하네스의 worktree는 `workspace.owner = external`로 등록되고 Vivarium은 만들지도 지우지도 않는다 (I-3, W-1).
- 하나의 하네스 프로세스가 여러 논리 서브에이전트를 섬기면 그 프로세스 단위로만 측정한다. 서브에이전트별 값은 `unavailable`.

## 10. 체크포인트와 복구 (W-1~W-5)

| 구분 | 방법 | 조건 |
|---|---|---|
| 작업 파일 복구 | v0.1 커밋 객체 스냅샷 (`refs/vivarium/<id>/cp-<n>`) | 모든 모드. 외부 worktree에서도 커밋 객체만 만들고 브랜치·인덱스·작업 트리는 건드리지 않음. restore는 외부 worktree에서 기본 거부 (`--allow-external` + 현재 상태 선 보관) |
| Provider 세션 재개 (LLM 대화 복구, `RestartKind::SessionResume`) | adapter의 `resume(ResumeRequest)` → 구조화 argv (D91). 미지원이면 `ResumeUnsupported` 진단 | adapter가 재개를 검증했고(`resume = supported`) 세션 ID가 `validate_session_id`를 통과할 때 |
| 단순 재실행 (`RestartKind::ProcessRerun`) | 원래 launch plan으로 새로 시작. 대화 상태 복구 없음 | 재개를 못 할 때 호출자가 허용한 경우만. 결과에 재개가 아니었음을 표시 |
| 프로세스 상태 복원 | 하지 않음 | 비목표 (N-11) |

축출 → 재실행 시 (작업 파일 복구와 세션 재개는 서로 독립이며 각각 따로 기록): resume 지원 provider면 저장된 provider 세션 ID로 재개, 아니면 작업 파일을 보존한 채 새 세션. 자동 체크포인트(W-5)는 `turn_events = supported` adapter에서 턴 종료 이벤트마다. **v0.2 미구현**: 현재 모든 어댑터의 `resume()`은 기본 NotSupported이고 `capabilities`도 unverified다(CR7). 위 표는 CR7 결정 후 활성화되는 설계안이다. W-5 자동 체크포인트도 아직 없다.

## 11. Docker daemon identity (K-1, K-2)

컨테이너 행의 소유 키를 `(socket path)`에서 `(daemon ID = docker info .ID, socket path)`로 바꾼다. 같은 ID의 컨테이너도 다른 daemon ID면 다른 행이다. daemon ID를 못 얻으면(일시 오류) 기존 행을 지우지 않는다 (D7 "긍정적 증거로만 해제" 유지). 읽을 수 없는 `cgroup.events`는 `populated=unknown`으로 처리해 삭제 근거로 쓰지 않는다. cgroup 레이아웃 probe는 모든 후보를 보고 populated인 것을 고른다. 현재 구현은 socket 경로 키이며 daemon ID 포함은 **v0.2 미구현**이다.

## 12. 성능 원칙 (Low Overhead)

- 데몬은 바이트 경로에 없다 (fd 전달, 클라이언트 중계).
- 텔레메트리 수집은 tick당 한 번.
- PATH shim(K-3): 스캔 결과를 디렉터리 (dev, ino, mtime) 키로 캐시하고, 스캔은 취소 가능한 작업으로 바꾼다 (K-4). 게이트 대상과 실행 파일 해석 순서는 바꾸지 않는다 (D37 조건). 전후 측정(D32a 지표) 없이는 병합하지 않는다.
