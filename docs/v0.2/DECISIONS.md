# Vivarium v0.2 결정 기록

번호는 v0.1 내부 결정 로그(D1~D41)에 이어 붙인다. v0.1 결정 중 v0.2에서도 유효한 것은 맨 아래에 요약했다.

상태 표기: **제안** = 설계 검토 대기, **확정** = 사용자 승인, **기각** = 검토했으나 택하지 않음.

## v0.2 결정

| ID | 상태 | 결정 | 근거 | 기각한 대안 |
|---|---|---|---|---|
| D42 | 제안 | 기존 v0.2 명세(O), 설계 문서 v0.2 항목(DD), v0.1 이관(K), 추가 명세(N)를 [MASTER_SPEC](MASTER_SPEC_V0.2.md) 하나로 합친다. 어떤 요구도 지우지 않고, 충돌은 C1~C13으로 기록한다 | N-0 지시 | 추가 명세로 기존 명세를 대체 (N-0이 금지) |
| D43 | 제안 | 실행 모드 = Terminal · Stdio · Pty, enum 디스패치. 상태 기계·회계·강제·이벤트·복구는 모드를 보지 않는다 | 모드가 닫힌 집합이고 공유 로직이 대부분 (O-5) | trait 객체 백엔드(공유 로직이 백엔드마다 새어 나갈 위험), 모드별 별도 엔진(스케줄링 중복) |
| D44 | **확정 (2026-12-09, 개정)** | 실행을 Placement(Standalone · Nested · Adopt) × Launch(Terminal · InPlaceExec · DaemonSpawn · None) × I/O로 추상화한다. 전략은 하네스 이름이 아니라 **하네스 capability + 실행 시점 cgroup 검사**로 고른다. 호출자가 위임 cgroup의 유일한 payload면 Nested(그 안의 하위 cgroup), 위임이 아니고 상한 있는 조상이 없으면 Standalone, 그 밖은 진단과 함께 거절. 하네스 scope에서 프로세스를 빼내지 않는다 (ARCHITECTURE §2) | 조사(§근거 R3): T3 Code는 provider마다 `Delegate=yes` scope와 `MemoryMax`가 걸린 slice를 이미 만든다 → 처음 안(데몬이 별도 Vivarium scope에서 생성 + fd 전달)은 하네스 한도와 `cgroup.kill` 정리를 벗어난다. 조사(R3·R4): 두 하네스 모두 provider PID를 추적 → 같은 PID로 exec 필요. 사용자 승인 시 추가 지시: 범용 계층 관리, capability 기반 선택, 우회·중복 집계 방지, 위임 검증, 책임 구분, 하네스 재시작 정리, 거절 진단, adopt 재검증, 계층형 텔레메트리 | 처음 안 D44(모든 워크로드를 데몬이 Vivarium scope에서 생성): 하네스 한도 우회. T3 전용 분기: 새 하네스마다 코드 추가. 하네스 scope에서 Vivarium scope로 이동: 단일 writer 위반, 한도 우회 |
| D45 | 확정 (D44에 포함) | Tty I/O: InPlaceExec는 호출자의 PTY를 그대로 물려받는다. tmux 없는 Standalone 대화형(`run --mode pty`)만 데몬이 PTY를 만들고 master fd를 클라이언트에 돌려줘 **클라이언트가 중계** | 데몬이 바이트 경로에 없어야 T-3·R-5 충족. fd 전달만으로는 제어 터미널을 줄 수 없음 | 데몬 중계, tmux 강제 |
| D46 | 제안 | DaemonSpawn 워크로드의 최상위는 `vivarium __supervise` (subreaper, GO 전 exec 금지, 종료 상태 파일). InPlaceExec에는 supervisor가 없다 (같은 PID 유지가 우선) — 데몬 재시작 뒤 종료 코드는 `unavailable`, OOM 여부는 `memory.events`로 | R-3, R-6. v0.1 pane supervisor 재사용 | InPlaceExec에도 supervisor(PID가 바뀌어 하네스 추적이 깨짐) |
| D47 | 제안 | INV-6 레그 4종: Terminal(v0.1) · Supervised · InPlace · Observed. Supervised·InPlace = SQLite(generation) + pid·start ticks + boot_id + Vivarium이 만든 cgroup 경로·inode + 환경의 owner nonce. 모호하면 관찰 전용. pidfd는 프로세스 안에서만 | O-7, v0.1 D3 구체화 | PID+start time만(재부팅·cgroup 재사용 구분 불가), pidfd 영속 가정 |
| D48 | 제안 | 예약 상태 기계 하나를 예약 API와 워커 API가 공유. `worker.start` = reserve+claim+launch. Reserved는 R_i에 U=0으로 포함, claim은 R을 더하지 않음 | C1, A-4(이중 예약 금지) | 예약 API와 워커 API를 별도 상태로 |
| D49 | 제안 | 변경 요청 인증 = 소켓 UID + lease token. 멱등성 = idempotency_key (24 h 보관) | H-2, O-10 | UID만(같은 UID의 다른 하네스가 남의 워커를 멈출 수 있음) |
| D50 | 제안 | 새 crate `vivarium-providers`. adapter trait + capability 4값(supported/unsupported/unavailable/unverified). provider 이름 분기는 이 crate 안에서만 | N-3 | Core 안에 provider별 분기 |
| D51 | 제안 | 설정은 `[agents.<name>]` 확장(`adapter`, `args`, `mode`). `[providers.*]` 테이블은 만들지 않음. 새 키는 전역 전용 | C13, D30 신뢰 경계, 하위 호환 | 새 `[providers]` 테이블 (두 군데에 같은 개념) |
| D52 | 제안 | 텔레메트리: tick당 한 번 수집, 스키마 v1(`{"value"}`/`{"unavailable"}`), seq 공유, 구독자별 유한 큐, 넘치면 `resync_required` 후 끊기 | T-1~T-4 | 클라이언트별 수집(비용이 클라이언트 수에 비례), 무한 버퍼 |
| D53 | 제안 | SDK(TS, Python)는 의존성 없는 얇은 클라이언트. 타입은 JSON Schema 하나에서 생성 | N-7 "SDK에 스케줄러 없음" | SDK에 재시도 큐·로컬 대기열 |
| D54 | 제안 | 하네스 통합 Tier A(래퍼, upstream 무변경) → Tier B(하네스 안 runtime backend adapter, 별도 통합 브랜치, upstream PR은 승인 뒤) | C3, I-4 | 처음부터 upstream 패치 |
| D55 | 제안 | 데몬이 없을 때 `exec` = 75, Placement 거절 = 78(EX_CONFIG) + 진단 코드. 하네스 래퍼만 `--on-daemon-unavailable=direct` / `--on-refusal=direct`를 **래퍼 파일에 명시**할 수 있고, 그때 워크로드는 Adopt(관찰 전용)로 등록 | O-8 "조용히 약하게 하지 않음". 조사(R3): T3 쪽은 데몬 장애로 provider 실행이 막히면 안 된다는 요구 — 명시적 opt-in으로 양립 | 자동 fallback, 하네스 쪽 무조건 fail-closed |
| D56 | 제안 | 외부 worktree: 생성·삭제·prune·reset 금지. 스냅샷은 커밋 객체만. restore는 외부에서 기본 거부 | W-1, W-2, v0.1 D4 | — |
| D57 | 제안 | 실험 정책(동적 H, 압박 기반 동시성, background aging)은 기본 off. 벤치마크+회귀 통과 뒤 기본값 변경을 별도 결정으로 | C7, O-11, N-6 | — |
| D58 | 제안 | Docker 컨테이너 소유 키 = (daemon ID, socket). daemon ID 불명이면 행을 지우지 않음. 읽을 수 없는 `cgroup.events` = unknown | K-1, K-2, D7 | 소켓 경로 유지 + 예외 처리 추가 |
| D59 | 제안 | PATH shim: 디렉터리 (dev, ino, mtime) 캐시 + 취소 가능한 스캔. 게이트 대상·해석 순서 불변. 전후 D32a 지표 없이는 병합 안 함 | K-3, K-4, D37 조건 | `/mnt` 건너뛰기 (D37에서 게이트 우회로 판정) |
| D60 | 제안 | 워커 수: 실행 시점 `MemAvailable`로 정한다. 구현 워커 최대 3, Rust 빌드는 호스트 전체 직렬(D11 cargo lock, CARGO_BUILD_JOBS=4) | N-12 | 워커 전원 동시 실행 |
| D61 | 확정 (D44) | 상위 한도 우회 방지: Vivarium은 `control_boundary` 위의 cgroup 파일에 쓰지 않는다 (예외: Nested 호스트 cgroup의 `subtree_control` 활성화 1회, 위임 payload 권한). 상한 있는 조상 아래의 호출자를 Standalone으로 옮기는 것은 기본 거절(`parent_limit_escape`), 전역 설정 `placement.allow_parent_limit_escape`로만 허용 | 사용자 지시 "상위 cgroup 자원 제한 우회 방지" | 조상 한도를 Vivarium이 따라 써 주기(다른 관리자 파일에 쓰기) |
| D62 | 확정 (D44) | 중복 집계 방지: 예약 하나 = accounting node 하나, 서로 조상·자손인 accounting node 금지(`accounting_overlap`), 도메인 d에는 d의 자손 예약의 미사용분만 더함. Admission 식은 그대로 `A - H - \sum_{i=1}^{n} \max(0,\ R_i - U_i) \ge R_{new}` (도메인마다 적용, 가장 빡빡한 도메인이 결정) | Nested로 도메인이 사슬에서 트리가 됨 | 모든 예약을 모든 도메인에 합산(과대 예약), 부모·자식 둘 다 등록 허용(이중 계산) |
| D63 | 확정 (D44) | 위임 판정 = systemd `Delegate=` 속성(unit 이름은 cgroup 경로에서) 또는 전역 설정 `placement.delegated_roots`. cgroupfs xattr는 쓰지 않음 | LOCAL: T3 scope에서 일반 사용자에게 xattr가 보이지 않음, `systemctl --user show`는 `Delegate=yes` 반환 | xattr 판정 |
| D64 | 확정 (D44) | 종료 책임: Standalone = Vivarium, Nested = 하네스(Vivarium은 한도·스로틀, kill은 `accepts_vivarium_kill` 또는 `evict_callback` 있을 때 `<host>/vivarium/workload`까지만), Adopt = 원래 주인. 모든 종료는 `ended_by`로 기록 | 사용자 지시 "소유권 및 종료 책임 구분" | Nested 워커도 Standalone처럼 축출(하네스는 원인 모를 크래시로 봄) |
| D65 | 확정 (D44) | 하네스 lease와 정리: `harness.register` → lease + heartbeat. 끊기면 미시작 예약은 해제, 실행 중 워커는 죽이지 않고 `harness_lost`, cgroup이 비거나 사라지면(긍정 증거) 해제. 재등록 시 `state.resync` | 사용자 지시 "하네스 종료·재시작 시 예약량 정리와 상태 복구", v0.1 D7 | 하네스 끊기면 워커 kill (종료 책임 위반), 시간만으로 해제 |
| D66 | 확정 (D44) | Adopt: 식별(pid, start ticks, boot_id, cgroup 경로·inode, UID) → 트리 → 사용량(cgroup 단독이면 정확, 아니면 PSS 근사 `approximate`, 근사는 U로 안 씀) → 중복 집계 검사 → 관찰 전용 등록 → 매 tick 재검증, 바뀌면 해제 | 사용자 지시 "Adopt 재검증", DD `adopt <pid>` | adopt 즉시 제어, 근사값을 U로 사용(과소 예약) |
| D67 | 확정 (D44) | 하네스 capability 목록: `tracks_pid`, `provides_delegated_cgroup`, `owns_termination`, `accepts_vivarium_kill`, `evict_callback`, `shared_process_workers`, `restart_policy`, `session_id_env`. 새 하네스는 이 값만 채운다 | PL-1 범용성 | 하네스별 코드 분기 |
| D68 | 확정 (D44) | 텔레메트리 계층 path = Host → Harness → Session → Worker (→ Build, Docker). 상위 값은 실측 우선, 없으면 `derived`, 모르면 `unavailable` | 사용자 지시 PL-9 | 평면 워커 목록만 |
| D69 | 제안 | 거절 진단 코드 집합: `cgroup_v1`, `not_delegated`, `foreign_owner`, `not_sole_process`, `threaded_cgroup`, `controller_missing:<c>`, `controller_enable_failed`, `controller_lost`(런타임), `parent_limit_escape`, `accounting_overlap`, `windows_binary`, `no_systemd_user`, `hard_limit_not_accepted`(D77), `domain_metrics_unavailable`(D77). CLI 종료 코드 78, RPC `-32015` | PL-7 | 자유 문장 오류만 |
| D70 | 제안 | DaemonSpawn(fd 전달)은 PID를 추적하지 않는 호출자(SDK, 스크립트, `worker.start`)용으로 유지. `tracks_pid` 하네스에는 쓰지 않음 | D44 개정 뒤에도 바이트 경로 밖 headless 실행에 필요 | 폐기(SDK가 직접 실행할 수단이 없어짐) |
| D71 | **확정 (2026-12-10)** | macOS 정식 지원은 v0.3로 옮긴다. v0.2는 **Platform Backend 경계를 끝낸다**: 자원 도메인(만들기·한도·kill·이벤트·사용량·압박), 프로세스 신원(start time·boot id), 터미널 백엔드를 `vivarium-sys`의 trait 뒤로 모으고 Core(`vivarium-core`, 스케줄러, 상태 기계, admission)는 그 trait에만 의존한다. v0.2의 구현체는 Linux cgroup v2 하나 + 테스트용 가짜 백엔드. 검증: Core 테스트가 가짜 백엔드로 돌고, Core crate에 `cfg(target_os)` 분기 0 | 사용자 결정 1 (Q1) | v0.2에 macOS 백엔드까지 (범위 초과), 경계 정리 없이 이관 (v0.3에서 Core 대수술) |
| D72 | **확정 (2026-12-10)** | Orca 통합은 **WSL 안에서 실행되는 워커**를 먼저 지원한다 (Standalone + InPlaceExec, Command override). Windows 네이티브 프로세스를 Linux cgroup으로 제어할 수 있다고 가정하지 않는다: Windows 실행 파일(PE 헤더, `/mnt/<drive>` interop)은 `windows_binary`로 거절하거나 관찰 전용. GUI 통합이 불가능하면 BLOCKED로 기록하되 범용 Harness API와 adapter 계약은 유지 | 사용자 결정 2 (Q2), R4 | Windows 프로세스까지 제어 대상으로 표시 (증거 없음) |
| D73 | **확정 (2026-12-10)** | Release Gate provider: **필수** = Codex CLI, OpenCode, Claude Code, Gemini CLI, 사용자 정의 CLI. **가능한 범위까지 구현·검증** = Copilot CLI, Aider, Cursor CLI, Qwen Code. 호환성 표는 **실행 가능(L1 launch)** 과 **정식 Provider Integration(L2 항목별 verified)** 을 별도 열로 둔다. 검증하지 않은 항목은 지원으로 표기하지 않는다(`unverified`) | 사용자 결정 3 (Q3) | 조사 결과만으로 지원 표기 |
| D74 | **확정 (2026-12-10)** | 범용성 Gate: 새 CLI를 **Core 수정 없이** 붙일 수 있음을 증명한다. (a) 설정만: 전역 `[agents.<x>]`(`adapter = "generic"`, `cmd`, `args`, `mode`)로 가짜 CLI가 L1 통과, (b) adapter만: `vivarium-providers`에 adapter 하나를 더하는 변경이 `vivarium-core`·`vivarium-daemon`·`vivarium-sys` diff 0으로 L2 항목을 통과. CI에 경로 diff 가드 | 사용자 결정 3 | provider 추가마다 Core 분기 |
| D75 | **확정 (2026-12-10)** | Gemini CLI(`@google/gemini-cli`)와 Copilot CLI(`@github/copilot`)를 **Linux 사용자 영역 npm**으로 설치한다. 공식 패키지·배포 경로 확인, 전용 prefix(전역 npm prefix·셸 rc·Windows CLI·Windows 인증 설정 불변), 설치 버전과 바뀐 경로를 증거로 기록. Vivarium 설정은 절대 경로로 가리킨다 | 사용자 결정 4 | 전역 `npm -g`(시스템 prefix 변경), Windows shim 사용 |
| D76 | **확정 (2026-12-10)** | 실제 AI CLI 호출은 **provider당 최대 10회**. CLI 내부 추가 모델 호출도 이벤트·usage로 볼 수 있는 만큼 센다. 호출량·비용을 통제할 수 없으면 중단하고 BLOCKED. 프로세스·stdio·PTY·취소·종료·cgroup 격리·장애 복구는 Mock Provider와 합성 워크로드로, 실제 호출은 provider별 프로토콜·세션 호환성만. 호출마다 장부(`.vivarium/evidence/v0.2-ai-calls.jsonl`)에 기록 | 사용자 결정 4 (Q4) | 실제 호출로 일반 기능 검증 (비용 통제 불가) |
| D77 | **확정 (2026-12-10, 조건부 승인)** | **Nested 메모리 정책** (ARCHITECTURE §2.11). (1) 기본 = admission + 워크로드 leaf `memory.high` + 선제적 압박 대응. (2) `memory.high`는 절대 상한이 아니며 조상 `memory.max`에 닿으면 OOM이 날 수 있음을 명세에 명시, Nested에서 OOM 방지를 보장하지 않음. (3) 압박 감지 = 호스트·유한 한도 조상의 `memory.current`·`memory.high`·`memory.max`·`memory.events`·PSI, 읽을 수 없으면 `unavailable`, 사용량·한도를 못 읽는 도메인은 `unknown` → admission 거절. (4) 대응 순서: 신규 워커 제한 → Build gate 동시성 축소 → 메모리 회수 → `memory.high` 스로틀 → 체크포인트 → 하네스에 종료·재개 요청 → 명시 허용 시에만 워커 종료. (5) Nested `memory.max`는 기본 비활성, 하네스가 `accepts_vivarium_kill` + `accepts_scope_termination`을 모두 선언할 때만. (6) 하네스 unit의 `OOMPolicy` 등 생명주기 정책은 절대 바꾸지 않음. (7) `OOMPolicy=stop` 테스트 6종(IMPLEMENTATION_PLAN PL-10). 끝난 워커는 `ended_by=harness_oom_policy` 또는 `oom` | SP-3 `run-stop-*`: 워크로드 leaf OOM 직후 scope 전체 `Failed with result 'oom-kill'`; `run-continue-*`: 같은 OOM에 supervisor 생존. 사용자 승인 2026-12-10 | Nested에서도 `memory.max` 기본 (하네스 세션 전체를 죽임), 하네스 scope의 OOMPolicy 변경 (하네스 소유 정책 침범) |
| D78 | **확정 (2026-12-10)** | 테스트 격리: 테스트용 systemd unit·cgroup은 실제 Vivarium·하네스 운영 환경과 완전히 분리한다. unit 이름은 `vvtest-` 접두사(→ `vvtest.slice` 아래, `vivarium.slice`·`app-t3code-*`와 겹치지 않음), 테스트 데몬은 전용 `XDG_RUNTIME_DIR`/`XDG_CONFIG_HOME`/`XDG_STATE_HOME`과 전용 소켓, 하네스 역할은 테스트 프로세스가 맡는다. 실행 중 T3·사용자 데몬의 unit에는 읽기도 최소한(상태 조회)만 | 사용자 지시 8. 2026-12-10 SP-3 초기 실행이 `vivarium-sp3` 이름으로 `vivarium.slice` 아래에 생겼던 실수(일시적, 제거됨) | 테스트를 운영 slice 안에서 |
| D79 | **확정 (2026-12-10)** | 작업 동시성: build lock만으로 메모리 안전을 가정하지 않는다. 모든 무거운 작업(Rust 빌드·테스트, npm 설치, 벤치마크 rep, 메모리 실험)은 호스트 전역 admission 도구 `memgate`(`.vivarium-dev/v0.2/bin/memgate`)로 예약하고 시작한다: `A - H - \sum_{i=1}^{n} \max(0,\ R_i - U_i) \ge R_{new}`, A = MemAvailable, H = 1536 MiB, U = 프로세스 트리 RSS 또는 지정 cgroup `memory.current`. 기본 예약: cargo 빌드·테스트 2500 MiB, npm 설치 800, 벤치마크 rep 3000(슬라이스 사용량을 U로), 메모리 실험 = 테스트 slice 한도 + 200. 새 워커 투입은 `memgate status`의 여유로 정한다 | 사용자 지시 10. 워커 6개 + 빌드 중 MemAvailable 4.4 GiB 관측 | build lock만 (빌드 외 작업의 메모리를 못 봄) |
| D80 | **확정 (2026-12-10)** | TOCTOU·실행 중 재검증 (ARCHITECTURE §2.12): probe 지문, prepare 직전 dirfd 기준 재검증과 `placement_changed:<항목>` 거절, 매 tick 상위 한도·이벤트·소유·컨트롤러 재검증, `OOMPolicy`·`Delegate`는 주기(기본 10 s) 또는 D-Bus 구독으로 재확인. 최초 실행 시점 정책을 영구히 믿지 않음 | 사용자 지시 (SP-5 승인 1·2) | probe 1회 결과로 실행 내내 판단 |
| D81 | **확정 (2026-12-10)** | 플랫폼 capability (§2.13): trait 5종 유지, 기능별 `supported/unsupported/unavailable`, 필수 capability 없으면 `platform_capability_missing:<cap>` 진단. macOS는 강제 메모리 한도 미지원을 문서화하고, 어떤 플랫폼에서도 admission만으로 OOM 방지를 보장한다고 주장하지 않음 | 사용자 지시 4·5 | Linux 기능을 공통 전제로 |
| D82 | **확정 (2026-12-10)** | Backend 추상화 성능 게이트: v0.1 기준선 대비 추상화 뒤 데몬 CPU(유휴·모의 워커 6개), RSS, 실행 지연(`run` → 워크로드 시작 p50/p95, 50회, Mock Provider), tick 시간과 텔레메트리 수집 비용을 같은 호스트·조건에서 비교. 회귀 허용치 제안: CPU·RSS +10 %, 실행 지연 p95 +5 ms (측정 후 확정). 측정은 memgate `--exclusive` 창에서 | 사용자 지시 6 | 측정 없이 "오버헤드 무시 가능" 주장 |
| D83 | **확정 (2026-12-10)** | SP-3·SP-3b·SP-5 실험 코드를 저장소의 자동 통합 테스트로 옮긴다 (`tests/cgroup/`, `vvtest-` unit, 자체 정리, 결과 JSON). Phase 2에서 Rust 구현이 생기면 같은 시나리오를 `vivarium-sys` `#[ignore]` 실 cgroup 테스트로 다시 건다 | 사용자 지시 7 | 일회성 스크립트로 남김 |
| D84 | **확정 (2026-12-10)** | v0.1 공개 인터페이스·동작 호환: CLI 명령·플래그·종료 코드, 설정 키(전역·저장소), RPC 메서드·오류 코드, 소켓 경로, unit·slice 이름, SQLite 스키마(전진 마이그레이션), doctor 출력, tmux 세션 이름, 환경 변수. 바꿔야 하면 `docs/v0.2/COMPATIBILITY.md`에 근거와 마이그레이션 방법을 적고 golden fixture diff로 증명 | 사용자 지시 8 | 암묵적 변경 |
| D85 | **확정 (2026-12-10)** | Provider 검증 단계: (0) Mock Provider로 실행·입출력·취소·종료·격리·세션 재개 전부, (1) 실제 CLI 비AI 단계(테스트 scope 실행, PTY, 모델 호출 전 시그널, 설정 격리, 잘못된 인자 종료 코드), (2) 실제 AI 최소 호출(provider당 ≤10: 단발 headless, 구조화 출력 파싱, 스트림 중 취소, 세션 재개). `--version`·`--help` 성공은 호환성 검증으로 세지 않는다. 유료 결제·새 계정·기존 인증 변경·관리자 권한·전역 설정 변경은 별도 승인 | 사용자 지시 (Provider 4·5) | 설치 확인만으로 지원 표기 |
| D86 | **확정 (2026-12-10)** | Phase 종료 보고 형식: 구현 완료 항목, 테스트 통과·실패, BLOCKED, 새 설계 문제, 성능·자원 사용량, 변경 파일·commit hash, 남은 Release Gate. 계약 타입·Runtime API가 확정되면 후속 워커는 그 인터페이스만 쓴다 (변경은 PM 계약 PR로만) | 사용자 지시 6 | — |
| D87 | **확정 (2026-12-10)** | 경쟁 비교 대상 식별: `creatorofuniverses/agent-queue`(Go, MIT, commit 9e7b61e, 태그 없음 — 사용자가 말한 agent-queue, v0.1 설계 문서의 "aq")와 `block/agent-task-queue`(Python, Apache-2.0, v0.4.1, 48d16da)는 다른 프로젝트. 모든 대상의 URL·commit·버전·라이선스·설정값 기록, Vivarium에 유리하게 조건을 바꾸지 않고 불리한 결과도 그대로 기록. 다른 작업과 겹친 측정은 예비, 최종 비교는 memgate `--exclusive` 창에서 별도 | 사용자 지시 3, 벤치마크 지시 7 | — |

