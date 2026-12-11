# Vivarium v0.2 구현 계획

상태: **Phase 2 완료, Phase 3 예정**. 이 문서는 진행 기록으로 유지한다.

## 1. 진행 원칙

- 단일 릴리스 범위, 단계별 구현. 각 Phase는 **종료 조건**을 통과해야 다음으로 넘어간다.
- 작업 브랜치: `feat/v0.2` (통합 브랜치, `origin/main` `e363c1b`에서 시작). 워커는 각자 독립 worktree·브랜치에서 일하고 PM이 `feat/v0.2`로 합친다. main 병합, upstream PR, 릴리스는 사용자 승인 뒤 (V-10).
- 하네스 통합 코드(T3 Code, Orca 쪽)는 Vivarium 저장소가 아니라 각 하네스의 **별도 통합 브랜치**(로컬 clone)에서 한다 (I-4).
- 워커 동시 실행 수: 실행 시점 `MemAvailable`로 정한다 (D60). 무거운 작업은 모두 `memgate`로 예약 (D79) — build lock은 빌드끼리의 직렬화일 뿐 메모리 안전 보장이 아니다. 현재 호스트 7.6 GiB 중 가용 약 5.7 GiB → 구현 워커 최대 3, 조사·리뷰 워커는 빌드하지 않으므로 추가 가능. Rust 빌드는 memgate로만 직렬화한다(동시 1개, `CARGO_BUILD_JOBS=2`, 예약 800 MiB, 공유 target). memgate 대기 중에 build lock을 잡는 방식(`flock` + memgate)은 교착을 두 번 일으켜 폐지했다 (2026-12-10). 공유 target은 worktree마다 같은 산출물 해시를 쓰고 mtime으로 신선도를 판단하므로, 다른 worktree의 소스로 만든 테스트 바이너리가 실행될 수 있다(2026-12-10 관찰: A가 없는 트리에서 A의 core 테스트 수가 나옴). 그래서 모든 cargo 빌드·테스트·clippy는 같은 memgate 작업 안에서 그 worktree의 추적 파일을 먼저 touch한다 (`git ls-files -z -- crates Cargo.toml Cargo.lock | xargs -0 touch`). 이 규칙 없이 얻은 테스트 수는 완료 근거로 쓰지 않는다.
- 완료 판정은 테스트·타입체크·lint·재현 가능한 실험으로만 한다. 같은 검증에 2~3회 실패하면 PM이 인수하고 설계를 다시 본다 (V-7).
- 워커 지시 형식(O-0): `TASK_ID | OBJECTIVE | FILES | SYMBOLS | INVARIANTS | ACCEPTANCE_TESTS | OUTPUT_SCHEMA`, 반환 `STATUS | PATCH_SUMMARY | TESTS | EVIDENCE | RISKS | BLOCKERS`.

## 2. 워커와 파일 소유

충돌을 막기 위해 워커마다 주로 고치는 파일을 나눈다. 겹치는 파일은 PM이 순서를 정한다.

| 워커 | 범위 | 주 소유 파일 |
|---|---|---|
| PM (Claude) | 명세 통합, 아키텍처 결정, 인터페이스 계약, 분배, 통합, 최종 검증 | `docs/v0.2/*`, 계약 타입 (`core/lib.rs`의 새 타입) |
| A 스케줄러 | A-1~A-10, K-3, K-5, K-10 | `core/admission.rs`, `core/pressure.rs`, `core/history.rs`, `core/config.rs`(스케줄러 키), `daemon/engine/gating.rs` |
| B 런타임 | R-1~R-8, S-1~S-6, K-4 | `sys/platform/`, `sys/backend/`, `sys/tmux.rs`, `sys/ownership.rs`, `sys/supervise.rs`, `sys/spawn.rs`, `daemon/engine/work.rs`, `cli` `exec` 서브커맨드 |
| C Provider | P-1~P-7, W-4·W-5 adapter 쪽 | 새 crate `vivarium-providers`, `cli/init` 감지 부분 |
| D API·SDK | H-1~H-3, T-1~T-5, A-2 RPC 표면 | `daemon/rpc/`, `docs/v0.2/api/` (Phase 3에서 `daemon/api/*`·telemetry·SDK 확장 예정, **v0.2 미구현**) |
| E 하네스 통합 | I-1~I-6 | T3 Code·Orca 로컬 clone의 통합 브랜치, `docs/v0.2/INTEGRATION.md` 검증 절 |
| F GUI | G-1, G-2, K-9 | 하네스 clone의 UI 코드 (E와 같은 브랜치, 다른 디렉터리) |
| G 복구·Docker·부채 | W-1~W-3, K-1, K-2, K-6~K-8, K-12 | `daemon/docker.rs`, `sys/worktree.rs`, `daemon/store.rs`(마이그레이션은 PM과 순서 조정) |
| Independent Reviewer | V-6 | 읽기 전용. Codex `gpt-6.2-astra` high (최종), 중간 리뷰는 OpenCode |
| Benchmark | V-3, V-4 | `bench/` 스크립트, 결과는 `.vivarium/evidence/v0.2-*` |

