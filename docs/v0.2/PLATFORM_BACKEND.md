# Vivarium Platform Backend 설계 (D71)

상태: **설계 확정안 — 구현 아님**. 근거 결정 D71(2026-12-10), ARCHITECTURE §2(Placement), §3(소유권). 이 문서는 SP-5 Part B 산출물이며 이 태스크에서는 Rust 코드를 바꾸지 않는다. 인벤토리 수치는 `inventory.py`(SP-5 증거 디렉터리)가 이 브랜치 HEAD의 `crates/*/src`를 스캔해 만든 값이며 전체 목록은 [부록](#부록-전체-인벤토리-fileline) §에 그대로 실었다.

## 1. 현재 구조와 제약

현재 의존 방향은 이미 거꾸로 세울 수 있는 형태다.

| 계층 | 현재 위치 | 내용 |
|---|---|---|
| `vivarium-core` | `crates/vivarium-core/src/lib.rs:216` `trait Platform` | daemon이 필요로 하는 호스트 연산. 구현은 sys가 한다 (`platform.rs:838 impl Platform for LinuxPlatform`). |
| `vivarium-daemon` | `crates/vivarium-daemon/src/engine.rs:49` `trait Backend` | `platform()` + worktree/checkpoint + `launch/verify/register/exited`. 실제 구현은 CLI의 `Linux`(`crates/vivarium-cli/src/linux.rs:12`, `:23 impl Backend`)가 sys `LinuxPlatform`(`crates/vivarium-sys/src/platform.rs:28`)을 감싼다. |
| `vivarium-sys` | `cgroup.rs`, `procfs.rs`, `ownership.rs`, `tmux.rs`, `platform.rs`, `doctor.rs`, `worktree.rs` | Linux 구현 본체. `lib.rs:10`이 `LinuxPlatform`을 re-export한다. |
| `vivarium-cli` | `linux.rs`, `gate.rs`, `init/service.rs`, `main.rs` | Backend 구현체, 빌드 gate(`wait4`/`prctl`), `CommandExt::exec`, systemd unit 설치. |

제약: `vivarium-sys`는 `vivarium-core`에 의존하므로(공용 타입 `Limits`, `OwnershipRecord`, `PlatformError` 등) **새 trait를 core에 두면 sys 구현체가 core trait을 또 구현하는 현재 구조와 다를 바 없고, trait 정의를 sys에 두면 core는 sys를 참조할 수 없다.** 그래서 이 설계는 2층으로 나눈다.

- **1층(sys trait)**: OS 연산의 실제 경계. `vivarium-sys::backend` 모듈에 trait와 중립 DTO를 정의한다. Linux 구현은 기존 `cgroup/procfs/ownership/tmux` 코드를 이 trait 뒤로 옮긴 것이다.
- **2층(core `Platform`)**: 그대로 둔다. 시그니처는 v0.1과 동일하게 유지하고, 구현을 sys 안의 얇은 어댑터(`CorePlatformAdapter`)로 교체한다. daemon과 CLI는 이 층을 통해서만 코어를 쓰므로 v0.1 동작이 바이트 단위로 보존된다.

D71 검증 기준(재확인): ① Core 테스트가 가짜 백엔드로 돈다. ② `vivarium-core`에 `cfg(target_os)` 분기가 0이다. 현재도 0이며(부록 `cfg_os` 0건) 이 설계는 core에 `cfg(target_os)`를 새로 넣지 않는다. OS 선택 분기는 sys와 CLI 진입점에만 둔다.

## 2. 인벤토리 요약

방법: 각 줄을 카테고리 우선순위(`cfg_os > procfs > cgroupfs > libc > os::unix/fd > unix_socket > pidfd_process > external_program > systemd/tmux/git/docker 리터럴 > signals > 절대경로/환경변수`)로 하나의 카테고리만 부여한다. doc-comment 줄도 계약 표면으로 세며 `(doc)`으로 표시했다. `crates/*/src`만 대상이고 `tests/` 디렉터리는 별도 집계(114건)했다. 식별자 이름(`tmux_socket` 필드 등)도 OS 결합으로 세기 때문에 `systemd_tmux_git_docker`(218건)가 가장 크다. 이 수치는 "OS를 모르면 못 고치는 줄"이 아니라 "OS 용어를 담은 줄"의 상한이다.

| crate | 건수 | 해석 |
|---|---:|---|
| vivarium-core | 44 | 실행 코드는 OS 중립. 그러나 계약 표면에 Linux 용어가 남는다: `OwnershipRecord`의 tmux 필드(`lib.rs:276-288`), `Capabilities`의 cgroup 플래그(`lib.rs:106-118`), `MemoryControl` 파일명(`admission.rs:45-46`), trait doc의 `SIGTERM`/`cgroup.kill` 서술(`lib.rs:252`). |
| vivarium-daemon | 270 | `docker.rs` 131건이 지배적(Docker 소켓 HTTP over Unix, `/proc/.../boot_id`, cgroup 레이아웃 탐색), `rpc.rs` 71건(UnixStream, `SO_PEERCRED` `rpc.rs:875`, `flock` `rpc.rs:737`, `pollfd` `rpc.rs:679`), `integration.rs` 17건(XDG 경로 `integration.rs:29-35`, `O_NOFOLLOW`). `engine/work.rs` 등의 `git` 실행은 외부 프로그램 의존이지만 git 자체는 이식 가능하다. |
| vivarium-cli | 82 | `gate.rs` 26건(`libc::wait4` `gate.rs:169`, `prctl(PR_SET_CHILD_SUBREAPER)` `gate.rs:223`), `init/service.rs` 14건(`systemctl` 실행 `service.rs:40`, `~/.config/systemd/user` unit 설치), `linux.rs` doctor의 `tmux -V`/`git` 프로브, `main.rs:169` `CommandExt::exec`. |
| vivarium-sys | 275 | 본체. `platform.rs` 73(`impl Platform` `:838`, `signal_children` `:1317`), `cgroup.rs` 66(`MOUNT="/sys/fs/cgroup"` `:19`, inode/open `Dir` `:152-176`), `lib.rs` 37(`run_bounded` `:76`, `flock` `:411`, `pollfd` `:313`), `tmux.rs` 37(`Command::new("systemd-run")` `tmux.rs:80`), `ownership.rs` 30(`boot_id` `:58`, `pidfd_open` `:402`), `procfs.rs` 6(parsers는 중립, 파일 읽기만 OS), `doctor.rs` 7. |

핵심 관찰:

1. `cfg(target_os)`는 현재 어디에도 없다. Linux 가정은 분기가 아니라 **API 선택**(`std::os::unix`, `libc`, `/proc` 리터럴)으로 표현돼 있다. 따라서 v0.3 이식은 "분기 추가"가 아니라 "sys 내부 구현 교체"가 된다.
2. 순수 파서(`procfs::parse_stat/parse_meminfo/parse_psi`, cgroup 파일 파서들)는 이미 테스트 가능하게 분리돼 있다. trait 경계는 이 파서들을 버리는 게 아니라 재사용한다.
3. daemon `rpc.rs`의 `SO_PEERCRED`와 `pollfd`, cli `gate.rs`의 `wait4` rusage는 sys 밖에 남은 OS 의존이다. §4 마이그레이션 2단계에서 sys 헬퍼 뒤로 옮긴다.
4. `std::os::unix`/`libc`의 상당수는 macOS(unix family)에서도 컴파일된다. 진짜 장벽은 `/proc`, `/sys/fs/cgroup`, `pidfd_open`, `prctl`, systemd다. 이 구분이 §5 표의 근거다.

Cargo 의존성(각 `Cargo.toml`): core는 `serde/thiserror/toml`만(OS 무관). sys는 `libc` 추가. daemon은 `libc`, `rusqlite(bundled)`, `chrono/clock`, `getrandom`. cli는 `libc`, `rustix(event,fs,net,process)`, `signal-hook`, `crossterm/ratatui`, `getrandom`. `rustix`와 `signal-hook`은 unix family 전제이나 macOS에서도 제공되므로 v0.3 장벽이 아니다.

## 3. Trait 경계 설계

위치는 `crates/vivarium-sys/src/backend.rs`(trait + 중립 DTO), 구현은 기존 모듈을 impl로 감싼다: `backend/linux_resources.rs`(← cgroup.rs+platform.rs), `backend/linux_processes.rs`(← procfs.rs+ownership.rs), `backend/linux_placement.rs`(← doctor.rs+SP-5 probe 의미론), `backend/linux_terminal.rs`(← tmux.rs), `backend/linux_launch.rs`(← platform.rs launch 경로). 가짜 백엔드는 `backend/fake.rs`를 `fake-backend` 피처 뒤에 둔다.

중립 DTO 원칙: 필드는 OS 용어를 쓰지 않는다. cgroup 경로는 `DomainId(String)`(opaque, Linux에서는 cgroup 상대 경로), inode는 `domain_token: String`, 시작 시각은 `start_token: String`(Linux: start ticks, macOS: proc start time)으로 감싼다.

```rust
// crates/vivarium-sys/src/backend.rs

pub struct DomainId(pub String);            // opaque. Linux: "/user.slice/.../vivarium-<id>.scope"
pub struct DomainToken(pub String);         // opaque. Linux: cgroup inode (decimal)

#[derive(Default, Clone, PartialEq)]
pub struct DomainLimits {
    pub memory_high_bytes: Option<u64>,
    pub memory_max_bytes: Option<u64>,
    pub memory_swap_max_bytes: Option<u64>,
    pub cpu_max: Option<(u64, u64)>,         // (quota_usec, period_usec)
    pub cpu_weight: Option<u32>,
    pub pids_max: Option<u64>,
}

pub struct EffectiveLimits {
    pub requested: DomainLimits,
    pub effective: DomainLimits,            // min(요청값, 조상 한도) — ARCHITECTURE §2.2
    pub bound_by: Option<DomainId>,
}

pub struct CreateDomainRequest {
    pub parent: Option<DomainId>,
    pub name: String,
    pub limits: DomainLimits,
}

pub struct DomainUsage {
    pub memory_current_bytes: Metric<u64>,
    pub cpu_usec: Metric<u64>,
    pub pids_current: Metric<u64>,
    pub populated: Metric<bool>,
    pub memory_events: Option<MemoryEvents>, // core 타입 재사용
}

pub enum PressureKind { Memory, Cpu, Io }

pub struct AdmissionDomainSnapshot {
    pub domain: DomainId,
    pub limit_bytes: Option<u64>,            // None = 무한 (호스트 도메인)
    pub current_bytes: Metric<u64>,
    pub a_bytes: Metric<i128>,               // cgroup 도메인: limit - current; 호스트: MemAvailable
}

pub struct KillOutcome { pub descendants_left: usize }

/// ARCHITECTURE §2.11 압박 지표 한 도메인분. 읽을 수 없는 항목은
/// `Metric::Unavailable(reason)`이며 절대 0으로 대체하지 않는다 (T-2).
pub struct DomainPressureSample {
    pub domain: DomainId,
    pub memory_current_bytes: Metric<u64>,        // memory.current
    pub effective_limit_bytes: Metric<u64>,       // min(유한 memory.max, memory.high)
    pub events_high: Metric<u64>,                 // memory.events.high 누적 카운터
    pub events_max: Metric<u64>,                  // memory.events.max 누적 카운터
    pub events_oom: Metric<u64>,                  // memory.events.oom 누적 카운터
    pub events_oom_kill: Metric<u64>,             // memory.events.oom_kill 누적 카운터
    pub psi_memory: Metric<Psi>,                  // <domain>/memory.pressure some/full avg10
}

pub trait ResourceDomainBackend: Send + Sync + 'static {
    fn capabilities(&self) -> BackendCapabilities;
    fn create_domain(&self, req: &CreateDomainRequest) -> Result<DomainId, PlatformError>;
    fn apply_limits(&self, domain: &DomainId, limits: &DomainLimits)
        -> Result<EffectiveLimits, PlatformError>;
    fn usage(&self, domain: &DomainId) -> Result<DomainUsage, PlatformError>;
    fn admission_snapshot(&self, domains: &[DomainId])
        -> Result<Vec<AdmissionDomainSnapshot>, PlatformError>;
    fn host_memory(&self) -> Result<HostMemory, PlatformError>;
    fn pressure(&self, kind: PressureKind) -> Result<Metric<Psi>, PlatformError>; // 호스트 PSI
    fn pressure_sample(&self, domain: &DomainId)
        -> Result<DomainPressureSample, PlatformError>; // §2.11 도메인별 압박 지표
    fn reclaim(&self, domain: &DomainId, bytes: u64) -> Result<Metric<u64>, PlatformError>;
    fn freeze(&self, domain: &DomainId, frozen: bool) -> Result<(), PlatformError>;
    fn kill_tree(&self, domain: &DomainId) -> Result<KillOutcome, PlatformError>;
    fn is_populated(&self, domain: &DomainId) -> Result<Metric<bool>, PlatformError>;
    fn remove_domain(&self, domain: &DomainId) -> Result<(), PlatformError>; // 소유+비어있을 때만
    fn manager_domain(&self) -> Result<Option<DomainId>, PlatformError>;
}

pub struct ProcessIdentity {
    pub pid: u32,
    pub boot_id: String,
    pub start_token: String,                 // opaque serialized start time
    pub uid: Option<u32>,
    pub exe: Option<PathBuf>,
    pub domain_rel: Option<String>,          // opaque (Linux cgroup rel; macOS: None)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProcessSignal { Int, Term, Kill, Stop, Cont }

pub trait ProcessCatalog: Send + Sync + 'static {
    fn boot_id(&self) -> Result<String, PlatformError>;
    fn identity(&self, pid: u32) -> Result<Option<ProcessIdentity>, PlatformError>;
    fn is_same_process(&self, id: &ProcessIdentity) -> Result<bool, PlatformError>;
    fn descendants(&self, root_pid: u32) -> Result<Vec<ProcessIdentity>, PlatformError>;
    fn domain_pids(&self, domain: &DomainId) -> Result<Vec<u32>, PlatformError>;
    fn signal_process(&self, id: &ProcessIdentity, sig: ProcessSignal)
        -> Result<(), PlatformError>;
}
```

Placement은 ARCHITECTURE §2.1 `PlacementStrategy`와 SP-5 probe(`probe.py`)의 의미론을 그대로 trait로 옮긴 것이다. 거절 코드는 D69 집합(`not_delegated`, `parent_limit_escape`, `not_sole_process`, `threaded_cgroup`, `foreign_owner`, `controller_missing:<name>`, `accounting_overlap`, …)을 `Diagnostic.code`에 담는다.

```rust
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PlacementKind { Standalone, Nested, Adopt }

pub struct PlacementContext {
    pub pid: u32,
    pub requested: Option<PlacementKind>,
    pub allow_parent_limit_escape: bool,
    pub delegated_roots: Vec<PathBuf>,
}

pub struct PlacementPlan {
    pub kind: PlacementKind,
    pub host_domain: Option<DomainId>,       // Nested의 <host>; Standalone이면 None
    pub control_boundary: Option<DomainId>,  // Nested: <host>/vivarium. Adopt: None
    pub admission_domains: Vec<DomainId>,    // 유한 조상 + 호스트 도메인 (ARCH §2.2)
    pub accounting_domain: Option<DomainId>, // U_i를 읽는 단 하나의 노드 (§2.3)
    pub host_oom_policy: Option<String>,     // §2.11: 호스트 unit의 OOMPolicy 원문 (예: "stop")
}

impl PlacementPlan {
    /// D77: OOMPolicy=stop이면 워크로드 leaf의 커널 OOM이 하네스 scope 전체를
    /// 멈춘다. true일 때는 Nested 기본 한도를 memory.max가 아닌 memory.high로 둔다.
    pub fn oom_policy_stop_risk(&self) -> bool {
        self.host_oom_policy.as_deref() == Some("stop")
    }
}

pub struct Diagnostic { pub code: String }   // D69 코드, 예: "parent_limit_escape"

pub struct PreparedPlacement {
    pub domain: DomainId,
    pub control_boundary: DomainId,
}

pub trait PlacementProber: Send + Sync + 'static {
    fn probe(&self, ctx: &PlacementContext) -> Result<PlacementPlan, Vec<Diagnostic>>;
    fn prepare(&self, plan: &PlacementPlan, limits: &DomainLimits)
        -> Result<PreparedPlacement, Vec<Diagnostic>>; // 쓰기+재읽기 확인 (R-3)
}
```

터미널/런치는 v0.1 `Terminal` 레그와 ARCH §2.4의 세 launch를 모두 수용한다.

```rust
pub struct TerminalSessionId(pub String);

pub struct CreateTerminalRequest {
    pub agent: AgentId,
    pub owner_nonce_hex: String,
    pub cwd: PathBuf,
    pub command: Vec<String>,                // argv 배열. 셸 문자열 금지 (R-2)
    pub env: Vec<(String, String)>,
}

pub trait TerminalBackend: Send + Sync + 'static {
    fn create_session(&self, req: &CreateTerminalRequest)
        -> Result<TerminalSessionId, PlatformError>;
    fn capture(&self, session: &TerminalSessionId, lines: usize)
        -> Result<String, PlatformError>;
    fn session_identity(&self, session: &TerminalSessionId)
        -> Result<Option<ProcessIdentity>, PlatformError>;
    fn session_alive(&self, session: &TerminalSessionId) -> bool;
    fn destroy_session(&self, session: &TerminalSessionId) -> Result<(), PlatformError>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LaunchKind { Terminal, InPlaceExec, DaemonSpawn, None }

pub struct SpawnRequest {
    pub domain: DomainId,
    pub agent: AgentId,
    pub owner_nonce_hex: String,
    pub cwd: PathBuf,
    pub command: Vec<String>,
    pub env: Vec<(String, String)>,
    pub kind: LaunchKind,
}

pub struct LaunchedWorkload {
    pub identity: ProcessIdentity,
    pub domain: DomainId,
}

pub trait LaunchBackend: Send + Sync + 'static {
    fn spawn(&self, req: &SpawnRequest) -> Result<LaunchedWorkload, PlatformError>;
    fn exec_in_place(&self, req: &SpawnRequest) -> Result<(), PlatformError>; // 성공 시 반환 없음
    fn exited(&self, workload: &LaunchedWorkload) -> Result<bool, PlatformError>;
    fn exit_code(&self, workload: &LaunchedWorkload) -> Metric<i32>;
}

pub trait PlatformBackend: Send + Sync + 'static {
    fn resources(&self) -> &dyn ResourceDomainBackend;
    fn processes(&self) -> &dyn ProcessCatalog;
    fn placement(&self) -> &dyn PlacementProber;
    fn terminal(&self) -> &dyn TerminalBackend;
    fn launch(&self) -> &dyn LaunchBackend;
}
```

소유권 검증(ARCH §3)은 sys 내부에서 `ProcessCatalog + ResourceDomainBackend + TerminalBackend`를 조합해 수행한다. `ownership::record_matches`(`ownership.rs:121`)의 3중 일치는 이 trait 조합으로 재구현되며, daemon/core는 증명 요소에 직접 닿지 않는다. `kill_tree` 앞의 재검증(`verify` → `record_matches` → `signal`) 순서는 그대로 유지한다.

core와의 연결은 기존 `Platform` trait를 어댑터로 구현한다:

```rust
// crates/vivarium-sys/src/backend/adapter.rs
pub struct CorePlatformAdapter<B: PlatformBackend> { backend: B }
impl<B: PlatformBackend> vivarium_core::Platform for CorePlatformAdapter<B> {
    fn admission_cgroup_limits(&self)
        -> Result<Vec<vivarium_core::admission::AdmissionDomainSnapshot>, PlatformError>;
    // … 나머지 메서드 시그니처는 v0.1과 동일. 내부는 1층 trait 위임.
}
```

Admission 식은 바꾸지 않는다: `A - H - \sum_{i=1}^{n} \max(0,\ R_i - U_i) \ge R_{new}`. 바뀌는 것은 `CgroupMemoryLimit`가 중립 `AdmissionDomainSnapshot`으로 대체되는 것뿐이다. 구 `admission_cgroup_limits` 이름은 deprecated 위임 메서드로 한 릴리스 유지한다.

가짜 백엔드:

```rust
// crates/vivarium-sys/src/backend/fake.rs  (#[cfg(feature = "fake-backend")])
pub struct FakeBackend { /* Mutex<BTreeMap<DomainId, FakeDomain>> 등 */ }
impl FakeBackend {
    pub fn new() -> Self;
    pub fn set_domain_usage(&self, domain: &DomainId, current: u64);
    pub fn set_host_memory(&self, m: HostMemory);
    pub fn add_fake_process(&self, pid: u32) -> ProcessIdentity;
    pub fn set_process_alive(&self, pid: u32, alive: bool);
}
impl PlatformBackend for FakeBackend { /* 전부 in-memory, 결정적 */ }
```

계약 테스트는 한 벌을 공유한다: `fn run_backend_contract<B: PlatformBackend>(make: impl Fn() -> B)`를 sys 테스트에 두고 Linux 구현과 Fake 양쪽에 돌린다. Core 테스트(`crates/vivarium-core/tests/backend_contract.rs`)는 dev-dependency로 `vivarium-sys`의 `fake-backend` 피처만 끌어와 `CorePlatformAdapter<FakeBackend>`로 admission/state 기계를 검증한다(dev cycle은 Cargo가 허용하며, 피처는 dev 빌드에서만 켜진다). 이것이 D71의 "Core 테스트가 가짜 백엔드로 돈다"의 구체적 형태다.

### §2.11 압박 지표와 `Unavailable` 규칙 (D77/DD77 확정)

`ResourceDomainBackend::pressure_sample`은 §2.11의 도메인별 1 s tick 판정을 위한 유일한 읽기 경로다. 이벤트는 누적 카운터로 돌려주고, 증가분 판정은 호출자(daemon tick)가 이전 샘플과 비교한다. trait에는 호스트 unit 속성(`OOMPolicy`/`MemoryMax`/`MemoryHigh`)을 쓰는 메서드가 없다 — 하네스 생명주기 정책을 바꾸는 API 자체가 경계에 없으며, 쓰기는 `control_boundary` 이하(+ prepare 시 호스트 `subtree_control` 1회)로 한정된다.

| §2.11 지표 | 원천(Linux 구현) | trait 필드 | 읽을 수 없을 때 (명시적 결과) |
|---|---|---|---|
| 사용량 `memory.current` | 도메인 cgroup 파일 | `memory_current_bytes` | `Metric::Unavailable(reason)`. 이 항목이 없으면 도메인은 `unknown` → 그 도메인으로 새 admission 거절, 진단 `domain_metrics_unavailable` (fail-closed). |
| 한도 `memory.max`/`memory.high` | 두 파일, `max`는 무한. 유효 한도 = 유한한 것 중 최소 | `effective_limit_bytes` | 파일 부재(컨트롤러 미활성)면 `Unavailable`. **"읽을 수 없음"을 무한으로 해석하지 않는다** — 위와 동일하게 `unknown` 처리. |
| 이벤트 `memory.events`의 `high`/`max`/`oom`/`oom_kill` | 누적 카운터 파일 | `events_*` | 파일 부재/권한 없음이면 각 항목 `Unavailable`. 증가분 0으로 간주하지 않으며, OOM 뒤 정리는 긍정 증거(증가분 또는 `populated=0`/cgroup 소멸)로만 해제를 결정한다. |
| PSI (`memory.pressure` some/full avg10) | 도메인별 파일 | `psi_memory` | PSI 비활성/OS 미지원이면 `Metric::Unavailable("psi unavailable")`. 나머지 지표로 단계를 판정하되 판정 근거에 PSI `unavailable`을 남긴다 (§2.11). 호스트 PSI는 기존 `pressure(kind)` 별도 경로. |
| 회수 `memory.reclaim` | High 단계에서 leaf에 쓰기, 실제 해제 바이트를 재읽기 | `reclaim()` → `Metric<u64>` | 커널 미지원/권한이면 `Metric::Unavailable`. 쓰기가 성공했으나 해제 0이면 `Value(0)`으로 구분한다. `Unavailable`이면 대응 순서 3단계를 건너뛰고 이벤트로 남긴다. |

대응 순서(§2.11 Elevated→High→Critical)와의 연결: 1·2단계(신규 admission 제한, Build gate 축소)는 daemon tick이 `pressure_sample`로 판정한다. 3단계 회수와 4단계 `memory.high` 하향은 각 trait 메서드(`reclaim`, `apply_limits`)다. 5단계 체크포인트는 worktree 모듈(기존 sys, 이식 가능), 6단계 `evict_requested`/`pause_requested`는 daemon 이벤트, 7단계 종료는 `kill_tree`이며 `accepts_vivarium_kill`이 있고 `control_boundary` 안일 때만 허용한다. 어느 것도 가능하지 않으면 `critical_unresolved`로 보고하며 (§2.11), 그 뒤 조상 한도 OOM은 하네스 정책 결과다. Nested leaf의 `memory.max`는 `accepts_vivarium_kill`과 `accepts_scope_termination`을 모두 선언한 하네스일 때만 `prepare`가 허용하고, 아니면 진단 `hard_limit_not_accepted`로 거절한다. FakeBackend는 이 다섯 읽기 항목 각각에 `Unavailable`을 프로그래밍할 수 있어야 하며, 계약 테스트는 "PSI만 unavailable인 도메인은 판정 가능, 사용량 unavailable인 도메인은 admission 거절" 두 경우를 모두 검증한다.

## 4. Linux 구현 매핑

| 1층 메서드 | v0.1 대응 코드 | 비고 |
|---|---|---|
| `create_domain` / `apply_limits` | `platform.rs:221 launch_agent`, `cgroup.rs:182 create_layout`, `cgroup.rs:470 apply_limits` | scope는 systemd slice 아래 cgroup mkdir + procs 이동. 쓰기 후 재읽기. |
| `usage` | `cgroup.rs:419 usage`, `platform.rs:504 admission_usage` | `memory.current` 등. |
| `admission_snapshot` | `cgroup.rs:87 admission_memory_limits`, `doctor.rs:25 report_with_timeout` | 조상 워크 + 호스트 `MemAvailable`. |
| `host_memory` / `pressure` | `procfs.rs:119 host_memory`, `procfs.rs:125 host_psi` | `/proc/meminfo`, `/proc/pressure/*`(호스트). |
| `pressure_sample` (§2.11) | `cgroup.rs:419 usage`의 확장: 도메인별 `memory.current`/`memory.max`/`memory.high`/`memory.events` + `<domain>/memory.pressure` | 항목별 `Unavailable` 명시. `memory.reclaim`은 `cgroup.rs:445 reclaim`. |
| `reclaim` / `freeze` / `kill_tree` | `cgroup.rs:445 reclaim`, `cgroup.rs:455 freeze`, `platform.rs:1317 signal_children` + `cgroup.kill` | graceful→SIGTERM→재검증→kill→재검증 순서 유지. |
| `identity` / `is_same_process` | `procfs.rs:149 process`, `ownership.rs:121 record_matches`, `ownership.rs:58 boot_id`, `ownership.rs:402 pidfd_open` | pidfd는 이 구현 내부에서만. |
| `placement.probe` | SP-5 `probe.py` 의미론 + `doctor.rs` 탐색 + `platform.rs:825`의 `systemctl show Delegate` | §2.6 검사 10종과 §2.1 선택 알고리즘. scope 호출자는 Nested-or-refuse. |
| `placement.prepare` | SP-3/SP-5 실측 순서(move→enable→limit→readback) | EBUSY 회피 순서 포함. |
| `terminal.*` | `tmux.rs:66 create`, `tmux.rs:268 capture`, `tmux.rs:313 pane_entrypoint` | `systemd-run` scope 래핑(tmux.rs:80)은 launch 쪽으로. |
| `launch.spawn` | `architecture`의 Terminal 레그 + `platform.rs:736 prepare_build`(build cgroup) | DaemonSpawn/InPlaceExec은 v0.2 신규 경로. |

## 5. 마이그레이션 단계 (v0.1 동작 byte-for-byte 유지)

각 단계는 독립 커밋이며, 단계 사이에는 항상 `cargo test`가 통과해야 한다. wire 상수(`OwnershipRecord` JSON 필드, RPC 에러 문자열, doctor 출력)는 단계 1에서 golden fixture로 고정해 이후 단계의 diff=0을 게이트로 건다.

1. **동결**: 현재 `OwnershipRecord` 직렬화 JSON, doctor 출력(`vivarium-cli/src/linux.rs:305` 형식), 핵심 RPC 응답 샘플을 fixture로 저장. 코드 변경 없음.
2. **DTO 중립화**(core만): `AdmissionDomainSnapshot` 추가, `admission_cgroup_limits`를 그 위에 위임으로 재구현. `OwnershipRecord` 필드는 바꾸지 않는다. 게이트: 기존 core 테스트 전부 + fixture diff 0. (`cfg(target_os)` 0 유지.)
3. **sys trait 추출**: `backend.rs` trait·DTO 추가, 기존 `cgroup/procfs/ownership/tmux/platform` 함수를 Linux impl 내부로 이동, `LinuxPlatform`은 trait 조합 위임만 남긴다. daemon의 `rpc.rs`가 직접 쓰는 `SO_PEERCRED`(`rpc.rs:875`)·`pollfd`(`rpc.rs:679`)·`flock`(`rpc.rs:737`)는 `sys`의 `peer_uid`/`wait_readable` 헬퍼 뒤로 옮긴다. 이 단계에서 daemon·cli 코드는 sys 호출부 시그니처가 같으므로 무변경이다.
4. **어댑터 교체**: `impl Platform for LinuxPlatform`(`platform.rs:838`)을 `CorePlatformAdapter<LinuxBackend>`로 교체. `Backend` trait(engine.rs:49)와 CLI `Linux`(linux.rs:23)는 무변경.
5. **가짜 백엔드 + 계약 테스트**: `fake-backend` 피처, `run_backend_contract`를 Fake/Linux 양쪽에 실행, core 계약 테스트 추가. 게이트: D71 검증 ①②. 호스트에서 도는 통합 테스트는 D78 격리 규칙을 지킨다: unit은 `vvtest-*`만, 테스트 데몬은 전용 `XDG_RUNTIME_DIR`/`XDG_CONFIG_HOME`/`XDG_STATE_HOME`과 전용 소켓. 무거운 실행(cargo test, 메모리 실험)은 D79대로 memgate로 예약한다(cargo는 빌드 락 안에서 `--mib 2500`, 메모리 실험은 slice 한도+200 MiB를 `--usage-cgroup`으로).
6. **v0.2 신규 필드**: ARCHITECTURE §3의 `OwnershipRecord` 확장(`placement/launch/leg/host_cgroup`…)을 구 필드 유지 + 기본값 마이그레이션으로 추가. fixture는 단계 1의 구 JSON이 여전히 읽히는지로 갱신한 뒤 diff를 명시 기록한다.

롤백: 각 단계는 되돌리면 이전 단계 상태로 돌아간다. 특히 3단계는 파일 이동 위주라 `git revert`가 안전하다.

## 6. macOS (v0.3) 매핑과 미가용 항목

v0.3에서 추가되는 것은 sys 안의 `backend/macos_*.rs`와 진입점 선택(`#[cfg(target_os = "linux")]`/`"macos"`는 sys/lib 진입점과 cli 드라이버 선택에만)뿐이다. core/daemon의 스케줄러·상태 기계·admission은 무수정이어야 한다.

| trait 메서드 | macOS 구현 | 상태 |
|---|---|---|
| `create_domain` / `apply_limits` | process group만. macOS 커널은 `RLIMIT_AS`/`RLIMIT_RSS`를 메모리 한도로 강제하지 않으므로(UNCONFIRMED 항목이 아니라 한도 수단으로 쓰지 않음) 메모리 한도는 `unsupported`로 보고. | 미가용. admission이 유일한 방어, 초과는 사후 감지만. |
| `usage.memory_current` | `libproc`/`proc_pidinfo`의 RSS 합 | 근사(`approximate`). §2.10 규칙대로 근사값은 admission의 U로 쓰지 않는다(U=0). |
| `admission_snapshot` | 호스트 도메인만(A = `host_statistics` 기반 가용치). cgroup 도메인 없음 | 부분. Nested 도메인 트리는 미지원. |
| `pressure` (호스트) | PSI 없음. `Metric::Unavailable` (0으로 대체 금지) | 미가용. |
| `pressure_sample` (§2.11) | `memory.current`는 근사 RSS(§2.10대로 admission U로는 안 씀), `memory.events` 카운터 없음(`Unavailable`), 도메인 PSI 없음(`Unavailable("psi unavailable")`). 사용량/한도를 정확히 읽을 수 없으므로 도메인은 `unknown` → Nested 자체가 이미 거절이라 실무 영향은 Standalone 호스트 도메인 판정뿐 | 부분+미가용 명시. |
| `reclaim` | 없음 | 미가용 (`memory_reclaim=false`, `reclaim()`은 `Metric::Unavailable`). |
| `freeze` | 자손에게 `SIGSTOP`/`SIGCONT` (v0.1 freeze_children 의미와 다름: 프로세스 그룹 전체 정지라 idle 판정 전제 필수) | 근사, 주의 표기. |
| `kill_tree` | 소유 재검증 후 process group에 SIGTERM→SIGKILL | 가능. |
| `identity` / `boot_id` | `kern.boottime` + `proc_pidinfo(PROC_PIDTBSDINFO)` 시작 시각 | 가능. |
| `exited` / pidfd | pidfd 없음 → kqueue `EVFILT_PROC`/`NOTE_EXIT` | 가능(구현 내부 교체). |
| `placement.probe` | 위임 개념 없음 → Standalone만 긍정, Nested는 항상 `not_delegated` 거절, Adopt는 가능 | 부분. |
| `terminal.*` | tmux 바이너리 macOS에도 존재. 동일 trait, `tmux` 명령만 재사용 | 가능. |
| `launch.spawn/exec_in_place` | `posix_spawn`/`fork+exec`, `openpty` | 가능. |
| `peer_uid` (rpc) | `LOCAL_PEERCRED` (`xucred`) | 가능(구현 내부 교체). |
| Docker 통합(daemon `docker.rs`) | cgroup 레이아웃 탐색 전제라 당장은 미가용. `discover`를 trait로 빼 두면 Linux만 구현하고 macOS는 `Unavailable` 반환 | 미가용으로 시작. |
| `init`의 systemd 설치(cli `init/service.rs`) | launchd plist 설치로 교체 | v0.3 별도 구현. |

절대 하면 안 되는 것: 근사 사용량을 admission U로 쓰는 것, PSI 부재를 0으로 채우는 것, macOS process group을 cgroup인 척 속여 `control_boundary` 보장을 주장하는 것. 셋 다 ARCHITECTURE §2.10/§7의 `unavailable` 표기 규칙과 충돌한다.

## 7. 결론

- 경계는 sys trait 5종(자원 도메인, 프로세스 신원, placement probe, terminal, launch) + 기존 core `Platform` 어댑터다.
- Linux 구현은 기존 코드를 대체하지 않고 trait 뒤로 재배치한다. SP-5 probe와 SP-3 prepare 순서는 `PlacementProber`의 Linux 구현 명세가 된다.
- 검증 게이트는 D71 그대로다: Core 테스트가 FakeBackend로 돌고, core에 `cfg(target_os)`가 0이며, 마이그레이션 중 wire fixture diff가 0이다.
- macOS는 대부분 "가능/근사"이고, 자원 강제 한도와 PSI, reclaim, Nested만 미가용으로 시작한다. 가용성 거짓말을 하지 않는 것이 이 설계의 핵심이다.

## 부록: 전체 인벤토리 (file:line)

아래는 `inventory.py` 산출물 그대로다(헤딩 깊이만 조정). 한 줄 = 한 항목, `src`만 대상이며 doc-comment 줄은 `(doc)` 표시. `cfg_os` 0건이 D71 검증 기준 ②의 현재 상태다.

Total src hits (one category per line): 671
By crate: vivarium-core=44, vivarium-daemon=270, vivarium-cli=82, vivarium-sys=275
By category: cfg_os=0, procfs=20, cgroupfs=104, libc=132, os_unix=82, unix_socket=30, pidfd_process=29, external_program=33, systemd_tmux_git_docker=218, signals=11, abs_paths_env=12
Tests-dir hits (counted separately, not in tables): 114

### cfg_os (0)


### procfs (20)

- `crates/vivarium-core/src/lib.rs:81` (doc) — `/// Host-wide memory snapshot from /proc/meminfo (bytes).`
- `crates/vivarium-core/src/lib.rs:282` (doc) — `/// Pane (agent main process) PID and its /proc/<pid>/stat start time (field 22, clock ticks).`
- `crates/vivarium-daemon/src/docker.rs:584` — `boot_id: std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?,`
- `crates/vivarium-daemon/src/docker.rs:589` — `std::fs::read_to_string("/proc/sys/kernel/random/boot_id")`
- `crates/vivarium-daemon/src/docker.rs:811` — `boot_id: fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?,`
- `crates/vivarium-daemon/src/docker.rs:823` — `fs::read_to_string("/proc/sys/kernel/random/boot_id").is_ok_and(|id| id == self.boot_id)`
- `crates/vivarium-daemon/src/docker.rs:830` — `fs::read_to_string("/proc/sys/kernel/random/boot_id").is_ok_and(|id| id == self.boot_id)`
- `crates/vivarium-cli/src/init/detect.rs:40` — `fs::read_to_string("/proc/version")`
- `crates/vivarium-sys/src/cgroup.rs:32` — `fs::read_to_string("/proc/self/mounts").is_ok_and(|mounts| {`
- `crates/vivarium-sys/src/cgroup.rs:170` — `Path::new("/proc/self/fd").join(self.file.as_raw_fd().to_string())`
- `crates/vivarium-sys/src/doctor.rs:42` — `if !cgroup2 || !fs::read_to_string("/proc/1/comm").is_ok_and(|name| name.trim() == "systemd") {`
- `crates/vivarium-sys/src/lib.rs:575` — `while [ -e "/proc/$1/stat" ] && [ "$(cut -d " " -f 3 "/proc/$1/stat")" != Z ]; do`
- `crates/vivarium-sys/src/ownership.rs:59` — `let path = Path::new("/proc/sys/kernel/random/boot_id");`
- `crates/vivarium-sys/src/platform.rs:42` — `env::current_exe().map_err(|e| io_error(Path::new("/proc/self/exe"), e))?;`
- `crates/vivarium-sys/src/procfs.rs:120` — `let path = Path::new("/proc/meminfo");`
- `crates/vivarium-sys/src/procfs.rs:122` — `parse_meminfo(&text).ok_or_else(|| unavailable("required fields in /proc/meminfo"))`
- `crates/vivarium-sys/src/procfs.rs:127` — `PsiResource::Memory => "/proc/pressure/memory",`
- `crates/vivarium-sys/src/procfs.rs:128` — `PsiResource::Cpu => "/proc/pressure/cpu",`
- `crates/vivarium-sys/src/procfs.rs:129` — `PsiResource::Io => "/proc/pressure/io",`
- `crates/vivarium-sys/src/worktree/exclude.rs:50` — `let anchored = Path::new("/proc/self/fd").join(dir.as_raw_fd().to_string());`

### cgroupfs (104)

- `crates/vivarium-core/src/admission.rs:45` — `Self::Max => "memory.max",`
- `crates/vivarium-core/src/admission.rs:46` — `Self::High => "memory.high",`
- `crates/vivarium-core/src/admission.rs:825` — `path: "/sys/fs/cgroup/user.slice".into(),`
- `crates/vivarium-core/src/admission.rs:865` — `path: "/sys/fs/cgroup/user.slice".into(),`
- `crates/vivarium-core/src/admission.rs:889` — `path: "/sys/fs/cgroup/user.slice".into(),`
- `crates/vivarium-core/src/admission.rs:918` — `path: "/sys/fs/cgroup/user.slice/vivarium.slice".into(),`
- `crates/vivarium-core/src/admission.rs:950` — `path: "/sys/fs/cgroup/vivarium.slice".into(),`
- `crates/vivarium-core/src/admission.rs:1001` — `path: "/sys/fs/cgroup/user.slice".into(),`
- `crates/vivarium-core/src/lib.rs:285` (doc) — `/// cgroup v2 path relative to /sys/fs/cgroup.`
- `crates/vivarium-daemon/src/docker.rs:803` — `if !path.join("cgroup.events").is_file()`
- `crates/vivarium-daemon/src/docker.rs:871` — `fs::read_to_string(path.join("cgroup.events")).is_ok_and(|events| {`
- `crates/vivarium-daemon/src/docker.rs:1008` — `cgroup_root: PathBuf::from("/sys/fs/cgroup"),`
- `crates/vivarium-daemon/src/docker.rs:1429` — `fs::read_to_string(path.join("memory.current"))`
- `crates/vivarium-daemon/src/docker.rs:1467` — `let usage = fs::read_to_string(path.join("memory.current"))`
- `crates/vivarium-daemon/src/docker.rs:2295` — `fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2610` — `fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2734` — `fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2735` — `fs::write(group.join("memory.current"), "17\n").unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2755` — `fs::remove_file(group.join("memory.current")).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2771` — `fs::write(moved.join("cgroup.events"), "populated 1\n").unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2772` — `fs::write(moved.join("memory.current"), "20\n").unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2823` — `fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2824` — `fs::write(group.join("memory.current"), "20\n").unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2889` — `fs::write(local_group.join("cgroup.events"), "populated 1\n").unwrap();`
- `crates/vivarium-daemon/src/docker.rs:3077` — `fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();`
- `crates/vivarium-daemon/src/docker.rs:3078` — `fs::write(group.join("memory.current"), "17\n").unwrap();`
- `crates/vivarium-daemon/src/docker.rs:3182` — `fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();`
- `crates/vivarium-daemon/src/docker.rs:3283` — `group.join("cgroup.events"),`
- `crates/vivarium-daemon/src/docker.rs:3287` — `fs::write(group.join("memory.current"), "17\n").unwrap();`
- `crates/vivarium-daemon/src/engine/tests.rs:139` — `path: "/sys/fs/cgroup/user.slice/memory.current".into(),`
- `crates/vivarium-daemon/src/engine/tests.rs:1704` — `path: "/sys/fs/cgroup/user.slice".into(),`
- `crates/vivarium-daemon/src/engine/tests.rs:1799` — `.contains("memory.current"));`
- `crates/vivarium-daemon/src/engine/tests.rs:1832` — `path: "/sys/fs/cgroup/user.slice".into(),`
- `crates/vivarium-cli/src/init/service.rs:410` — `assert!(MANUAL.contains("vivarium daemon") && MANUAL.contains("memory.max"));`
- `crates/vivarium-sys/src/cgroup.rs:19` — `pub const MOUNT: &str = "/sys/fs/cgroup";`
- `crates/vivarium-sys/src/cgroup.rs:80` — `read(&path.join("cgroup.controllers"))`
- `crates/vivarium-sys/src/cgroup.rs:108` — `Ok(_) => match read(&path.join("memory.current")) {`
- `crates/vivarium-sys/src/cgroup.rs:131` — `current_bytes: number_required(&path.join("memory.current"))?,`
- `crates/vivarium-sys/src/cgroup.rs:179` — `write(&group.join("cgroup.procs"), pid.to_string(), false)`
- `crates/vivarium-sys/src/cgroup.rs:213` — `&scope.join("cgroup.subtree_control"),`
- `crates/vivarium-sys/src/cgroup.rs:244` — `write(&group.join("cgroup.subtree_control"), "+memory", false)?;`
- `crates/vivarium-sys/src/cgroup.rs:245` — `write(&group.join("cgroup.subtree_control"), "+pids", false)?;`
- `crates/vivarium-sys/src/cgroup.rs:246` — `write(&builds.join("cgroup.subtree_control"), "+memory", false)?;`
- `crates/vivarium-sys/src/cgroup.rs:249` — `write(&group.join("memory.oom.group"), "1", false)?;`
- `crates/vivarium-sys/src/cgroup.rs:250` — `if read(&group.join("memory.oom.group"))?.trim() != "1" {`
- `crates/vivarium-sys/src/cgroup.rs:255` — `if number_required(&manager.join("pids.current"))? != 1`
- `crates/vivarium-sys/src/cgroup.rs:291` — `let path = dir.path().join("cgroup.procs");`
- `crates/vivarium-sys/src/cgroup.rs:323` — `memory_current: number_required(&path.join("memory.current")).ok(),`
- `crates/vivarium-sys/src/cgroup.rs:324` — `memory_peak: number_required(&path.join("memory.peak")).ok(),`
- `crates/vivarium-sys/src/cgroup.rs:325` — `cpu_usage_usec: read(&path.join("cpu.stat"))`
- `crates/vivarium-sys/src/cgroup.rs:376` — `let path = group.join("cgroup.procs");`
- `crates/vivarium-sys/src/cgroup.rs:415` — `let path = group.join("cgroup.events");`
- `crates/vivarium-sys/src/cgroup.rs:423` — `memory_current: number_required(&group.join("memory.current"))?,`
- `crates/vivarium-sys/src/cgroup.rs:424` — `memory_peak: number("memory.peak"),`
- `crates/vivarium-sys/src/cgroup.rs:425` — `swap_current: number("memory.swap.current"),`
- `crates/vivarium-sys/src/cgroup.rs:426` — `cpu_usage_usec: metric(file("cpu.stat").and_then(|text| keyed_u64(&text, "usage_usec"))),`
- `crates/vivarium-sys/src/cgroup.rs:427` — `pids: number("pids.current"),`
- `crates/vivarium-sys/src/cgroup.rs:428` — `oom_kill: metric(file("memory.events").and_then(|text| keyed_u64(&text, "oom_kill"))),`
- `crates/vivarium-sys/src/cgroup.rs:429` — `memory_pressure: metric(file("memory.pressure").and_then(|text| memory_psi(&text))),`
- `crates/vivarium-sys/src/cgroup.rs:449` — `let current = group.join("memory.current");`
- `crates/vivarium-sys/src/cgroup.rs:451` — `write(&group.join("memory.reclaim"), bytes.to_string(), false)?;`
- `crates/vivarium-sys/src/cgroup.rs:457` — `write(&group.join("cgroup.freeze"), value.to_string(), false)?;`
- `crates/vivarium-sys/src/cgroup.rs:483` — `"cpu.weight",`
- `crates/vivarium-sys/src/cgroup.rs:488` — `"cpu.max",`
- `crates/vivarium-sys/src/cgroup.rs:492` — `("pids.max", limits.pids_max.map(|v| v.to_string()), false),`
- `crates/vivarium-sys/src/cgroup.rs:494` — `"memory.swap.max",`
- `crates/vivarium-sys/src/cgroup.rs:499` — `"memory.high",`
- `crates/vivarium-sys/src/cgroup.rs:503` — `("memory.max", limits.memory_max.map(|v| v.to_string()), true),`
- `crates/vivarium-sys/src/cgroup.rs:509` — `if knob == "memory.swap.max" && !path.exists() {`
- `crates/vivarium-sys/src/cgroup.rs:604` — `fs::write(path.join("memory.max"), max).unwrap();`
- `crates/vivarium-sys/src/cgroup.rs:605` — `fs::write(path.join("memory.high"), high).unwrap();`
- `crates/vivarium-sys/src/cgroup.rs:606` — `fs::write(path.join("memory.current"), current).unwrap();`
- `crates/vivarium-sys/src/cgroup.rs:627` — `fs::write(user.join("memory.high"), "max").unwrap();`
- `crates/vivarium-sys/src/cgroup.rs:636` — `fs::write(user.join("memory.high"), "7500").unwrap();`
- `crates/vivarium-sys/src/cgroup.rs:638` — `fs::remove_file(user.join("memory.current")).unwrap();`
- `crates/vivarium-sys/src/cgroup.rs:639` — `fs::create_dir(user.join("memory.current")).unwrap();`
- `crates/vivarium-sys/src/cgroup.rs:648` — `.contains("memory.current"));`
- `crates/vivarium-sys/src/cgroup.rs:650` — `fs::write(user.join("memory.high"), "broken").unwrap();`
- `crates/vivarium-sys/src/cgroup.rs:654` — `.contains("memory.high"));`
- `crates/vivarium-sys/src/cgroup.rs:655` — `fs::remove_file(user.join("memory.high")).unwrap();`
- `crates/vivarium-sys/src/cgroup.rs:659` — `.contains("memory.high"));`
- `crates/vivarium-sys/src/cgroup.rs:668` — `fs::write(manager.join("memory.max"), "max").unwrap();`
- `crates/vivarium-sys/src/cgroup.rs:669` — `fs::write(manager.join("memory.high"), "max").unwrap();`
- `crates/vivarium-sys/src/cgroup.rs:676` — `fs::write(manager.join("memory.high"), "1000").unwrap();`
- `crates/vivarium-sys/src/cgroup.rs:677` — `fs::write(manager.join("memory.current"), "250").unwrap();`
- `crates/vivarium-sys/src/doctor.rs:81` — `capabilities.memory_reclaim = group.join("memory.reclaim").is_file();`
- `crates/vivarium-sys/src/doctor.rs:82` — `capabilities.cgroup_freeze = group.join("cgroup.freeze").is_file();`
- `crates/vivarium-sys/src/doctor.rs:83` — `capabilities.cgroup_kill = group.join("cgroup.kill").is_file();`
- `crates/vivarium-sys/src/platform.rs:467` — `let path = group.join("cpu.max");`
- `crates/vivarium-sys/src/platform.rs:492` — `let path = group.join("io.weight");`
- `crates/vivarium-sys/src/platform.rs:519` — `&group.path().join("memory.current"),`
- `crates/vivarium-sys/src/platform.rs:533` — `let max = fs::read_to_string(group.join("memory.swap.max")).ok()?;`
- `crates/vivarium-sys/src/platform.rs:536` — `let used = fs::read_to_string(group.join("memory.swap.current")).ok()?;`
- `crates/vivarium-sys/src/platform.rs:890` — `cgroup::read(&path.join("memory.events")).ok()?,`
- `crates/vivarium-sys/src/platform.rs:891` — `cgroup::read(&path.join("memory.max")).ok()?,`
- `crates/vivarium-sys/src/platform.rs:942` — `let text = read("memory.high")?;`
- `crates/vivarium-sys/src/platform.rs:951` — `let weight = read("cpu.weight")?;`
- `crates/vivarium-sys/src/platform.rs:952` — `let quota = read("cpu.max")?;`
- `crates/vivarium-sys/src/platform.rs:970` — `let text = read("io.weight")?;`
- `crates/vivarium-sys/src/platform.rs:986` — `let requested = match cgroup::read(&path.join("cgroup.freeze"))?.trim() {`
- `crates/vivarium-sys/src/platform.rs:1350` — `match cgroup::write(&path.join("cgroup.kill"), "1", false) {`
- `crates/vivarium-sys/src/tmux.rs:380` — `events: cgroup::read(&path.join("memory.events"))?,`
- `crates/vivarium-sys/src/tmux.rs:381` — `max: cgroup::read(&path.join("memory.max"))?,`
- `crates/vivarium-sys/src/tmux.rs:428` — `let path = group.path().join(cgroup::MAIN).join("cgroup.procs");`

### libc (132)

- `crates/vivarium-daemon/src/docker.rs:226` [O_NONBLOCK] — `.custom_flags(libc::O_NONBLOCK)`
- `crates/vivarium-daemon/src/engine/enforce.rs:62` [ENOENT] — `Some(libc::ENOENT) => Some(ControlStatus::Gone),`
- `crates/vivarium-daemon/src/engine/enforce.rs:63` [EACCES] — `Some(libc::EACCES | libc::EPERM) => Some(ControlStatus::Degraded),`
- `crates/vivarium-daemon/src/engine/tests.rs:3507` [EBUSY] — `state.memory_errno = Some(libc::EBUSY);`
- `crates/vivarium-daemon/src/engine/tests.rs:3532` [EBUSY] — `assert_eq!(failures[0].1.errno, Some(libc::EBUSY));`
- `crates/vivarium-daemon/src/engine/tests.rs:3538` [ENOENT] — `(libc::ENOENT, false),`
- `crates/vivarium-daemon/src/engine/tests.rs:3539` [EACCES] — `(libc::EACCES, true),`
- `crates/vivarium-daemon/src/engine/tests.rs:3540` [EPERM] — `(libc::EPERM, true),`
- `crates/vivarium-daemon/src/integration.rs:58` [geteuid] — `let euid = unsafe { libc::geteuid() };`
- `crates/vivarium-daemon/src/integration.rs:85` [O_NOFOLLOW] — `.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)`
- `crates/vivarium-daemon/src/integration.rs:90` [ELOOP] — `Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {`
- `crates/vivarium-daemon/src/integration.rs:224` [O_NOFOLLOW] — `.custom_flags(libc::O_NOFOLLOW)`
- `crates/vivarium-daemon/src/integration.rs:386` [O_NONBLOCK] — `.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)`
- `crates/vivarium-daemon/src/rpc.rs:674` [pollfd] — `let mut fd = libc::pollfd {`
- `crates/vivarium-daemon/src/rpc.rs:676` [POLLIN] — `events: libc::POLLIN | libc::POLLRDHUP,`
- `crates/vivarium-daemon/src/rpc.rs:680` [poll] — `if unsafe { libc::poll(&mut fd, 1, timeout_ms) } < 0 {`
- `crates/vivarium-daemon/src/rpc.rs:694` [O_NOCTTY] — `.custom_flags(libc::O_NOCTTY | libc::O_NOFOLLOW | libc::O_NONBLOCK)`
- `crates/vivarium-daemon/src/rpc.rs:697` [fcntl] — `let flags = unsafe { libc::fcntl(tty.as_raw_fd(), libc::F_GETFL) };`
- `crates/vivarium-daemon/src/rpc.rs:699` [isatty] — `|| unsafe { libc::isatty(tty.as_raw_fd()) } != 1`
- `crates/vivarium-daemon/src/rpc.rs:700` [fcntl] — `|| unsafe { libc::fcntl(tty.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0`
- `crates/vivarium-daemon/src/rpc.rs:734` [O_NOFOLLOW] — `.custom_flags(libc::O_NOFOLLOW)`
- `crates/vivarium-daemon/src/rpc.rs:737` [flock] — `if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {`
- `crates/vivarium-daemon/src/rpc.rs:771` [EMFILE] — `libc::EMFILE`
- `crates/vivarium-daemon/src/rpc.rs:772` [ENFILE] — `| libc::ENFILE`
- `crates/vivarium-daemon/src/rpc.rs:773` [ENOBUFS] — `| libc::ENOBUFS`
- `crates/vivarium-daemon/src/rpc.rs:774` [ENOMEM] — `| libc::ENOMEM`
- `crates/vivarium-daemon/src/rpc.rs:775` [ECONNABORTED] — `| libc::ECONNABORTED`
- `crates/vivarium-daemon/src/rpc.rs:776` [EPROTO] — `| libc::EPROTO`
- `crates/vivarium-daemon/src/rpc.rs:777` [EINTR] — `| libc::EINTR`
- `crates/vivarium-daemon/src/rpc.rs:778` [EAGAIN] — `| libc::EAGAIN`
- `crates/vivarium-daemon/src/rpc.rs:875` [ucred] — `let mut peer = libc::ucred {`
- `crates/vivarium-daemon/src/rpc.rs:880` [ucred] — `let mut length = size_of::<libc::ucred>() as libc::socklen_t;`
- `crates/vivarium-daemon/src/rpc.rs:883` [getsockopt] — `libc::getsockopt(`
- `crates/vivarium-daemon/src/rpc.rs:885` [SOL_SOCKET] — `libc::SOL_SOCKET,`
- `crates/vivarium-daemon/src/rpc.rs:886` [SO_PEERCRED] — `libc::SO_PEERCRED,`
- `crates/vivarium-daemon/src/rpc.rs:887` [ucred] — `(&mut peer as *mut libc::ucred).cast(),`
- `crates/vivarium-daemon/src/rpc.rs:890` [geteuid] — `&& peer.uid == libc::geteuid()`
- `crates/vivarium-daemon/src/rpc.rs:1045` [EMFILE] — `libc::EMFILE,`
- `crates/vivarium-daemon/src/rpc.rs:1046` [ENFILE] — `libc::ENFILE,`
- `crates/vivarium-daemon/src/rpc.rs:1047` [ENOBUFS] — `libc::ENOBUFS,`
- `crates/vivarium-daemon/src/rpc.rs:1048` [ENOMEM] — `libc::ENOMEM,`
- `crates/vivarium-daemon/src/rpc.rs:1049` [ECONNABORTED] — `libc::ECONNABORTED,`
- `crates/vivarium-daemon/src/rpc.rs:1050` [EPROTO] — `libc::EPROTO,`
- `crates/vivarium-daemon/src/rpc.rs:1051` [EINTR] — `libc::EINTR,`
- `crates/vivarium-daemon/src/rpc.rs:1052` [EAGAIN] — `libc::EAGAIN,`
- `crates/vivarium-daemon/src/rpc.rs:1053` [EWOULDBLOCK] — `libc::EWOULDBLOCK,`
- `crates/vivarium-daemon/src/rpc.rs:1058` [EBADF] — `libc::EBADF,`
- `crates/vivarium-daemon/src/rpc.rs:1059` [EINVAL] — `libc::EINVAL,`
- `crates/vivarium-daemon/src/rpc.rs:1060` [ENOTSOCK] — `libc::ENOTSOCK,`
- `crates/vivarium-daemon/src/rpc.rs:1061` [EOPNOTSUPP] — `libc::EOPNOTSUPP,`
- `crates/vivarium-daemon/src/rpc.rs:1062` [EFAULT] — `libc::EFAULT,`
- `crates/vivarium-daemon/src/rpc.rs:1063` [EIO] — `libc::EIO,`
- `crates/vivarium-daemon/src/rpc.rs:1081` [EMFILE] — `let fd_limit = || Err(io::Error::from_raw_os_error(libc::EMFILE));`
- `crates/vivarium-daemon/src/rpc.rs:1099` [EBADF] — `let fatal = Err(io::Error::from_raw_os_error(libc::EBADF));`
- `crates/vivarium-daemon/src/rpc.rs:1107` [EBADF] — `assert_eq!(error.raw_os_error(), Some(libc::EBADF));`
- `crates/vivarium-cli/src/gate.rs:163` [rusage] — `let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();`
- `crates/vivarium-cli/src/gate.rs:169` [wait4] — `libc::wait4(`
- `crates/vivarium-cli/src/gate.rs:170` [pid_t] — `child.id() as libc::pid_t,`
- `crates/vivarium-cli/src/gate.rs:189` [timeval] — `let micros = |time: libc::timeval| (time.tv_sec as u64) * 1_000_000 + time.tv_usec as u64;`
- `crates/vivarium-cli/src/gate.rs:219` [pid_t] — `fn track_process_group() -> Result<libc::pid_t> {`
- `crates/vivarium-cli/src/gate.rs:223` [prctl] — `if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 {`
- `crates/vivarium-cli/src/gate.rs:226` [getpgrp] — `Ok(libc::getpgrp())`
- `crates/vivarium-cli/src/gate.rs:230` [pid_t] — `fn wait_for_process_group(group: libc::pid_t) -> Result<()> {`
- `crates/vivarium-cli/src/gate.rs:234` [waitpid] — `if unsafe { libc::waitpid(-group, std::ptr::null_mut(), 0) } >= 0 {`
- `crates/vivarium-cli/src/gate.rs:239` [ECHILD] — `Some(libc::ECHILD) => return Ok(()),`
- `crates/vivarium-cli/src/gate.rs:240` [EINTR] — `Some(libc::EINTR) => continue,`
- `crates/vivarium-cli/src/gate.rs:287` [O_NONBLOCK] — `.custom_flags(libc::O_NONBLOCK)`
- `crates/vivarium-cli/src/main.rs:423` [ttyname_r] — `unsafe { libc::ttyname_r(libc::STDIN_FILENO, name.as_mut_ptr().cast(), name.len()) };`
- `crates/vivarium-sys/src/cgroup.rs:73` [O_NONBLOCK] — `.custom_flags(if nonblocking { libc::O_NONBLOCK } else { 0 })`
- `crates/vivarium-sys/src/cgroup.rs:160` [O_DIRECTORY] — `.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)`
- `crates/vivarium-sys/src/cgroup.rs:299` [write] — `if libc::write(file.as_raw_fd(), b"0".as_ptr().cast(), 1) == 1 {`
- `crates/vivarium-sys/src/cgroup.rs:350` [EBUSY] — `return Err(io_error(path, io::Error::from_raw_os_error(libc::EBUSY)));`
- `crates/vivarium-sys/src/cgroup.rs:553` [sysconf] — `let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };`
- `crates/vivarium-sys/src/lib.rs:56` [geteuid] — `unsafe { libc::geteuid() }`
- `crates/vivarium-sys/src/lib.rs:88` [ECHILD] — `Err(err) if err.raw_os_error() == Some(libc::ECHILD) => {}`
- `crates/vivarium-sys/src/lib.rs:193` [POLLIN] — `poll_fd(stdout.as_ref(), libc::POLLIN),`
- `crates/vivarium-sys/src/lib.rs:194` [POLLIN] — `poll_fd(stderr.as_ref(), libc::POLLIN),`
- `crates/vivarium-sys/src/lib.rs:195` [POLLOUT] — `poll_fd(stdin.as_ref(), libc::POLLOUT),`
- `crates/vivarium-sys/src/lib.rs:199` [poll] — `if unsafe { libc::poll(pipes.as_mut_ptr(), pipes.len() as _, millis as _) } == -1 {`
- `crates/vivarium-sys/src/lib.rs:210` [ECHILD] — `Err(PlatformError::Io { source, .. }) if source.raw_os_error() == Some(libc::ECHILD) => {}`
- `crates/vivarium-sys/src/lib.rs:258` [siginfo_t] — `let mut info: libc::siginfo_t = std::mem::zeroed();`
- `crates/vivarium-sys/src/lib.rs:259` [waitid] — `if libc::waitid(`
- `crates/vivarium-sys/src/lib.rs:260` [P_PID] — `libc::P_PID,`
- `crates/vivarium-sys/src/lib.rs:263` [WEXITED] — `libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,`
- `crates/vivarium-sys/src/lib.rs:273` [CLD_EXITED] — `Ok((info.si_pid() != 0).then(|| info.si_code == libc::CLD_EXITED && info.si_status() == 0))`
- `crates/vivarium-sys/src/lib.rs:279` [fcntl] — `if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {`
- `crates/vivarium-sys/src/lib.rs:313` [c_short] — `fn poll_fd(pipe: Option<&impl AsRawFd>, events: libc::c_short) -> libc::pollfd {`
- `crates/vivarium-sys/src/lib.rs:314` [pollfd] — `libc::pollfd {`
- `crates/vivarium-sys/src/lib.rs:324` [kill] — `if unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) } == -1 {`
- `crates/vivarium-sys/src/lib.rs:401` [O_NOFOLLOW] — `.custom_flags(libc::O_NOFOLLOW)`
- `crates/vivarium-sys/src/lib.rs:405` [LOCK_EX] — `libc::LOCK_EX | libc::LOCK_NB`
- `crates/vivarium-sys/src/lib.rs:407` [LOCK_EX] — `libc::LOCK_EX`
- `crates/vivarium-sys/src/lib.rs:411` [flock] — `if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {`
- `crates/vivarium-sys/src/ownership.rs:378` [syscall] — `libc::syscall(`
- `crates/vivarium-sys/src/ownership.rs:379` [SYS_pidfd_send_signal] — `libc::SYS_pidfd_send_signal,`
- `crates/vivarium-sys/src/ownership.rs:382` [siginfo_t] — `std::ptr::null::<libc::siginfo_t>(),`
- `crates/vivarium-sys/src/ownership.rs:388` [ESRCH] — `if err.raw_os_error() != Some(libc::ESRCH) {`
- `crates/vivarium-sys/src/ownership.rs:402` [syscall] — `let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };`
- `crates/vivarium-sys/src/ownership.rs:405` [ESRCH] — `return if err.raw_os_error() == Some(libc::ESRCH) {`
- `crates/vivarium-sys/src/platform.rs:198` [WIFEXITED] — `if libc::WIFEXITED(status) {`
- `crates/vivarium-sys/src/platform.rs:199` [WEXITSTATUS] — `Some(libc::WEXITSTATUS(status))`
- `crates/vivarium-sys/src/platform.rs:200` [WIFSIGNALED] — `} else if libc::WIFSIGNALED(status) {`
- `crates/vivarium-sys/src/platform.rs:201` [WTERMSIG] — `Some(128 + libc::WTERMSIG(status))`
- `crates/vivarium-sys/src/platform.rs:778` [EBUSY] — `Err(PlatformError::Io { source, .. }) if source.raw_os_error() == Some(libc::EBUSY) => {`
- `crates/vivarium-sys/src/platform.rs:918` [WIFEXITED] — `.map(|status| libc::WIFEXITED(status))`
- `crates/vivarium-sys/src/platform.rs:1072` [ESRCH] — `if source.raw_os_error() == Some(libc::ESRCH) => {}`
- `crates/vivarium-sys/src/platform.rs:1147` [SIGINT] — `if !send_signals(&mut || ownership::signal(main, libc::SIGINT))? {`
- `crates/vivarium-sys/src/platform.rs:1160` [SIGTERM] — `if !send_signals(&mut || ownership::signal(pane, libc::SIGTERM))? {`
- `crates/vivarium-sys/src/platform.rs:1171` [SIGTERM] — `signal_children(&current, slot.record.root_pid, libc::SIGTERM)`
- `crates/vivarium-sys/src/platform.rs:1196` [SIGKILL] — `ownership::signal(pane, libc::SIGKILL)?;`
- `crates/vivarium-sys/src/platform.rs:1199` [SIGKILL] — `signal_children(&members, slot.record.root_pid, libc::SIGKILL)?;`
- `crates/vivarium-sys/src/platform.rs:1299` [SIGTERM] — `ownership::signal(&server, libc::SIGTERM)`
- `crates/vivarium-sys/src/platform.rs:1354` [EOPNOTSUPP] — `|| source.raw_os_error() == Some(libc::EOPNOTSUPP) =>`
- `crates/vivarium-sys/src/platform.rs:1387` [sysconf] — `let ticks_per_sec = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };`
- `crates/vivarium-sys/src/procfs.rs:174` [ESRCH] — `Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => {`
- `crates/vivarium-sys/src/tmux.rs:336` [c_int] — `extern "C" fn keep_reaping(_: libc::c_int) {}`
- `crates/vivarium-sys/src/tmux.rs:446` [prctl] — `if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 {`
- `crates/vivarium-sys/src/tmux.rs:449` [sigaction] — `let mut action: libc::sigaction = std::mem::zeroed();`
- `crates/vivarium-sys/src/tmux.rs:451` [sigemptyset] — `libc::sigemptyset(&mut action.sa_mask);`
- `crates/vivarium-sys/src/tmux.rs:452` [SIGHUP] — `for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM] {`
- `crates/vivarium-sys/src/tmux.rs:453` [sigaction] — `if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {`
- `crates/vivarium-sys/src/tmux.rs:463` [write] — `if unsafe { libc::write(file.as_raw_fd(), b"0".as_ptr().cast(), 1) } == 1 {`
- `crates/vivarium-sys/src/tmux.rs:475` [waitpid] — `let pid = unsafe { libc::waitpid(-1, &mut status, 0) };`
- `crates/vivarium-sys/src/tmux.rs:484` [EINTR] — `Some(libc::EINTR) => continue,`
- `crates/vivarium-sys/src/tmux.rs:485` [ECHILD] — `Some(libc::ECHILD) => {`
- `crates/vivarium-sys/src/worktree/exclude.rs:35` [O_DIRECTORY] — `.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)`
- `crates/vivarium-sys/src/worktree/exclude.rs:40` [S_ISGID] — `if common_mode & libc::S_ISGID != 0 {`
- `crates/vivarium-sys/src/worktree/exclude.rs:56` [O_NOFOLLOW] — `.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)`
- `crates/vivarium-sys/src/worktree.rs:366` [fcntl] — `if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {`
- `crates/vivarium-sys/src/worktree.rs:934` [O_NOFOLLOW] — `.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)`
- `crates/vivarium-sys/src/worktree.rs:948` [O_NOFOLLOW] — `.custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)`
- `crates/vivarium-sys/src/worktree.rs:1623` [O_NOFOLLOW] — `.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)`

### os_unix (82)

- `crates/vivarium-daemon/src/docker.rs:7` — `use std::os::unix::fs::{MetadataExt, OpenOptionsExt};`
- `crates/vivarium-daemon/src/docker.rs:1877` — `let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:1878` — `std::os::unix::fs::symlink(&socket, &alias).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:1917` — `use std::os::unix::fs::PermissionsExt;`
- `crates/vivarium-daemon/src/docker.rs:2038` — `let _original_socket = std::os::unix::net::UnixListener::bind(&original).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2039` — `let _replacement_socket = std::os::unix::net::UnixListener::bind(&replacement).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2127` — `let _original_socket = std::os::unix::net::UnixListener::bind(&original).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2128` — `let _replacement_socket = std::os::unix::net::UnixListener::bind(&replacement).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2251` — `let _original_socket = std::os::unix::net::UnixListener::bind(&original).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2335` — `let _listener_a = std::os::unix::net::UnixListener::bind(&socket_a).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2338` — `let _listener_b = std::os::unix::net::UnixListener::bind(&socket_b).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2340` — `std::os::unix::fs::symlink(&socket_a, &current).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2409` — `std::os::unix::fs::symlink(&socket_b, &current).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2434` — `let _listener = std::os::unix::net::UnixListener::bind(&socket_a).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2437` — `std::os::unix::fs::symlink(&socket_a, &current).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2499` — `let _listener_a = std::os::unix::net::UnixListener::bind(&socket_a).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:2501` — `let _listener_b = std::os::unix::net::UnixListener::bind(&socket_b).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:3061` — `let _listener_a = std::os::unix::net::UnixListener::bind(&socket_a).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:3063` — `let _listener_b = std::os::unix::net::UnixListener::bind(&socket_b).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:3065` — `std::os::unix::fs::symlink(&socket_a, &alias).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:3102` — `std::os::unix::fs::symlink(&socket_b, &alias).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:3166` — `let _listener_a = std::os::unix::net::UnixListener::bind(&socket_a).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:3168` — `let _listener_b = std::os::unix::net::UnixListener::bind(&socket_b).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:3170` — `std::os::unix::fs::symlink(&socket_a, &alias).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:3204` — `std::os::unix::fs::symlink(&socket_b, &alias).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:3238` — `_listeners: Vec<std::os::unix::net::UnixListener>,`
- `crates/vivarium-daemon/src/docker.rs:3271` — `let listener_a = std::os::unix::net::UnixListener::bind(&socket_a).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:3273` — `let listener_b = std::os::unix::net::UnixListener::bind(&socket_b_path).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:3434` — `use std::os::unix::ffi::OsStrExt;`
- `crates/vivarium-daemon/src/docker.rs:3441` — `let _listener = std::os::unix::net::UnixListener::bind(&real).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:3444` — `std::os::unix::fs::symlink(&real, &alias).unwrap();`
- `crates/vivarium-daemon/src/engine/tests.rs:2` — `use std::os::unix::net::UnixStream;`
- `crates/vivarium-daemon/src/engine/tests.rs:2754` — `use std::os::unix::fs::PermissionsExt;`
- `crates/vivarium-daemon/src/integration.rs:5` — `use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};`
- `crates/vivarium-daemon/src/integration.rs:434` — `std::os::unix::fs::symlink(&target, &config).unwrap();`
- `crates/vivarium-daemon/src/integration.rs:481` — `std::os::unix::fs::symlink(&original, &path).unwrap();`
- `crates/vivarium-daemon/src/integration.rs:504` — `use std::os::unix::fs::PermissionsExt;`
- `crates/vivarium-daemon/src/integration.rs:525` — `use std::os::unix::fs::PermissionsExt;`
- `crates/vivarium-daemon/src/rpc.rs:5` — `use std::os::fd::{AsRawFd, RawFd};`
- `crates/vivarium-daemon/src/rpc.rs:6` — `use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};`
- `crates/vivarium-daemon/src/rpc.rs:7` — `use std::os::unix::net::{UnixListener, UnixStream};`
- `crates/vivarium-daemon/src/store.rs:3` — `use std::os::unix::ffi::{OsStrExt, OsStringExt};`
- `crates/vivarium-cli/src/config_cmd.rs:64` — `use std::os::unix::ffi::OsStrExt;`
- `crates/vivarium-cli/src/gate.rs:3` — `use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};`
- `crates/vivarium-cli/src/gate.rs:4` — `use std::os::unix::process::ExitStatusExt;`
- `crates/vivarium-cli/src/init/detect.rs:3` — `use std::os::unix::fs::PermissionsExt;`
- `crates/vivarium-cli/src/init/save.rs:6` — `use std::os::unix::fs::MetadataExt;`
- `crates/vivarium-cli/src/init/save.rs:480` — `use std::os::unix::fs::PermissionsExt;`
- `crates/vivarium-cli/src/init/save.rs:487` — `use std::os::unix::fs::MetadataExt;`
- `crates/vivarium-cli/src/init/save.rs:533` — `use std::os::unix::fs::symlink;`
- `crates/vivarium-cli/src/init/save.rs:593` — `use std::os::unix::fs::MetadataExt;`
- `crates/vivarium-cli/src/init/service.rs:1` — `use std::os::unix::net::UnixStream;`
- `crates/vivarium-cli/src/init/service.rs:452` — `use std::os::unix::fs::{MetadataExt, PermissionsExt};`
- `crates/vivarium-cli/src/init/service.rs:616` — `let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();`
- `crates/vivarium-cli/src/init/service.rs:618` — `use std::os::unix::fs::PermissionsExt;`
- `crates/vivarium-cli/src/linux.rs:130` — `VerifyDaemon(std::os::unix::net::UnixStream),`
- `crates/vivarium-cli/src/linux.rs:245` — `pub(crate) fn connect_daemon(path: &Path) -> Result<std::os::unix::net::UnixStream> {`
- `crates/vivarium-cli/src/main.rs:8` — `use std::os::unix::process::CommandExt;`
- `crates/vivarium-cli/src/main.rs:439` — `use std::os::unix::net::{UnixListener, UnixStream};`
- `crates/vivarium-cli/src/main.rs:480` — `use std::os::unix::net::UnixListener;`
- `crates/vivarium-sys/src/cgroup.rs:6` — `use std::os::fd::AsRawFd;`
- `crates/vivarium-sys/src/cgroup.rs:7` — `use std::os::unix::fs::{MetadataExt, OpenOptionsExt};`
- `crates/vivarium-sys/src/cgroup.rs:8` — `use std::os::unix::process::CommandExt;`
- `crates/vivarium-sys/src/doctor.rs:4` — `use std::os::unix::fs::MetadataExt;`
- `crates/vivarium-sys/src/lib.rs:20` — `use std::os::fd::AsRawFd;`
- `crates/vivarium-sys/src/lib.rs:21` — `use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};`
- `crates/vivarium-sys/src/lib.rs:22` — `use std::os::unix::process::CommandExt;`
- `crates/vivarium-sys/src/ownership.rs:7` — `use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};`
- `crates/vivarium-sys/src/ownership.rs:8` — `use std::os::unix::fs::MetadataExt;`
- `crates/vivarium-sys/src/platform.rs:5` — `use std::os::unix::ffi::OsStrExt;`
- `crates/vivarium-sys/src/platform.rs:6` — `use std::os::unix::fs::{DirBuilderExt, MetadataExt};`
- `crates/vivarium-sys/src/tmux.rs:8` — `use std::os::fd::AsRawFd;`
- `crates/vivarium-sys/src/tmux.rs:9` — `use std::os::unix::ffi::{OsStrExt, OsStringExt};`
- `crates/vivarium-sys/src/tmux.rs:10` — `use std::os::unix::fs::FileTypeExt;`
- `crates/vivarium-sys/src/tmux.rs:11` — `use std::os::unix::net::UnixStream;`
- `crates/vivarium-sys/src/tmux.rs:12` — `use std::os::unix::process::CommandExt;`
- `crates/vivarium-sys/src/worktree/exclude.rs:4` — `use std::os::fd::AsRawFd;`
- `crates/vivarium-sys/src/worktree/exclude.rs:5` — `use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};`
- `crates/vivarium-sys/src/worktree.rs:7` — `use std::os::fd::AsRawFd;`
- `crates/vivarium-sys/src/worktree.rs:8` — `use std::os::unix::ffi::OsStrExt;`
- `crates/vivarium-sys/src/worktree.rs:9` — `use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt, OpenOptionsExt};`
- `crates/vivarium-sys/src/worktree.rs:10` — `use std::os::unix::process::CommandExt;`

### unix_socket (30)

- `crates/vivarium-daemon/src/engine/tests.rs:1073` — `let (mut client, server) = UnixStream::pair().unwrap();`
- `crates/vivarium-daemon/src/rpc.rs:217` — `stream: UnixStream,`
- `crates/vivarium-daemon/src/rpc.rs:240` — `fn write_line(stream: &mut UnixStream, value: &impl Serialize) -> Result<()> {`
- `crates/vivarium-daemon/src/rpc.rs:520` — `fn refuse(mut stream: UnixStream) {`
- `crates/vivarium-daemon/src/rpc.rs:530` — `pub(crate) fn connection(stream: UnixStream, client: u64, scheduler: Scheduler) -> Result<()> {`
- `crates/vivarium-daemon/src/rpc.rs:547` — `fn serve_connection(stream: UnixStream, mut session: Session<'_>, accepted: Instant) -> Result<()> {`
- `crates/vivarium-daemon/src/rpc.rs:561` — `mut stream: UnixStream,`
- `crates/vivarium-daemon/src/rpc.rs:656` — `fn follow(stream: &mut UnixStream, scheduler: &Scheduler, mut after: i64) -> Result<()> {`
- `crates/vivarium-daemon/src/rpc.rs:673` — `fn peer_closed(stream: &UnixStream, timeout_ms: i32) -> io::Result<bool> {`
- `crates/vivarium-daemon/src/rpc.rs:690` — `fn attach(mut command: Command, tty: &Path, stream: &UnixStream) -> Result<i32> {`
- `crates/vivarium-daemon/src/rpc.rs:722` — `listener: UnixListener,`
- `crates/vivarium-daemon/src/rpc.rs:741` — `Ok(metadata) if metadata.file_type().is_socket() => match UnixStream::connect(path) {`
- `crates/vivarium-daemon/src/rpc.rs:753` — `listener: UnixListener::bind(path)?,`
- `crates/vivarium-daemon/src/rpc.rs:784` — `connections: impl Iterator<Item = io::Result<UnixStream>>,`
- `crates/vivarium-daemon/src/rpc.rs:820` — `stream: UnixStream,`
- `crates/vivarium-daemon/src/rpc.rs:874` — `fn same_user(stream: &UnixStream) -> bool {`
- `crates/vivarium-daemon/src/rpc.rs:881` — `// SAFETY: peer and length are initialized, writable, and sized for SO_PEERCRED.`
- `crates/vivarium-daemon/src/rpc.rs:896` — `stream: UnixStream,`
- `crates/vivarium-daemon/src/rpc.rs:912` — `UnixStream::connect(socket).context("cannot connect to the vivarium daemon")?;`
- `crates/vivarium-daemon/src/rpc.rs:917` — `pub fn for_health_check(stream: UnixStream, timeout: Duration) -> Result<Self> {`
- `crates/vivarium-daemon/src/rpc.rs:924` — `fn from_stream(stream: UnixStream) -> Result<Self> {`
- `crates/vivarium-daemon/src/rpc.rs:1075` — `let (client, server) = UnixStream::pair().unwrap();`
- `crates/vivarium-daemon/src/rpc.rs:1164` — `let (client, server) = UnixStream::pair().unwrap();`
- `crates/vivarium-daemon/src/rpc.rs:1181` — `let (client, server) = UnixStream::pair().unwrap();`
- `crates/vivarium-daemon/src/rpc.rs:1220` — `let (client, mut server) = UnixStream::pair().unwrap();`
- `crates/vivarium-cli/src/init/service.rs:307` — `pub(super) fn await_socket(path: &Path) -> Result<UnixStream> {`
- `crates/vivarium-cli/src/main.rs:443` — `let listener = UnixListener::bind(&socket).unwrap();`
- `crates/vivarium-cli/src/main.rs:467` — `let _wake = UnixStream::connect(&socket).unwrap();`
- `crates/vivarium-cli/src/main.rs:484` — `let listener = UnixListener::bind(&socket).unwrap();`
- `crates/vivarium-sys/src/tmux.rs:257` — `match UnixStream::connect(&path) {`

### pidfd_process (29)

- `crates/vivarium-daemon/src/engine/gating.rs:724` — `fn missing_memory_peak_preserves_wait4_peak_and_uses_cgroup_cpu() {`
- `crates/vivarium-daemon/src/engine/tests.rs:938` — `"sample":{"peak_bytes":12,"cpu_usec":3,"memory_source":"wait4","cpu_source":"wait4"}`
- `crates/vivarium-daemon/src/rpc.rs:679` — `// SAFETY: fd points to one initialized pollfd, valid for this call.`
- `crates/vivarium-daemon/src/store.rs:151` — `Self::Wait4 => "wait4",`
- `crates/vivarium-daemon/src/store.rs:160` — `"wait4" => Self::Wait4,`
- `crates/vivarium-cli/src/gate.rs:166` — `// SAFETY: wait4 writes status and usage only within the valid storage`
- `crates/vivarium-cli/src/gate.rs:184` — `// SAFETY: a successful wait4 initialized usage.`
- `crates/vivarium-cli/src/gate.rs:195` — `"memory_source": "wait4",`
- `crates/vivarium-cli/src/gate.rs:196` — `"cpu_source": "wait4",`
- `crates/vivarium-cli/src/gate.rs:220` — `// SAFETY: prctl only marks this process as a subreaper. getpgrp has no`
- `crates/vivarium-cli/src/gate.rs:232` — `// SAFETY: the negative PGID limits waitpid to our own children in`
- `crates/vivarium-cli/src/gate.rs:233` — `// that group, including orphans adopted via the subreaper flag.`
- `crates/vivarium-cli/src/init/save.rs:96` (doc) — `/// thread briefly shares this descriptor (and its flock) until it execs, because`
- `crates/vivarium-cli/src/init/save.rs:103` — `match at::flock(dir, FlockOperation::NonBlockingLockExclusive) {`
- `crates/vivarium-cli/src/init/save.rs:260` — `// Both callers hold the directory flock through installation and rollback.`
- `crates/vivarium-cli/src/init/save.rs:518` — `at::flock(&other_writer, FlockOperation::NonBlockingLockExclusive),`
- `crates/vivarium-sys/src/cgroup.rs:298` — `command.pre_exec(move || {`
- `crates/vivarium-sys/src/lib.rs:410` — `// SAFETY: flock operates on the open descriptor; closing it releases the lock.`
- `crates/vivarium-sys/src/lib.rs:591` — `fn flock_acquisition_is_bounded() {`
- `crates/vivarium-sys/src/ownership.rs:375` — `if let Some(fd) = open_pidfd(member)? {`
- `crates/vivarium-sys/src/ownership.rs:376` — `// SAFETY: fd is a live pidfd, null siginfo requests the default kernel payload.`
- `crates/vivarium-sys/src/ownership.rs:399` — `pub(crate) fn open_pidfd(member: &Evidence) -> Result<Option<OwnedFd>, PlatformError> {`
- `crates/vivarium-sys/src/ownership.rs:411` — `// SAFETY: a successful pidfd_open returned a new file descriptor.`
- `crates/vivarium-sys/src/platform.rs:1069` — `if let Some(_fd) = ownership::open_pidfd(member)? {`
- `crates/vivarium-sys/src/tmux.rs:312` (doc) — `/// binary main when present. The pane stays a subreaper for its whole lifetime.`
- `crates/vivarium-sys/src/tmux.rs:436` — `command.pre_exec(move || join_main(&file));`
- `crates/vivarium-sys/src/tmux.rs:443` — `// SAFETY: the prctl option only changes the calling process. The handler`
- `crates/vivarium-sys/src/worktree.rs:365` — `command.pre_exec(move || {`
- `crates/vivarium-sys/src/worktree.rs:1298` — `// The checkpoint flock must be held while checking the marker and lock.`

### external_program (33)

- `crates/vivarium-daemon/src/docker.rs:158` [program] — `let mut command = Command::new(program);`
- `crates/vivarium-daemon/src/docker.rs:297` [program] — `let mut probe = Command::new(program);`
- `crates/vivarium-daemon/src/engine/tests.rs:440` ["true"] — `Command::new("true")`
- `crates/vivarium-daemon/src/engine/tests.rs:1844` ["git"] — `assert!(Command::new("git")`
- `crates/vivarium-daemon/src/engine/tests.rs:2021` ["git"] — `assert!(Command::new("git")`
- `crates/vivarium-daemon/src/engine/tests.rs:3115` ["git"] — `assert!(Command::new("git")`
- `crates/vivarium-daemon/src/engine/tests.rs:3599` ["git"] — `assert!(Command::new("git")`
- `crates/vivarium-daemon/src/engine/work.rs:1783` ["git"] — `Command::new("git")`
- `crates/vivarium-daemon/src/engine.rs:1374` ["git"] — `Command::new("git")`
- `crates/vivarium-daemon/src/integration.rs:485` ["mkfifo"] — `assert!(std::process::Command::new("mkfifo")`
- `crates/vivarium-daemon/src/store.rs:1404` ["git"] — `let output = Command::new("git")`
- `crates/vivarium-daemon/src/store.rs:1568` ["git"] — `Command::new("git")`
- `crates/vivarium-cli/src/config_cmd.rs:58` ["git"] — `Command::new("git").args(["rev-parse", "--show-toplevel"]),`
- `crates/vivarium-cli/src/config_cmd.rs:201` [program] — `let status = Command::new(program)`
- `crates/vivarium-cli/src/init/service.rs:40` ["systemctl"] — `Command::new("systemctl")`
- `crates/vivarium-cli/src/linux.rs:112` ["tmux"] — `let mut command = Command::new("tmux");`
- `crates/vivarium-cli/src/linux.rs:184` ["tmux"] — `run_bounded(Command::new("tmux").arg("-V"), tmux_timeout).is_ok_and(|o| o.status.success());`
- `crates/vivarium-cli/src/linux.rs:185` ["git"] — `let git = run_bounded(Command::new("git").arg("--version"), git_timeout)`
- `crates/vivarium-cli/src/linux.rs:190` ["git"] — `Command::new("git").args(["rev-parse", "--is-inside-work-tree"]),`
- `crates/vivarium-sys/src/doctor.rs:46` ["systemctl"] — `Command::new("systemctl").args(["--user", "is-system-running"]),`
- `crates/vivarium-sys/src/doctor.rs:58` ["systemctl"] — `Command::new("systemctl").args(["--user", "show", "-p", "ControlGroup", "--value"]),`
- `crates/vivarium-sys/src/lib.rs:479` ["sh"] — `Command::new("sh")`
- `crates/vivarium-sys/src/lib.rs:506` ["sleep"] — `let mut child = Command::new("sleep").arg("30").spawn().unwrap();`
- `crates/vivarium-sys/src/lib.rs:519` ["cat"] — `let mut child = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();`
- `crates/vivarium-sys/src/lib.rs:555` ["sh"] — `Command::new("sh")`
- `crates/vivarium-sys/src/lib.rs:570` ["sh"] — `Command::new("sh")`
- `crates/vivarium-sys/src/lib.rs:612` ["sh"] — `Command::new("sh").args(["-c", &command]),`
- `crates/vivarium-sys/src/lib.rs:624` ["cat"] — `checked_input(&mut Command::new("cat"), Duration::from_secs(2), &input).unwrap();`
- `crates/vivarium-sys/src/platform.rs:825` ["systemctl"] — `Command::new("systemctl").args(["--user", "show", "-p", "ControlGroup,Delegate", &unit]),`
- `crates/vivarium-sys/src/tmux.rs:52` ["tmux"] — `let mut cmd = Command::new("tmux");`
- `crates/vivarium-sys/src/tmux.rs:80` ["systemd-run"] — `let mut cmd = Command::new("systemd-run");`
- `crates/vivarium-sys/src/tmux.rs:413` [program] — `let mut command = Command::new(program);`
- `crates/vivarium-sys/src/worktree.rs:1469` ["git"] — `let mut cmd = Command::new("git");`

### systemd_tmux_git_docker (218)

- `crates/vivarium-core/src/admission.rs:1303` — `admission.set_external_reservation("docker".into(), 2048 * MB);`
- `crates/vivarium-core/src/admission.rs:1310` — `assert_eq!(decision.memory.external["docker"], 2048 * MB);`
- `crates/vivarium-core/src/admission.rs:1311` — `assert!(admission.release_external("docker"));`
- `crates/vivarium-core/src/config.rs:260` — `pub docker: DockerConfig,`
- `crates/vivarium-core/src/config.rs:280` — `patterns: strings(&["docker build *", "docker run *", "docker compose *"]),`
- `crates/vivarium-core/src/config.rs:518` — `let docker = &mut self.external.docker;`
- `crates/vivarium-core/src/config.rs:521` — `.and_then(|external| external.get("docker"))`
- `crates/vivarium-core/src/config.rs:522` — `.and_then(|docker| docker.get("match"))`
- `crates/vivarium-core/src/config.rs:525` — `union_patterns(&mut docker.patterns, overlay.external.docker.patterns);`
- `crates/vivarium-core/src/config.rs:527` — `docker.reserve_mb = docker.reserve_mb.max(overlay.external.docker.reserve_mb);`
- `crates/vivarium-core/src/config.rs:685` — `self.external.docker.reserve_mb <= u64::MAX / MB,`
- `crates/vivarium-core/src/config.rs:686` — `"external.docker.reserve_mb",`
- `crates/vivarium-core/src/config.rs:777` — `| ["external", "docker"] => {`
- `crates/vivarium-core/src/config.rs:801` — `| ["external", "docker", "match" | "reserve_mb"]`
- `crates/vivarium-core/src/config.rs:1126` — `external.docker.match = ["docker run *", "docker build *"]`
- `crates/vivarium-core/src/config.rs:1130` — `external.docker.match = ["docker build *", "podman run *", "podman run *"]`
- `crates/vivarium-core/src/config.rs:1138` — `config.external.docker.patterns,`
- `crates/vivarium-core/src/config.rs:1139` — `["docker run *", "docker build *", "podman run *"]`
- `crates/vivarium-core/src/config.rs:1142` — `let empty = "gate.build.match = []\nexternal.docker.match = []";`
- `crates/vivarium-core/src/config.rs:1149` — `config.external.docker.patterns,`
- `crates/vivarium-core/src/config.rs:1150` — `Config::default().external.docker.patterns`
- `crates/vivarium-core/src/config.rs:1158` — `external.docker.reserve_mb = 3000`
- `crates/vivarium-core/src/config.rs:1164` — `for (wait, docker, memory, cpu, expected, source) in [`
- `crates/vivarium-core/src/config.rs:1191` — `"gate.build.max_wait_s = {wait}\nexternal.docker.reserve_mb = {docker}\n[agents.custom]\nmemory_max_mb = {memory}\ncpu_m`
- `crates/vivarium-core/src/config.rs:1198` — `config.external.docker.reserve_mb,`
- `crates/vivarium-core/src/config.rs:1335` — `let docker = &config.external.docker;`
- `crates/vivarium-core/src/config.rs:1337` — `docker.reservation_bytes(&strings(&["docker", "compose", "up"])),`
- `crates/vivarium-core/src/config.rs:1340` — `assert_eq!(docker.reservation_bytes(&strings(&["docker", "ps"])), None);`
- `crates/vivarium-core/src/lib.rs:25` (doc) — `/// Short stable agent id, e.g. "a3f2". Shown to users; never a PID or tmux session name.`
- `crates/vivarium-core/src/lib.rs:215` (doc) — `/// tmux metadata, /proc). Anything that fails it is measured only, never controlled.`
- `crates/vivarium-core/src/lib.rs:274` (doc) — `/// Legs (b) tmux metadata and (c) /proc are checked against it by `vivarium-sys`.`
- `crates/vivarium-core/src/lib.rs:278` (doc) — `/// Random per-agent secret stored in the tmux session environment.`
- `crates/vivarium-daemon/src/docker.rs:21` — `const DOCKER: &str = "docker";`
- `crates/vivarium-daemon/src/docker.rs:62` — `// Pin the selected context so a later `docker context use` cannot`
- `crates/vivarium-daemon/src/docker.rs:108` — `.or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".docker")))`
- `crates/vivarium-daemon/src/docker.rs:148` — `"{{json .Endpoints.docker.Host}}",`
- `crates/vivarium-daemon/src/docker.rs:169` — `None | Some("unix://") => Some(Path::new("/var/run/docker.sock")),`
- `crates/vivarium-daemon/src/docker.rs:435` — `if Path::new(program).file_name()? != "docker" {`
- `crates/vivarium-daemon/src/docker.rs:681` — `r#"[{{json .ID}},{{json (.Label "vivarium.gate")}},{{json (.Label "com.docker.compose.project")}},{{json .Names}},{{json`
- `crates/vivarium-daemon/src/docker.rs:723` — `let docker = Path::new(DOCKER);`
- `crates/vivarium-daemon/src/docker.rs:724` — `let mut events = endpoint.probe(docker);`
- `crates/vivarium-daemon/src/docker.rs:748` — `let mut containers = scan(endpoint.probe(docker))?;`
- `crates/vivarium-daemon/src/docker.rs:766` — `let mut stats = endpoint.probe(docker);`
- `crates/vivarium-daemon/src/docker.rs:854` — `root.join("system.slice").join(format!("docker-{id}.scope")),`
- `crates/vivarium-daemon/src/docker.rs:855` — `root.join("docker").join(id),`
- `crates/vivarium-daemon/src/docker.rs:867` — `// `docker rm`), so presence alone is not evidence that it still runs`
- `crates/vivarium-daemon/src/docker.rs:1052` — `let key = format!("docker:pending:{}", u128::from_le_bytes(random));`
- `crates/vivarium-daemon/src/docker.rs:1120` — `.name("vivarium-docker".into())`
- `crates/vivarium-daemon/src/docker.rs:1282` — `let plain = format!("docker:{}", item.id);`
- `crates/vivarium-daemon/src/docker.rs:1283` — `let scoped = format!("docker:{}:{}", endpoint.diagnostic_id(), item.id);`
- `crates/vivarium-daemon/src/docker.rs:1319` — `"docker:{}:{attempt}:{}",`
- `crates/vivarium-daemon/src/docker.rs:1411` — `// an empty directory can outlive `docker rm``
- `crates/vivarium-daemon/src/docker.rs:1618` — `"docker:container".into(),`
- `crates/vivarium-daemon/src/docker.rs:1676` — `assert_eq!(memory.external["docker:container"], 150);`
- `crates/vivarium-daemon/src/docker.rs:1684` — `"/usr/bin/docker",`
- `crates/vivarium-daemon/src/docker.rs:1738` — `let id = format!("docker:{}", container.id);`
- `crates/vivarium-daemon/src/docker.rs:1845` — `let id = format!("docker:{}", "a".repeat(64));`
- `crates/vivarium-daemon/src/docker.rs:1875` — `let socket = directory.path().join("docker.sock");`
- `crates/vivarium-daemon/src/docker.rs:1889` — `let config = directory.path().join("docker-config");`
- `crates/vivarium-daemon/src/docker.rs:1891` — `let docker = directory.path().join("docker");`
- `crates/vivarium-daemon/src/docker.rs:1893` — `&docker,`
- `crates/vivarium-daemon/src/docker.rs:1903` — `[ "$4" = '{{json .Endpoints.docker.Host}}' ]`
- `crates/vivarium-daemon/src/docker.rs:1918` — `fs::set_permissions(&docker, fs::Permissions::from_mode(0o700)).unwrap();`
- `crates/vivarium-daemon/src/docker.rs:1946` — `assert_eq!(unresolved.context_socket(&docker), None);`
- `crates/vivarium-daemon/src/docker.rs:1950` — `assert_eq!(remote.context_socket(&docker), None);`
- `crates/vivarium-daemon/src/docker.rs:1954` — `assert_eq!(endpoint.context_socket(&docker), Some(socket.clone()));`
- `crates/vivarium-daemon/src/docker.rs:1961` — `let id = format!("docker:{}", "a".repeat(64));`
- `crates/vivarium-daemon/src/docker.rs:1982` — `endpoint.context_socket(&docker),`
- `crates/vivarium-daemon/src/docker.rs:2001` — `"docker:{}:{}",`
- `crates/vivarium-daemon/src/docker.rs:2016` — `via_current.context_socket(&docker),`
- `crates/vivarium-daemon/src/docker.rs:2055` — `let id = format!("docker:{}", "a".repeat(64));`
- `crates/vivarium-daemon/src/docker.rs:2140` — `let plain = format!("docker:{container_id}");`
- `crates/vivarium-daemon/src/docker.rs:2150` — `let scoped = format!("docker:{}:{container_id}", candidate.diagnostic_id());`
- `crates/vivarium-daemon/src/docker.rs:2159` — `let scoped = format!("docker:{}:{container_id}", context.diagnostic_id());`
- `crates/vivarium-daemon/src/docker.rs:2287` — `let id = format!("docker:{}", "a".repeat(64));`
- `crates/vivarium-daemon/src/docker.rs:2293` — `.join(format!("docker-{}.scope", "a".repeat(64)));`
- `crates/vivarium-daemon/src/docker.rs:2334` — `let socket_a = real_dir.join("docker.sock");`
- `crates/vivarium-daemon/src/docker.rs:2353` — `let id = format!("docker:{}", "a".repeat(64));`
- `crates/vivarium-daemon/src/docker.rs:2433` — `let socket_a = directory.path().join("docker.sock");`
- `crates/vivarium-daemon/src/docker.rs:2447` — `let plain = format!("docker:{cid}");`
- `crates/vivarium-daemon/src/docker.rs:2455` — `let scoped = format!("docker:{}:{cid}", candidate.diagnostic_id());`
- `crates/vivarium-daemon/src/docker.rs:2461` — `let scoped = format!("docker:{}:{cid}", context.diagnostic_id());`
- `crates/vivarium-daemon/src/docker.rs:2517` — `let plain = format!("docker:{cid}");`
- `crates/vivarium-daemon/src/docker.rs:2518` — `let scoped = format!("docker:{}:{cid}", context_c.diagnostic_id());`
- `crates/vivarium-daemon/src/docker.rs:2608` — `let group = tracker.cgroup_root.join("docker").join(&id);`
- `crates/vivarium-daemon/src/docker.rs:2611` — `let local_key = format!("docker:{id}");`
- `crates/vivarium-daemon/src/docker.rs:2612` — `let remote_key = format!("docker:{}:{id}", remote.diagnostic_id());`
- `crates/vivarium-daemon/src/docker.rs:2709` — `let id = format!("docker:{}", container.id);`
- `crates/vivarium-daemon/src/docker.rs:2713` — `.join(format!("docker-{}.scope", container.id));`
- `crates/vivarium-daemon/src/docker.rs:2769` — `let moved = tracker.cgroup_root.join("docker").join("a".repeat(64));`
- `crates/vivarium-daemon/src/docker.rs:2884` — `let remote_id = format!("docker:{}", remote.id);`
- `crates/vivarium-daemon/src/docker.rs:2885` — `let local_id = format!("docker:{}", local.id);`
- `crates/vivarium-daemon/src/docker.rs:2886` — `let docker_root = tracker.cgroup_root.join("docker");`
- `crates/vivarium-daemon/src/docker.rs:3014` — `(format!("docker:{}", first.id), 59),`
- `crates/vivarium-daemon/src/docker.rs:3015` — `(format!("docker:{}", second.id), 59),`
- `crates/vivarium-daemon/src/docker.rs:3071` — `let id = format!("docker:{cid}");`
- `crates/vivarium-daemon/src/docker.rs:3075` — `.join(format!("docker-{cid}.scope"));`
- `crates/vivarium-daemon/src/docker.rs:3176` — `let id = format!("docker:{cid}");`
- `crates/vivarium-daemon/src/docker.rs:3180` — `.join(format!("docker-{cid}.scope"));`
- `crates/vivarium-daemon/src/docker.rs:3280` — `.join(format!("docker-{cid}.scope"));`
- `crates/vivarium-daemon/src/docker.rs:3312` — `let id = format!("docker:{cid}");`
- `crates/vivarium-daemon/src/docker.rs:3393` — `// (`populated 0`, as after `docker rm`): it is no evidence of a`
- `crates/vivarium-daemon/src/docker.rs:3440` — `let real = bad_dir.join("docker.sock");`
- `crates/vivarium-daemon/src/engine/gating.rs:4` — `use crate::docker::{Discovery, Injection, ProcessIdentity};`
- `crates/vivarium-daemon/src/engine/gating.rs:14` — `docker: Option<Discovery>,`
- `crates/vivarium-daemon/src/engine/gating.rs:155` — `.docker`
- `crates/vivarium-daemon/src/engine/gating.rs:184` — `.docker`
- `crates/vivarium-daemon/src/engine/gating.rs:360` — `.docker`
- `crates/vivarium-daemon/src/engine/gating.rs:396` — `self.docker.handoff(&mut self.admission, key);`
- `crates/vivarium-daemon/src/engine/gating.rs:490` — `.docker`
- `crates/vivarium-daemon/src/engine/gating.rs:670` — `self.docker.handoff(&mut self.admission, key);`
- `crates/vivarium-daemon/src/engine/tests.rs:1006` — `let argv = ["docker", "run", "-d", "fixture"].map(str::to_string);`
- `crates/vivarium-daemon/src/engine/tests.rs:1007` — `let crate::docker::DiscoveryResult::Ready(discovery) =`
- `crates/vivarium-daemon/src/engine/tests.rs:1008` — `crate::docker::Discovery::from_command(Path::new("docker"), &argv, dir.path())`
- `crates/vivarium-daemon/src/engine/tests.rs:1017` — `"class":"build","argv":argv,"cwd":dir.path(),"docker":discovery`
- `crates/vivarium-daemon/src/engine.rs:283` — `docker: crate::docker::Tracker,`
- `crates/vivarium-daemon/src/engine.rs:466` — `let docker = crate::docker::Tracker::recover(&mut store, &mut admission)?;`
- `crates/vivarium-daemon/src/engine.rs:489` — `tools_available: [executable("tmux".as_ref()), executable("git".as_ref())],`
- `crates/vivarium-daemon/src/engine.rs:495` — `docker,`
- `crates/vivarium-daemon/src/engine.rs:687` — `"docker_unreachable": self.docker.unreachable_endpoints(),`
- `crates/vivarium-daemon/src/engine.rs:691` — `"tmux": self.tools_available[0],`
- `crates/vivarium-daemon/src/integration.rs:140` — `Ok(config.gate.build.matches(argv) || config.external.docker.reservation_bytes(argv).is_some())`
- `crates/vivarium-daemon/src/integration.rs:174` — `.chain(&config.external.docker.patterns)`
- `crates/vivarium-daemon/src/lib.rs:4` — `pub mod docker;`
- `crates/vivarium-daemon/src/store.rs:17` — `use crate::docker::Reservation;`
- `crates/vivarium-daemon/src/store.rs:173` — `pub command: Option<crate::docker::ProcessIdentity>,`
- `crates/vivarium-cli/src/gate.rs:14` — `use vivarium_daemon::docker::{Discovery, DiscoveryResult, Injection};`
- `crates/vivarium-cli/src/gate.rs:52` — `let (docker, docker_untrackable) = match Discovery::from_command(&program, &argv, &cwd) {`
- `crates/vivarium-cli/src/gate.rs:63` — `"docker":docker,`
- `crates/vivarium-cli/src/gate.rs:133` — `if let Some(docker) = docker.filter(|_| docker_tracked) {`
- `crates/vivarium-cli/src/gate.rs:134` — `docker.pin_context(&mut child);`
- `crates/vivarium-cli/src/init/service.rs:16` — `"Start the daemon manually with `vivarium daemon` in a terminal or tmux.\n\`
- `crates/vivarium-cli/src/init/service.rs:38` — `fn systemctl(&self, args: &[&str], timeout: Duration) -> Result<Output> {`
- `crates/vivarium-cli/src/init/service.rs:76` — `.systemctl(&["is-system-running"], PROBE_TIMEOUT)`
- `crates/vivarium-cli/src/init/service.rs:86` — `let output = self.systemctl(`
- `crates/vivarium-cli/src/init/service.rs:128` — `let output = self.systemctl(args, self.timeout)?;`
- `crates/vivarium-cli/src/init/service.rs:138` — `"systemctl --user {verb} failed ({}): {}",`
- `crates/vivarium-cli/src/init/ui.rs:389` — `"{} · WSL {}\n{memory}\n{} available CPU cores\nCgroup v2 {}\nDelegated (memory/pids/cpu/io) {}/{}/{}/{}\nPSI {}\nmemory`
- `crates/vivarium-cli/src/init/ui.rs:393` — `available(system.doctor.git), available(system.doctor.tmux),`
- `crates/vivarium-cli/src/init/ui.rs:747` — `// During a bounded systemctl call, the terminal queues keypresses in raw mode.`
- `crates/vivarium-cli/src/init/ui.rs:797` — `tmux: false,`
- `crates/vivarium-cli/src/linux.rs:140` — `pub tmux: bool,`
- `crates/vivarium-cli/src/linux.rs:183` — `let tmux =`
- `crates/vivarium-cli/src/linux.rs:216` — `tmux,`
- `crates/vivarium-cli/src/linux.rs:305` — `writeln!(f, "tmux                    {}", tool(self.tmux))?;`
- `crates/vivarium-cli/src/linux.rs:354` — `tmux: false,`
- `crates/vivarium-cli/src/linux.rs:369` — `"tmux                    unavailable\n",`
- `crates/vivarium-sys/src/cgroup.rs:200` — `"delegated pids controller for the tmux manager",`
- `crates/vivarium-sys/src/cgroup.rs:219` — `// PID limit. Once alone, the tmux server cannot fork additional panes,`
- `crates/vivarium-sys/src/cgroup.rs:248` — `// The tmux server in the sibling manager cgroup retains the evidence.`
- `crates/vivarium-sys/src/cgroup.rs:258` — `return Err(other("expected only the tmux server in the manager cgroup"));`
- `crates/vivarium-sys/src/lib.rs:7` — `pub mod tmux;`
- `crates/vivarium-sys/src/lib.rs:11` — `pub use tmux::pane_entrypoint;`
- `crates/vivarium-sys/src/ownership.rs:13` — `use crate::{cgroup, io_error, other, read_json, tmux};`
- `crates/vivarium-sys/src/ownership.rs:83` — `let pane = tmux::pane(dir, &record.tmux_session)?;`
- `crates/vivarium-sys/src/ownership.rs:85` — `|| pane.name != tmux::session(&record.agent)`
- `crates/vivarium-sys/src/ownership.rs:92` — `return Err(other("tmux session metadata changed"));`
- `crates/vivarium-sys/src/ownership.rs:95` — `procfs::evidence(slot.server_pid)?.ok_or_else(|| other("tmux server disappeared"))?;`
- `crates/vivarium-sys/src/ownership.rs:97` — `return Err(other("tmux server PID identity changed"));`
- `crates/vivarium-sys/src/ownership.rs:128` — `|| Path::new(&record.tmux_socket) != tmux::socket(dir)`
- `crates/vivarium-sys/src/ownership.rs:136` — `let unit = tmux::unit(&record.agent);`
- `crates/vivarium-sys/src/ownership.rs:291` — `if dir.join(tmux::EXITED).exists() || slot.scope.is_some() || never_started(dir)? {`
- `crates/vivarium-sys/src/ownership.rs:300` — `let started = dir.join(tmux::STARTED);`
- `crates/vivarium-sys/src/ownership.rs:306` — `for marker in [tmux::GO, tmux::SPAWN_FAILED] {`
- `crates/vivarium-sys/src/ownership.rs:308` — `Ok(metadata) if marker == tmux::SPAWN_FAILED && metadata.is_file() => return Ok(true),`
- `crates/vivarium-sys/src/ownership.rs:310` — `Err(e) if e.kind() == io::ErrorKind::NotFound && marker == tmux::GO => return Ok(true),`
- `crates/vivarium-sys/src/ownership.rs:324` — `matching_processes(tmux::OWNER_ENV, token, exact)`
- `crates/vivarium-sys/src/ownership.rs:328` — `Ok(matching_processes(tmux::PREPARING_ENV, prefix, false)?`
- `crates/vivarium-sys/src/ownership.rs:365` — `let agent = lookup(tmux::AGENT_ENV).unwrap_or("");`
- `crates/vivarium-sys/src/ownership.rs:427` — `let started = read_json::<tmux::Started>(&dir.join(tmux::STARTED))?;`
- `crates/vivarium-sys/src/platform.rs:21` — `atomic_write, cgroup, checked, doctor, io_error, lock, other, private_dir, random_hex, tmux,`
- `crates/vivarium-sys/src/platform.rs:89` (doc) — `/// against the runtime launch evidence, tmux and procfs on every operation.`
- `crates/vivarium-sys/src/platform.rs:148` — `.join(tmux::unit(&record.agent))`
- `crates/vivarium-sys/src/platform.rs:166` — `if Path::new(&record.tmux_socket) != tmux::socket(dir)`
- `crates/vivarium-sys/src/platform.rs:212` — `fs::read_to_string(dir.join(tmux::EXITED))`
- `crates/vivarium-sys/src/platform.rs:267` — `.join(tmux::GO)`
- `crates/vivarium-sys/src/platform.rs:283` — `tmux::set_path(&dir, &slot.record.tmux_session, &path)?;`
- `crates/vivarium-sys/src/platform.rs:291` — `let launch = tmux::Launch {`
- `crates/vivarium-sys/src/platform.rs:319` — `if let Err(err) = write_json(&dir.join(tmux::GO), &launch) {`
- `crates/vivarium-sys/src/platform.rs:325` — `if dir.join(tmux::STARTED).is_file() {`
- `crates/vivarium-sys/src/platform.rs:328` — `if let Ok(error) = fs::read_to_string(dir.join(tmux::BOOTSTRAP_ERROR)) {`
- `crates/vivarium-sys/src/platform.rs:357` — `if tmux::pane(dir, &slot.record.tmux_session).is_ok_and(|pane| {`
- `crates/vivarium-sys/src/platform.rs:366` — `tmux::kill_new_server(dir);`
- `crates/vivarium-sys/src/platform.rs:449` — `let output = tmux::capture(&dir, &slot.pane_id, lines.max(1))?;`
- `crates/vivarium-sys/src/platform.rs:565` — `for name in [ownership::METADATA, tmux::GO, tmux::STARTED, tmux::EXITED] {`
- `crates/vivarium-sys/src/platform.rs:571` — `let socket = tmux::socket(dir);`
- `crates/vivarium-sys/src/platform.rs:582` — `if !tmux::clear_dead_socket(dir)?`
- `crates/vivarium-sys/src/platform.rs:608` — `let socket = tmux::socket(dir);`
- `crates/vivarium-sys/src/platform.rs:611` — `"tmux socket path is too long: {}",`
- `crates/vivarium-sys/src/platform.rs:617` — `.ok_or_else(|| other("tmux socket path must be UTF-8"))?;`
- `crates/vivarium-sys/src/platform.rs:624` — `tmux::kill_new_server(dir);`
- `crates/vivarium-sys/src/platform.rs:639` — `let session = tmux::create(dir, &self.executable, agent, &token, scoped)?;`
- `crates/vivarium-sys/src/platform.rs:640` — `let pane = tmux::pane(dir, &session)?;`
- `crates/vivarium-sys/src/platform.rs:642` — `.ok_or_else(|| other("tmux pane exited during setup"))?;`
- `crates/vivarium-sys/src/platform.rs:644` — `.ok_or_else(|| other("tmux server exited during setup"))?;`
- `crates/vivarium-sys/src/platform.rs:652` — `"pane did not start in the dedicated tmux server's cgroup",`
- `crates/vivarium-sys/src/platform.rs:671` — `.ok_or_else(|| other("tmux pane exited during placement"))?;`
- `crates/vivarium-sys/src/platform.rs:698` — `tmux::configure_session(dir, &slot.record.tmux_session)?;`
- `crates/vivarium-sys/src/platform.rs:700` — `tmux::retain_failed_pane(dir, &slot.record.tmux_session)?;`
- `crates/vivarium-sys/src/platform.rs:708` — `Ok(self.state.join(tmux::session(agent)))`
- `crates/vivarium-sys/src/platform.rs:808` — `let unit = tmux::unit(agent);`
- `crates/vivarium-sys/src/platform.rs:899` — `crate::read_json::<tmux::ExitMemory>(&dir.join(tmux::EXIT_MEMORY)).ok()?;`
- `crates/vivarium-sys/src/platform.rs:1254` — `&& !dir.join(tmux::EXITED).is_file()`
- `crates/vivarium-sys/src/platform.rs:1266` — `if !server_alive && tmux::clear_dead_socket(dir)? && scope_gone {`
- `crates/vivarium-sys/src/platform.rs:1271` — `"the exited agent's tmux server or scope is still active",`
- `crates/vivarium-sys/src/platform.rs:1283` — `if dir.join(tmux::EXITED).is_file() || slot.boot_id != ownership::boot_id()? {`
- `crates/vivarium-sys/src/platform.rs:1296` — `if !dir.join(tmux::EXIT_MEMORY).is_file() {`
- `crates/vivarium-sys/src/platform.rs:1297` — `tmux::record_exit_memory(dir, &scope.group, scope.inode)?;`
- `crates/vivarium-sys/src/tmux.rs:1` (doc) — `//! Dedicated per-agent tmux servers and the pane supervisor entrypoint.`
- `crates/vivarium-sys/src/tmux.rs:37` — `dir.join(format!("tmux-{}", crate::uid())).join(SOCKET_NAME)`
- `crates/vivarium-sys/src/tmux.rs:98` — `.arg("tmux")`
- `crates/vivarium-sys/src/tmux.rs:135` — `return Err(other("tmux did not return a session ID"));`
- `crates/vivarium-sys/src/tmux.rs:141` — `// systemd-run expands command arguments. Double literal dollar signs,`
- `crates/vivarium-sys/src/tmux.rs:175` — `return Err(other("expected a single tmux pane"));`
- `crates/vivarium-sys/src/tmux.rs:181` — `.ok_or_else(|| other("invalid tmux PID"))`
- `crates/vivarium-sys/src/tmux.rs:184` — `return Err(other("tmux pane identity mismatch"));`
- `crates/vivarium-sys/src/tmux.rs:194` — `.ok_or_else(|| other("tmux session environment mismatch"))`
- `crates/vivarium-sys/src/tmux.rs:251` — `return Err(other(format!("expected tmux socket at {}", path.display())));`

### signals (11)

- `crates/vivarium-core/src/lib.rs:252` (doc) — `/// graceful -> grace -> SIGTERM -> recheck -> cgroup.kill -> recheck.`
- `crates/vivarium-daemon/src/docker.rs:555` — `let _ = child.kill();`
- `crates/vivarium-daemon/src/rpc.rs:714` — `let _ = child.kill();`
- `crates/vivarium-cli/src/init/mod.rs:85` — `use signal_hook::{`
- `crates/vivarium-cli/src/init/mod.rs:86` — `consts::{SIGINT, SIGTERM},`
- `crates/vivarium-cli/src/init/mod.rs:96` — `flag::register(SIGINT, Arc::clone(&cancelled))?;`
- `crates/vivarium-cli/src/init/mod.rs:97` — `flag::register(SIGTERM, Arc::clone(&cancelled))?;`
- `crates/vivarium-sys/src/lib.rs:325` — `let _ = child.kill();`
- `crates/vivarium-sys/src/lib.rs:510` — `child.kill().unwrap();`
- `crates/vivarium-sys/src/platform.rs:1153` — `// is no workload main member to SIGINT, and the pane root is`
- `crates/vivarium-sys/src/platform.rs:1229` — `// Frozen children cannot handle SIGINT/SIGTERM. Thaw them so the graceful`

### abs_paths_env (12)

- `crates/vivarium-daemon/src/engine/tests.rs:1535` — `json!({"id":id,"tty":"/dev/pts/1","term":"xterm"}),`
- `crates/vivarium-daemon/src/engine.rs:1298` — `let valid_terminal = tty.parent() == Some(Path::new("/dev/pts"))`
- `crates/vivarium-daemon/src/integration.rs:29` — `let runtime = std::env::var_os("XDG_RUNTIME_DIR")`
- `crates/vivarium-daemon/src/integration.rs:31` — `.context("XDG_RUNTIME_DIR is not set")?;`
- `crates/vivarium-daemon/src/integration.rs:32` — `let state = std::env::var_os("XDG_STATE_HOME")`
- `crates/vivarium-daemon/src/integration.rs:35` — `std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from);`
- `crates/vivarium-cli/src/init/save.rs:37` — `let path = match std::env::var_os("XDG_CONFIG_HOME") {`
- `crates/vivarium-cli/src/init/service.rs:29` — `runtime: std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),`
- `crates/vivarium-sys/src/tmux.rs:26` — `const NO_SESSION_BUS: &str = "unix:path=/dev/null/vivarium-session-bus";`
- `crates/vivarium-sys/src/tmux.rs:41` — `["-L", SOCKET_NAME, "-f", "/dev/null"]`
- `crates/vivarium-sys/src/worktree.rs:82` — `add.args(["-c", "core.hooksPath=/dev/null", "worktree", "add"]);`
- `crates/vivarium-sys/src/worktree.rs:1828` — `"/tmp/foo",`