## 조사 근거 요약 (2026-12-09, 원문 `.vivarium-dev/v0.2/research/`)

| ID | 출처 | 설계에 준 영향 |
|---|---|---|
| R1 | Provider A (Codex 0.172.0, Claude Code 2.1.339, Gemini CLI 0.45.2 Windows shim, OpenCode v2.3.2) | 4종 모두 L2 가능, 단독 L3 없음. Gemini는 이 호스트에 Linux 설치가 없어 BLOCKED. OpenCode는 `--standalone` 강제(공유 서비스가 cgroup을 벗어남), Codex app-server는 `--no-daemon`, Claude `--bare`는 훅을 끔 → PROVIDER_COMPATIBILITY §4 |
| R2 | Provider B (Copilot 1.0.123, Aider 0.86.2, Cursor CLI, Qwen Code 0.29.7) | Copilot·Cursor·Qwen L2 가능(문서·소스), Aider는 구조화 출력·세션 ID가 upstream에 없음, 자동 커밋 기본 on → 외부 worktree에서 강제 off. `gh copilot` 확장은 퇴역 |
| R3 | T3 Code v0.1.13 (`bc0f04da`) | `binaryPath`/`commandPath` 래퍼 지점, provider별 위임 scope + slice 한도, PID 추적, 공유 서버 드라이버, `t3-resource-monitor` 사이드카, 기능 PR 자동 종료 정책 → D44 개정, D54, INTEGRATION §2 |
| R4 | Orca v1.4.266 (`903c91e`) | 에이전트별 Command override, 자체 scope 없음(→ Standalone + InPlaceExec), Windows 로컬 에이전트는 제어 불가, 이 호스트에 현재 Orca 없음 → INTEGRATION §3, Q2 |
| L1 | LOCAL 2026-12-09 | `systemd-run --user --scope`는 같은 PID로 명령을 실행 (PID 33949 유지, `app.slice/vivarium-sp0c-33949.scope`) → InPlaceExec Standalone 가능 |
| L3 | LOCAL 2026-12-10 SP-3 (`.vivarium/evidence/v0.2-sp3/`) | 직접 만든 위임 scope(`Delegate=yes`, 부모 slice `MemoryMax=400M`·swap 0)에서 payload가 내부 프로세스일 때 `subtree_control` 쓰기는 EBUSY, 자기를 `vivarium/supervisor` leaf로 옮긴 뒤 `+cpu +memory +pids` 활성화·`memory.max`·`memory.swap.max`·`cpu.max` 쓰기 성공. 워크로드 OOM은 leaf 안에서, leaf 한도를 풀어도 부모 slice 한도가 이김(우회 불가). `workload/cgroup.kill`은 supervisor를 살림. 하네스 쪽 `set-property`(CPUWeight·MemoryHigh) 뒤에도 위임 하위 트리 설정 유지. 하네스가 scope를 멈추면 중첩 `vivarium/`까지 제거. `OOMPolicy=stop`이면 leaf OOM이 scope 전체 종료 → D77 |
| L2 | LOCAL 2026-12-09 | 현재 T3 scope: `cgroup.type=domain`, `controllers=cpu memory pids`, `subtree_control` 비어 있음, `Delegate=yes`, 소유자 본인 UID, xattr 보이지 않음 → D63, SP-3(컨트롤러 활성화 실측) |
| L4 | LOCAL 2026-12-10 (`systemctl --user show -p OOMPolicy`, 읽기만) | 실행 중 T3 scope의 `OOMPolicy`가 provider마다 다름: `t3code-claude-*.scope` = `stop`, `t3code-opencode-*.scope` = `continue` (user manager `DefaultOOMPolicy=stop`). → OOMPolicy를 하네스 단위로 가정하지 않고 **실행마다 호스트 unit에서 읽는다** (D77 probe `host_oom_policy`) |
| L5 | LOCAL 2026-12-10 SP-5 (`.vivarium/evidence/v0.2-sp5/`) | probe가 6개 경우를 기대 코드로 판정: 유한 조상 없음 → Standalone, 300M slice 아래 → `parent_limit_escape`, 위임 scope 유일 프로세스 → Nested(도메인 [slice, host]), `Delegate=no` → `not_delegated`, 두 프로세스 → `not_sole_process`, threaded → `threaded_cgroup`. 도메인 회계 12개 검사가 cgroup 실측과 일치, 조상·자손 예약 `accounting_overlap` 표시. scope 안 호출자는 Nested가 아니면 거절(Standalone으로 빼내지 않음, D61) |