모델 배치: 구현·조사는 OpenCode `opencode/muse-ember-1.1-free`(variant `max`) 먼저, 최종 독립 리뷰는 Codex `gpt-6.2-astra` high (사용자 지정, 한도 절약).

## 3. Phase

### Phase 0 — 분석과 통합 (지금)

- [x] 기존 v0.2 명세 원문 확보·보존, 설계 문서 v0.2 항목, v0.1 이관 목록 수집
- [x] Provider 조사 8종 (`research/providers-a.md`, `providers-b.md`)
- [x] T3 Code·Orca 소스 분석 (`research/t3code.md`, `orca.md`)
- [x] MASTER_SPEC, ARCHITECTURE, DECISIONS, PROVIDER_COMPATIBILITY 초안
- [x] INTEGRATION 초안 (하네스 조사 결과 반영)
- [x] D44 Placement 방향 사용자 승인 (2026-12-09), PL-1~PL-9 반영
- [ ] 기술적 타당성 스파이크 (Phase 1 시작 전, 각 1~2시간, 결과는 EVIDENCE):
  - [x] SP-1 fd 전달: `SCM_RIGHTS`로 받은 파이프·소켓·tty fd를 다른 세션의 자식에 주었을 때 바이너리 스트림, EOF, `SIGPIPE`, 종료 코드 전달이 맞는지 (합성 워크로드)
  - [x] SP-2 Pty: 데몬이 만든 PTY의 master를 클라이언트로 넘겨 중계할 때 `/dev/tty` 사용 CLI, SIGWINCH, ^C 동작
  - SP-3 **통과 (2026-12-10, DECISIONS L3·D77)** 위임 scope 안 하위 cgroup: 테스트용 `systemd-run --user --scope -p Delegate=yes` scope를 직접 만들어 payload가 자기를 leaf로 옮기고 `subtree_control`에 `+memory +cpu`를 켜고 `memory.max`를 쓰는지, `systemctl --user daemon-reload`·scope 속성 변경 뒤에도 유지되는지 (실행 중 T3 scope는 건드리지 않음)
  - [x] SP-5 상한 있는 slice 아래에서 Standalone 거절(`parent_limit_escape`)과 Nested 도메인 계산이 맞는지 (테스트용 slice, `MemoryMax` 작게)
  - [x] SP-4 supervisor 종료 상태 파일과 데몬 재시작 뒤 회수
- **종료 조건:** 사용자 설계 승인 + 열린 질문 Q1~Q4 답변 + SP-1~SP-4 결과가 설계를 뒤집지 않음 (뒤집으면 설계 수정 후 재승인)

### Phase 1 — 기반 (A, B 일부, C 계약, D 계약)

- 기준선: fmt, clippy -D warnings, test ×1, `--ignored` 실제 cgroup 테스트 (v0.1 305/9 기준과 비교)
- [x] 계약 PR (PM, `v0.2-contract-freeze`, CONTRACT_FREEZE.md): `ExecutionMode`, 새 `OwnershipRecord`/`OwnershipLeg`, 예약 상태 enum, `ProviderAdapter` trait, capability 타입, 텔레메트리 스키마 v1(JSON Schema), 오류 코드. 이 PR이 들어간 뒤 워커가 병렬로 시작
- [x] SQLite 마이그레이션 (PM 순서 조정): 7 = 예약·멱등성 키 (A), 8 = 소유권 필드 (B). 텔레메트리 링 버퍼는 메모리
- [x] A: 예약 상태 기계와 admission 연동(Reserved = R_i), A-10 용량 상실 처리, aging은 기본 off. 추정 개선(A-6)은 Phase 2로 순서만 옮김
- [x] B: supervisor 확장(종료 상태 파일), Terminal 레그 이름 변경만 (동작 불변), 상속 SIG_IGN 초기화
- [x] C: `vivarium-providers` crate, `generic` + `codex` + `opencode` adapter (v0.1 동작 그대로 옮김, 데몬 연결은 아직 v0.1 경로)
- **종료 조건:** v0.1 테스트 전부 통과(회귀 0), 새 단위 테스트, 장애 주입 1차(예약·취소 동시성, 중복 완료, stale generation, 크래시 중 예약), Backend 추상화 전후 성능 비교(D82), v0.1 호환 golden fixture diff 0 또는 COMPATIBILITY.md 기록(D84)
- 계약 확정 뒤 후속 워커는 계약 타입·Runtime API만 사용, 변경은 PM 계약 PR로만 (D86)

### Phase 2 — Headless 런타임 (B 중심, C)

- `vivarium exec` (Stdio fd 전달), Pty 모드, `vivarium run --mode stdio|pty`
  - [x] exec 첫 단계: Standalone × InPlaceExec × {Stdio, Tty} (v02/p2-exec1, 2026-12-10). 실 cgroup e2e는 이후 통과(flat/dash 14/14, EVIDENCE P2-e2e-exec·P2-slicefix)
  - [x] DaemonSpawn(SCM_RIGHTS), `run --mode stdio|pty`, 재연결(R-6) (v02/p2-exec2, 2026-12-11). 실 systemd e2e는 이후 통과(flat/dash 14/14, EVIDENCE P2-e2e-exec·P2-slicefix). Nested exec는 미완
- 클라이언트 재연결, 시그널 전달, 종료 코드·시그널 재현, 데몬 부재 시 75
- Placement 인터페이스와 세 전략 (D44, PL-1~PL-8), INV-6 레그 4종, adopt 재검증
  - [x] probe + §2.1 선택 + dirfd/inode 고정 (v02/p2-placement, 2026-12-10). 읽을 수 없는 `cgroup.type`·조상 한도는 fail-closed 거절
  - [x] 전역 설정 키 `placement.allow_parent_limit_escape`, `placement.delegated_roots` (v02/p2-plcfg, 2026-12-11). prober에 연결됨. 운영 호출자가 설정에서 `PlacementContext`를 만드는 연결은 exec3a 이후
  - [ ] 후속: Nested `prepare` (현재 `nested_prepare_not_implemented`로 거절)과 위 검증 행렬
- **Placement 검증 행렬** (실제 cgroup, 테스트용 scope·slice만 사용):
  - 우회 방지(PL-2): 상한 있는 slice 아래 호출자 → Standalone 거절 78 `parent_limit_escape`; Nested 워크로드가 조상 한도에서 OOM, 조상 밖으로 나가지 않음
  - 중복 집계(PL-3): 트리 도메인 × 예약 조합 단위 행렬 + 중첩 slice 실측에서 A·R·U 합이 cgroup 실측과 일치, `accounting_overlap` 거절
  - 위임·컨트롤러(PL-4): 진단 코드마다 재현 환경을 만들어 정확한 코드로 거절 (`not_delegated`, `not_sole_process`, `threaded_cgroup`, `controller_missing`, `foreign_owner`), 런타임 `controller_lost` 감지
  - 책임(PL-5): 하네스 역할 테스트 프로세스가 scope를 `cgroup.kill` → `ended_by=harness`·예약 해제; Vivarium 축출은 `accepts_vivarium_kill` 없으면 하지 않음
  - 하네스 재시작(PL-6): heartbeat 끊김 → 미시작 예약 해제·실행 중 워커 유지 `harness_lost` → 재등록 resync; 남은 cgroup 비워짐 → 해제
  - **OOMPolicy=stop (PL-10, D77)** — 테스트용 `vvtest-` 위임 scope(`OOMPolicy=stop`, 부모 slice 유한 `MemoryMax`)에서:
    1. 워커 메모리 급증: leaf `memory.high`만 걸린 워커가 급증 → 스로틀·압박 단계 진입, 신규 admission 대기, 조상 한도 전 대응 순서 기록
    2. 상위 scope 한도 도달: 조상 `memory.max` 도달 시 결과(scope 종료)와 Vivarium 기록(`ended_by=harness_oom_policy`, 예약 해제)
    3. 같은 scope의 다른 프로세스 증가: Vivarium 워커가 아닌 형제 프로세스가 커질 때 도메인 여유 감소 감지, Vivarium 워커 쪽 대응만 (형제는 건드리지 않음)
    4. `memory.high` 뒤에도 회수 실패: 익명 메모리 + swap 0으로 회수 불가 → Critical 진입, 체크포인트·하네스 요청까지 진행, 허용 없으면 kill 안 함 (`critical_unresolved`)
    5. 하네스 종료 요청과 체크포인트: `evict_requested` 전에 체크포인트 커밋 객체 생성, 하네스 역할 테스트 프로세스가 요청을 받아 종료·재개
    6. OOM 뒤 예약·상태 정리: scope 종료·leaf만 OOM·불명 세 경우의 예약 해제와 `ended_by`
    - 커널·systemd 거동(1~4, 6의 cgroup 측면)은 Phase 0 스파이크 SP-3b로 먼저 실측, 대응 로직(1~6 전체)은 Phase 2 구현 뒤 같은 시나리오로 다시 검증
    - 격리(D78): `vvtest-` unit, 전용 XDG 디렉터리·소켓, 실행 중 T3·사용자 데몬 무관
  - TOCTOU(D80): probe와 prepare 사이에 테스트가 상위 한도 축소·위임 해제·cgroup 이동·형제 프로세스 추가 → `placement_changed:<항목>` 거절. 실행 중 상위 `memory.max`/`memory.high`/`OOMPolicy` 변경 → 다음 tick(또는 10 s 주기)에 반영, `policy_changed` 이벤트
  - 동시 회계(PL-3 확장): 부모·자식·형제 cgroup에서 워커 여러 개가 동시에 시작·성장·종료할 때 도메인별 Σmax(0, R_i−U_i)와 cgroup 실측 일치 (순수 함수 무작위 트리 테스트 + 실 cgroup 테스트)
  - 플랫폼 capability(D81): 가짜 백엔드로 capability 하나씩 빼서 `platform_capability_missing:<cap>` 거절 확인
  - 거절 진단(PL-7): 모든 코드가 CLI 78 + stderr 한 줄, RPC -32015 data, doctor에서 같은 값
  - Adopt(PL-8): PID 재사용·cgroup 이동 시 즉시 해제, 근사 사용량은 U에 안 들어감