## 사용자 결정 (2026-12-10 승인)

| ID | 질문 | 결정 |
|---|---|---|
| Q1 | macOS 범위 (C4) | v0.3로 이관, v0.2는 Platform Backend 경계 완료 → D71 |
| Q2 | Orca 범위 (C9) | WSL 안 워커 우선, Windows 네이티브 제어 가정 금지, GUI 불가 시 BLOCKED, 범용 API·adapter 계약 유지 → D72 |
| Q3 | Release Gate provider | 필수 5종 + 최선 4종, 실행 가능과 정식 통합 구분, Core 무수정 범용성 검증 → D73, D74 |
| Q4 | 실제 AI 호출 | Gemini·Copilot 사용자 영역 npm 설치 승인, provider당 10회, Mock·합성 우선 → D75, D76 |
| — | D44/SP-3 | 실제 T3 scope는 바꾸지 않고 별도 테스트 scope에서 실측 (L3). 실패했다면 T3 한도를 우회하지 않는 대안을 설계해 검토 요청 — SP-3 통과로 불필요 |
| — | 경쟁 비교 | MemMux·agent-queue·Cordon 소스 분석 + 같은 조건(6 × 600 MB, 2560 MiB, swap 0, 도구당 3회 이상) 벤치마크, 비교 불가 항목은 N/A·BLOCKED, 라이선스 확인 후 코드 복사 금지 |
| — | 승인 경계 | main 병합, 외부 저장소 변경, upstream PR, 정식 릴리스는 최종 검토 뒤 별도 승인 |

## v0.1에서 그대로 유효한 결정

D3(INV-6 stdio 방향), D4(외부 worktree 불변), D7(Docker 긍정 증거 해제), D9(체크포인트 필수 축출), D10(Stop 경로 항상 수용), D11(빌드 직렬화), D16·D22(설정 변경은 새 실행부터), D23~D26(이력 결과 분류와 한계), D28(상한 걸린 에이전트 swap 0), D29(A·H 같은 도메인), D30·D30a(설정 신뢰 경계), D31(info/exclude), D32·D32a(shim 오버헤드 측정), D34(accept 오류), D35(원칙). D1(T3 래퍼 경계)과 D2(백엔드 추상화)는 D43~D45·D54로 구체화했다.