- K-4 취소 가능한 shim 스캔, K-3 캐시 (D59, 전후 측정 필수)
- C: `claude`, `gemini`, `copilot`, `qwen`, `cursor`, `aider` adapter (조사 결과 기준, 검증 전 capability = `unverified`)
- **종료 조건:** 합성 stdio 워크로드 테스트(바이너리 1 GiB 왕복 해시 일치, 인자 경계 퍼징, 시그널 14종, 종료 코드 0~255), O-3 장애 주입 18종 중 런타임 관련 전부, Terminal 모드 회귀 0

### Phase 3 — 텔레메트리, API, SDK (D)

- `api.*`, `reservation.*`, `worker.*`, `harness.*`, `placement.probe`, `policy.*`, `telemetry.*`(Host → Harness → Session → Worker path), `provider.*`, `state.resync`
- 느린 구독자 테스트(구독자 100개 중 일부가 읽지 않음 → 스케줄러 tick 지연 없음), `resync_required`
- TS SDK, Python SDK, 각 SDK의 통합 테스트(실제 데몬 상대), API 문서
- **종료 조건:** API 계약 테스트, SDK 테스트, 멱등성·lease·권한 테스트, 이벤트 seq 단조성

### Phase 4 — 하네스 통합과 GUI (E, F)

- T3 Code: Tier A 래퍼 경로 → Tier B runtime backend adapter (통합 브랜치), Resource Monitor 패널
- Orca: 조사 결과에 따른 범위 (Q2)
- 실행 중인 T3 인스턴스와 DB는 건드리지 않는다: 통합 테스트는 **별도로 빌드한 T3 인스턴스**를 격리된 홈·포트로 띄워서 한다
- **종료 조건:** I-6 프로토콜 수준 통합 테스트 목록 전부, GUI 텔레메트리 검증(1 s 갱신, unavailable 표시, 예약·실사용 구분)

### Phase 5 — 실제 호환·벤치마크·장애 복구·독립 리뷰

- Provider별 V-5 검증 → PROVIDER_COMPATIBILITY "검증된 수준" 채움
- 스트레스 9종(O-4), A/B/C 비교, 13개 지표, 반복 3회 이상
- 장시간 스트레스 (K-11, 예: 6시간, 격리 slice)
- 독립 리뷰: 중간 OpenCode, 최종 Astra high. CRITICAL/HIGH 0
- **종료 조건:** Release Gate 항목 중 문서화를 뺀 전부

### Phase 6 — 문서와 릴리스 검증

- README(영어 원본 + 번역 3종, 총 4개 파일), CLI 문서, 설계 문서(INV-6), API·SDK 문서, 통합 예제, 벤치마크 방법론, 호환성 표, 알려진 한계
- 릴리스 검증(v0.1 D39와 같은 항목) → 사용자 최종 승인 → 태그·릴리스

## 4. Release Gate 대응표

| Gate 항목 (N-15) | 증거 |
|---|---|
| 기존 v0.2 명세 필수 요구 완료 | MASTER_SPEC Gate=필수 항목별 테스트 링크 |
| Critical·High 0 | 최종 리뷰 보고서 |
| v0.1 회귀 없음 | v0.1 테스트 전체 + Terminal 모드 smoke |
| 실제 cgroup 검증 | `--ignored` 실 cgroup 테스트 + smoke |
| 필수 provider 호환 (Codex, OpenCode, Claude Code, Gemini CLI, 사용자 정의) | V-5 L1·L2 결과, 실제 호출 장부 (provider당 ≤10, D76) |
| 최선 provider (Copilot, Aider, Cursor, Qwen) | 검증된 항목만 표시, 나머지 `unverified`/BLOCKED (D73) |
| Core 무수정 범용성 | 설정만 L1 + adapter만 L2, Core 경로 diff 0 가드 (D74) |
| Platform Backend 경계 | 가짜 백엔드 Core 테스트, Core `cfg(target_os)` 0 (D71) |
| provider 지원 수준 문서화 | PROVIDER_COMPATIBILITY "검증된 수준" |
| 사용자 정의 CLI | generic adapter L1 테스트 |
| T3 Code·Orca 통합 | I-6 테스트 결과 (Orca는 WSL 안 워커, GUI 불가 시 BLOCKED, D72) |
| GUI 텔레메트리 | Phase 4 검증 |
| 자원 누수·중복 예약 없음 | 장애 주입 불변식 + 장시간 테스트 |
| 장애 복구 | O-3 시나리오 결과 |
| 성능 벤치마크 | V-3·V-4 결과 (측정 커밋·환경 명시) |
| API·SDK 문서 | `docs/v0.2/api/` |
| 알려진 한계 | README Known limits 갱신 |

## 4a. Phase 종료 보고 형식 (D86)

각 Phase가 끝나면 다음을 보고한다: 구현 완료 항목 · 테스트 통과·실패 항목 · BLOCKED 항목 · 새롭게 발견된 설계 문제 · 성능 및 자원 사용량 · 변경된 파일과 commit hash · 남은 Release Gate.

## 5. 위험

| 위험 | 영향 | 대응 |
|---|---|---|
| fd 전달·Pty가 일부 CLI와 맞지 않음 (SP-1, SP-2) | Stdio/Pty 설계 변경 | Phase 0 스파이크로 먼저 확인. 안 되는 CLI는 Terminal 모드로 안내 |
| T3 Code가 실행 파일 경로 설정을 provider 일부에만 제공 | Tier A 범위 축소 | Tier B adapter로 해결, upstream PR은 승인 뒤 |
| Orca가 Windows 프로세스로 에이전트를 띄움 | Linux cgroup 제어 불가 | Q2 결정. WSL 경로만 대상 |
| Gemini·Copilot Linux 설치 필요 | Release Gate 필수 항목(Gemini) BLOCKED | 사용자 승인 받아 사용자 범위 npm 설치 |
| 실제 AI 호출 사용량 | 한도 소진 | Q4 상한, 합성 테스트 우선 |
| 범위가 큼 | 일정 지연 | Phase 종료 조건을 지키고 범위를 줄일 때는 사용자 결정으로 |
| 7.6 GiB 호스트에서 빌드·테스트·워커 동시 실행 | 호스트 메모리 고갈 | 빌드 직렬화, 워커 수 상한, 벤치마크 중 다른 빌드 금지 (v0.1 D36 방식) |

## 후속: 플랫폼 확장 (v0.3 설계 입력, PLATFORM_BACKEND 항목 9·10, 2026-12-11)

- 항목 9: Linux 전용 로직을 backend 경계 뒤로 옮긴다: Docker cgroup probe(`docker.rs`), gate 프로세스 그룹 추적, shim 생성, PTY attach 검증, CLI exec scope 생성(배선 시 trait `exec_in_place` 경유), daemon의 `/proc` identity 읽기.
- 항목 10: macOS 기능 단위: 운영 코드가 `PlatformCapabilities`로 분기(현재 daemon/cli 호출자 0), KillTree 격리 수준 표시(동결 `runtime_model.rs`의 새 capability → v0.3 설계 시 계약 변경), 도메인별 사용량 측정 capability.
- CR-PB1: `apply_limits`/`freeze`/`kill_tree`에 준비된 plan(동의 포함)을 넘기도록 trait 시그니처 변경. trait 경로를 운영에 연결하기 전에 필요(D99).

