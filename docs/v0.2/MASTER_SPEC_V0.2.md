# Vivarium v0.2 통합 명세 (MASTER SPEC)

상태: **요구 사항 목록(구현 중)** · 최초 기준 커밋 `e363c1b` (v0.1 = `bf0d6a3`, tag `v0.1`)

이 문서는 v0.2의 단일 요구 사항 목록이다. 아래 네 가지 출처를 하나로 합쳤다. 기존 요구 사항은 지우거나 줄이지 않았다. 출처끼리 겹치거나 충돌하는 부분은 §3에 해결 방안과 함께 적었다.

| 출처 | 내용 | ID 접두어 |
|---|---|---|
| O | 2026-12-08 "v0.2 Orchestrator Integration" 명세 (원문 보존: `.vivarium-dev/v0.2/00-original-v0.2-spec-2026-12-08.md`) | `O-` |
| DD | `docs/design/vivarium-resource-scheduler.md`에 v0.2로 표시된 항목 | `DD-` |
| K | v0.1에서 넘어온 알려진 한계와 기술 부채 (README Known limits, `.vivarium-dev/EVIDENCE.md`, DECISIONS D37·D38·D40) | `K-` |
| N | 2026-12-09 "v0.2 Universal Agent Runtime Infrastructure" 추가 명세 (원문 보존: `.vivarium-dev/v0.2/01-universal-runtime-addendum-2026-12-09.md`) | `N-` |

관련 문서: [ARCHITECTURE.md](ARCHITECTURE.md) · [PROVIDER_COMPATIBILITY.md](PROVIDER_COMPATIBILITY.md) · [INTEGRATION.md](INTEGRATION.md) · [DECISIONS.md](DECISIONS.md) · [IMPLEMENTATION_PLAN.md](IMPLEMENTATION_PLAN.md)

## 1. 목표

Vivarium을 특정 코딩 CLI용 자원 관리 도구에서 **어떤 AI 에이전트 CLI와 하네스도 쓸 수 있는 실행·자원 관리 인프라**로 넓힌다 (N-0, O-objective).

지켜야 할 원칙은 v0.1 D35에서 그대로 가져온다: Safety, Liveness, Recoverability, Trust Boundary, Low Overhead. 여기에 v0.2 원칙 두 개를 더한다.

- **Provider/Harness 중립:** 새 CLI나 하네스를 붙일 때 Admission, Scheduler, Platform Backend를 고치지 않는다 (N-3).
- **정직한 능력 표시:** 지원하지 않거나 측정할 수 없는 것은 `unsupported` 또는 `unavailable`로 돌려준다. 0이나 성공으로 바꿔 말하지 않는다 (N-3, N-9, O-15).

### 비목표 (v0.2)

- 하네스가 가진 기능을 대신하지 않는다: 모델 선택, 작업 분배, 컨텍스트 관리, 세션 관리, 토큰 집계, git worktree 관리 (N-8).
- SDK 안에 스케줄러를 두지 않는다 (N-7).
- 프로세스 RAM·CPU 상태의 완전한 복원(CRIU 등)은 필수가 아니다 (N-11).
- 논리적 서브에이전트가 한 프로세스를 같이 쓰면 서브에이전트별 OS 자원을 측정할 수 있다고 가정하지 않는다 (N-8).
- OOM 방지 보장, 모든 오케스트레이터와의 호환을 주장하지 않는다 (O-15).

## 2. 요구 사항 목록

각 항목에는 담당 워커(§12 구성: A 스케줄러, B 런타임, C Provider, D API·SDK, E 하네스 통합, F GUI, G 복구·Docker·부채)와 검증 방법을 붙였다. "Gate"는 §15 Release Gate 필수 여부다.

### 2.1 실행 런타임

| ID | 요구 사항 | 출처 | 워커 | Gate |
|---|---|---|---|---|
| R-1 | 실행 백엔드 추상화. Terminal(tmux), Stdio(파이프), Pty 세 모드가 Admission, 예약 회계, 생명주기 상태 기계, generation, 자원 강제, 소유권 검증, 이벤트, 복구를 **공유**한다. 스케줄링 로직을 복제하지 않는다 | O-5, N-5 | B | 필수 |
| R-2 | `vivarium exec --agent <id> --worktree <path> -- <command> [args...]`. tmux 없음. stdin/stdout/stderr 보존, 바이너리 안전, 인자 경계 보존, 셸 보간 없음, 종료 코드와 시그널 의미 보존, 오래 도는 app-server 지원, 스케줄러 로그를 provider stdout에 섞지 않음 | O-6, N-5 | B | 필수 |
| R-3 | 워크로드 코드가 실행되기 **전에** Admission 통과와 cgroup 소속이 끝나 있어야 한다. 시작 경쟁과 관리 밖 자식 프로세스를 막는다 | O-6, N-5 | B | 필수 |
| R-4 | PTY 지원: 대화형 TUI CLI를 tmux 없이 실행. 창 크기 변경, 제어 터미널, ^C 전달 | N-5 | B | 필수 |
| R-5 | Backpressure: 느린 소비자가 데몬이나 스케줄러를 막지 않는다. 출력 중계는 데몬 밖(클라이언트 쪽)에서 한다 | N-5, N-10 | B | 필수 |
| R-6 | 데몬 연결 복구: 실행 중 데몬이 재시작해도 워크로드는 살아 있고, `exec` 클라이언트가 다시 붙는다. 종료 코드는 데몬 재시작 뒤에도 전달된다 | N-5, O-3 | B | 필수 |
| R-7 | 기존 tmux 기반 `run`/`attach`/`ls`/`top`/`stop`/`resume`/`restore`, `init`, `config`의 동작과 출력 호환 유지 | N-1, O-15 | B·전원 | 필수 |
| R-8 | 프로세스 생명주기와 장애 복구: Starting 중 stop/evict, stale generation, 중복 완료, 데몬 크래시 중 예약·프로세스 생성 | O-3, N-1 | B·G | 필수 |

### 2.2 소유권과 cgroup

| ID | 요구 사항 | 출처 | 워커 | Gate |
|---|---|---|---|---|
| S-1 | INV-6 개정: Terminal = SQLite + tmux 메타데이터 + 프로세스 식별자. Stdio/Pty = SQLite + 런타임 소유권 식별자(nonce, generation, boot id, cgroup inode) + 프로세스 식별자(pid + start ticks). pidfd는 데몬 재시작 뒤 영속하지 않는 것으로 취급. PID, cgroup 소속, 호출자가 준 agent id 하나만으로는 소유 증명이 안 된다. 모호하면 관찰 전용 | O-7 | B | 필수 |
| S-2 | 파괴적 작업 전에 대상 워크로드와 종료 경계(cgroup)의 소유권을 확인 | O-7 | B | 필수 |
| S-3 | 설계 문서에 개정 INV-6, 위협 모델, 복구 절차를 반영 | O-7 | PM | 필수 |
| S-4 | systemd/cgroup 위임: 하네스(T3 Code 등)의 scope와 공존 (세부는 PL-1~PL-8). 단일 writer 원칙과 위임 경계 존중, 다른 관리자의 scope에서 프로세스를 임의로 옮기지 않음. 지원하지 않는 구성은 약하게 동작하지 말고 명시적으로 거절 | O-8 | B | 필수 |
| S-5 | 계층, 컨트롤러, 유효 상위 메모리 한도, 위임 권한, 프로세스 배치, 정리 소유권을 Linux와 WSL2에서 검증 | O-8 | B | 필수 |
| S-6 | `vivarium adopt <pid>`: 이미 떠 있는 프로세스를 등록. 소유권 검증을 통과하지 못하면 측정만 | DD | B | 필수 (관찰 전용 범위) |

### 2.2a Placement (cgroup 계층 관리) — 2026-12-09 사용자 승인 (D44 개정)

| ID | 요구 사항 | 출처 | 워커 | Gate |
|---|---|---|---|---|
| PL-1 | 실행 전략을 Placement(Standalone · Nested · Adopt) × Launch(Terminal · InPlaceExec · DaemonSpawn · None) × I/O로 추상화. 특정 하네스 전용 예외 처리 금지. 하네스 **capability**와 실행 시점 cgroup 검사로 전략 선택. T3 Code, Orca, 이후 하네스가 같은 인터페이스를 재사용 | 사용자 2026-12-09 | B | 필수 |
| PL-2 | 상위 cgroup 자원 제한 우회 방지: 워크로드를 하네스 한도 밖으로 옮기지 않음, Vivarium 경계 위 cgroup 파일에 쓰지 않음, admission 도메인 = 모든 유한 한도 조상 | 사용자 2026-12-09 | B·A | 필수 |
| PL-3 | 부모·자식 cgroup 자원 중복 집계 방지: 예약당 accounting node 하나, 서로 조상·자손인 accounting node 금지, 도메인별로 자손 예약만 합산 | 사용자 2026-12-09 | A | 필수 |
| PL-4 | cgroup delegation과 controller 활성화 조건 검증 (v2, 위임 여부, 소유 UID, 유일 프로세스, domain 타입, 컨트롤러 존재·활성화·유지) | 사용자 2026-12-09 | B | 필수 |
| PL-5 | 하네스와 Vivarium의 프로세스 소유권·종료 책임 구분 (전략별 표, `ended_by` 기록) | 사용자 2026-12-09 | B | 필수 |
| PL-6 | 하네스 종료·재시작 시 예약량 정리와 상태 복구 (하네스 lease, `harness_lost`, 긍정 증거로만 해제, resync) | 사용자 2026-12-09 | A·D | 필수 |
| PL-7 | 미지원 환경에서 안전한 실행 거부와 명확한 진단 (진단 코드, 종료 코드 78, `placement.probe`, doctor) | 사용자 2026-12-09 | B | 필수 |
| PL-8 | Adopt 과정에서 기존 프로세스의 자원 사용량과 소유권 재검증 (식별자, 트리, 정확·근사 사용량 구분, 매 tick 재검증) | 사용자 2026-12-09 | B | 필수 |
| PL-9 | GUI 텔레메트리가 Host → Harness → Session → Worker 계층을 표현 (확장 가능한 path 모델) | 사용자 2026-12-09 | D·F | 필수 |

### 2.3 작업 공간과 체크포인트

| ID | 요구 사항 | 출처 | 워커 | Gate |
|---|---|---|---|---|
| W-1 | Vivarium 소유 작업 공간과 외부 소유 작업 공간 구분. 외부 worktree는 자동 삭제·prune·reset·덮어쓰기 금지 | O-9, N-8 | G | 필수 |
| W-2 | 체크포인트와 복구는 작업 공간 소유권과 기존 미커밋 변경을 존중. 사용자 변경을 덮어쓰지 않음 | O-9, N-11 | G | 필수 |
| W-3 | 세 가지 복구를 구분: 작업 파일 복구 / Provider 세션 재개 / 프로세스 상태 복원(필수 아님) | N-11 | G·C | 필수 |
| W-4 | Provider가 세션 재개를 지원하면 연동하고, 지원하지 않으면 작업 파일 보존 후 새 세션 실행 | N-11 | C·G | 필수 |
| W-5 | 턴이 끝날 때마다 자동 체크포인트 (구조화된 턴 종료 신호가 있는 provider에서만) | DD | G·C | 필수 (지원 provider 한정, §3 C5) |

### 2.4 예약 API와 스케줄링

| ID | 요구 사항 | 출처 | 워커 | Gate |
|---|---|---|---|---|
| A-1 | Admission 식 유지: `A - H - \sum_{i=1}^{n} \max(0,\ R_i - U_i) \ge R_{new}` (변수만 보강, 모양 불변) | O-11, v0.1 | A | 필수 |
| A-2 | 예약 API: reserve / claim / cancel / status / release / subscribe. 상태 Requested→Queued→Reserved→Starting→Active→Released와 실패·만료·취소·복구 전이 | O-10 | A·D | 필수 |
| A-3 | 원자적 admission+예약, 고유 예약 식별자, 멱등성, TTL, generation 검증, 취소 의미, 소켓 권한 검증, 재시작 정합, 중복 요청, 만료, 큐·요청 크기 상한 | O-10, N-7 | A·D | 필수 |
| A-4 | `exec`가 기존 예약을 claim할 때 메모리를 두 번 예약하지 않음. 활성 예약은 워크로드 종료나 안전한 정합이 확인될 때까지 해제하지 않음 | O-10 | A | 필수 |
| A-5 | 회계 대상: 가용 메모리, 유효 상위 cgroup 한도, Active·Starting, claim 대기 예약, 빌드, 외부(Docker) 예약, 남은 빌드, 누락·오래된 측정, 동시 예약 요청. 실사용 이중 계산 금지, 바이트 단위 일관, 안전한 산술 | O-11 | A | 필수 |
| A-6 | 과거 사용량 기반 예약량 추정 개선 (v0.1 D23·D24·D26 위에서) | N-6 | A | 필수 (기본 비활성 실험 정책은 제외) |
| A-7 | 동적 Headroom, 압박 기반 동시성 조절: 실험 정책. 벤치마크와 회귀 테스트를 통과하기 전에는 기본 비활성 | N-6, O-11 | A | 선택 (기본 off) |
| A-8 | 대기열 공정성과 기아 방지 (interactive 우선은 유지하되 background 무한 대기 방지) | N-6 | A | 필수 |
| A-9 | CPU·메모리 압박 대응 개선 (v0.1 단계 유지, 회귀 금지) | N-6 | A | 필수 |
| A-10 | 영구적으로 실행 불가능한 대기 작업 처리 (용량이 줄어 들어갈 수 없게 된 예약) | N-6, K | A | 필수 |

### 2.5 Provider

| ID | 요구 사항 | 출처 | 워커 | Gate |
|---|---|---|---|---|
| P-1 | Provider Adapter를 Core에서 분리. 책임: 설치·버전 감지, 실행 명령 구성, 지원 기능 선언, 실행 모드 선택, 환경 변수 전달, 세션 식별, 이벤트 변환, 종료·취소, 지원 복구 방식 선언 | N-3 | C | 필수 |
| P-2 | Capability Negotiation: 지원하지 않는 기능은 `unsupported`, 감지·측정 불가는 `unavailable`, 미검증은 `unverified` | N-3 | C·D | 필수 |
| P-3 | 지원 수준 L1 Generic Runtime / L2 Provider Integration / L3 Harness Integration. 실제 테스트 결과로만 수준을 문서화. 검증되지 않은 provider는 정식 지원으로 표시하지 않음 | N-2, N-15 | C | 필수 |
| P-4 | 우선 대상: Codex CLI, Claude Code, Gemini CLI, OpenCode, GitHub Copilot CLI, Aider, Cursor CLI, Qwen Code, 사용자 정의 CLI. 최신 소스·문서·실행 옵션·통신 방식·세션 복구를 조사하고 없거나 폐기된 기능을 가정하지 않음 | N-2 | C | 필수 (조사 전체, 검증은 P-6) |
| P-5 | 사용자 정의 CLI: 공식 adapter 없이도 L1 기능 사용. **신뢰된 전역 설정에서만 등록** (v0.1 D30 Trust Boundary 유지) | N-4 | C | 필수 |
| P-6 | Release Gate 필수 검증: Claude Code와 Gemini CLI 호환, 사용자 정의 CLI 실행 | N-15 | C | 필수 |
| P-7 | Claude Code·Gemini CLI 상태 훅 (v0.1 README의 "State hooks are planned") | K, DD | C | 필수 (upstream 훅이 있는 경우) |

### 2.6 하네스 API, 텔레메트리, SDK

| ID | 요구 사항 | 출처 | 워커 | Gate |
|---|---|---|---|---|
| H-1 | JSON-RPC 확장: API 버전·capability 조회, 워커 실행 요청, 승인·대기열 관리, 취소·종료, 상태 조회, 자원 정책 설정, 시스템·워커 자원 조회, 이벤트 구독, 세션 ID 매핑, 장애 복구·상태 재동기화 | N-7, O-10 | D | 필수 |
| H-2 | 모든 변경 요청에 소유권 검증과 멱등성 | N-7 | D | 필수 |
| H-3 | TypeScript SDK, Python SDK (얇은 클라이언트, 스케줄러 없음) (**v0.2 미구현**) | N-7 | D | 필수 |
| T-1 | 텔레메트리는 데몬에서만 수집하고 GUI·CLI·하네스가 같은 데이터를 본다 | N-10 | D | 필수 |
| T-2 | 공통 스키마: schema version, timestamp, sequence number, host id, resource scope, worker id, 측정 가능 여부 | N-10 | D | 필수 |
| T-3 | 느리거나 끊긴 구독자가 스케줄러에 영향을 주지 않음. 재연결 뒤 전체 상태 재조회 | N-10 | D | 필수 |
| T-4 | 기존 Unix 소켓 보안 경계(SO_PEERCRED 본인 UID, 0600) 유지 | N-10, O-10 | D | 필수 |
| T-5 | 시스템 지표: CPU, 전체·유효 메모리, 실사용, 가용, 논리 예약 합, swap, memory/cpu/io PSI, build slot. 워커 지표: provider·모델(제공될 때만), worker id, harness session id, 상태, CPU, 메모리, 예약, 상한, peak, 실행·대기 시간, 대기 사유, OOM 횟수, 체크포인트·복구 횟수 | N-9 | D | 필수 |

### 2.7 하네스 통합과 GUI

| ID | 요구 사항 | 출처 | 워커 | Gate |
|---|---|---|---|---|
| I-1 | T3 Code: 실제 소스로 provider 실행 경로와 워커 생명주기를 확인하고 Vivarium을 선택 가능한 Runtime Backend로 연결. 임의 명령 래핑이 된다고 가정하지 않음. 공식 연결점이 있으면 그것을 쓰고, 없으면 버전별 adapter나 최소 upstream 패치 제안 (**v0.2 미구현**) | O-12, N-8 | E | 필수 |
| I-2 | Orca: 같은 방식 | N-8 | E | 필수 (§3 C9 조건) |
| I-3 | 하네스가 가진 worktree·세션을 Vivarium이 중복 생성하거나 삭제하지 않음 | N-8, O-9 | E | 필수 |
| I-4 | 통합은 독립 adapter나 별도 통합 브랜치에서. Upstream 변경과 PR은 사용자 승인 뒤 | N-8 | E | 필수 |
| I-5 | 실행 중인 T3 Code 인스턴스와 DB를 바꾸지 않음 | O-12 | E | 필수 |
| I-6 | T3 Code 통합은 확인된 버전에 대한 프로토콜 수준 통합 테스트(시작, 요청-응답, 스트리밍, stderr, 취소, 정상 종료, 비정상 종료, admission, 강제, worktree 보존, 데몬 복구)를 통과해야 완료 (**v0.2 미구현**) | O-12, O-16 | E | 필수 |
| G-1 | T3 Code·Orca GUI에 실시간 Resource Monitor. 기존 디자인 시스템 유지, 기본 1초 갱신, 측정 불가 값은 unavailable, 예약과 실사용 구분 (**v0.2 미구현**) | N-9 | F | 필수 (§3 C9 조건) |
| G-2 | 화면 구성: 실시간 카운터, CPU·메모리 시계열, 워커별 사용량, 대기열, admission 사유, 압박 상태, 장애·복구 이력, Vivarium 연결 상태, 지원하지 않는 기능 표시 (**v0.2 미구현**) | N-9 | F | 필수 |

### 2.8 v0.1 이관 항목

| ID | 요구 사항 | 출처 | 워커 | Gate |
|---|---|---|---|---|
| K-1 | Docker daemon identity: 소켓 경로가 아니라 daemon ID로 소유 판정 (D40). 원격 daemon, Docker Desktop VM, 교체 daemon의 같은 ID, custom cgroup parent, 복구 pin 뒤 이중 계산 | D40 | G | 필수 |
| K-2 | Docker 잔여 MEDIUM: 읽을 수 없는 `cgroup.events`를 비어 있음으로 취급 (docker.rs의 cgroup.events 처리), 첫 레이아웃만 보는 probe (docker.rs의 레이아웃 probe), dedup 중 일시적 socket 해석 실패로 인한 이중 계산 (docker.rs의 dedup), 재시작 경합 | EVIDENCE | G | 필수 |
| K-3 | WSL PATH shim 스캔 비용 (`/mnt/c` 수천 개 파일, 시작당 ~21 s). 게이트 정책과 실행 파일 해석을 바꾸지 않는 방식으로 (D37 조건 유지) | D37, README | A | 필수 |
| K-4 | 시작 단계 취소 지연: `Starting` 중 stop이 진행 중인 단계(shim 설치 포함)를 끝까지 기다림. shim 스캔을 취소 가능하게 | D38c, README | B | 필수 |
| K-5 | 용량 감소 뒤 남는 예약: 진단은 유지되나 정책 없음 (= A-10) | D38a | A | 필수 |
| K-6 | REVIEW-2 LOW13 잔여: docker.rs·rpc.rs의 kill 뒤 blocking `wait()` | EVIDENCE | G | 필수 |
| K-7 | LOW sys/platform 관련: 시작 시 일시적 marker 읽기 오류가 시작 안 된 pane을 Running으로 올림 | EVIDENCE | G | 필수 |
| K-8 | 설정 저장 TOCTOU(flock 안 쓰는 writer와의 짧은 창), 전역 설정 읽기의 심볼릭 링크 추적·크기 무제한 | EVIDENCE | G | 권장 |
| K-9 | WaitingInput 데스크톱 알림 미구현 | README Known gaps | F | 권장 (GUI 알림으로 대체 가능) |
| K-10 | Idle dev server 감지 미구현 (메모리 대응이 제한에서 바로 축출로) | README Known gaps | A | 권장 |
| K-11 | 장시간 스트레스 테스트 미실시 | README Notice | 리뷰·벤치 | 필수 (§2.9) |
| K-12 | Docker Desktop·원격 Docker 미검증 | README | G | 문서화 (검증 가능 환경이 없으면 BLOCKED로 기록) |
| K-13 | macOS 플랫폼 (설계 문서 "v0.2") | DD | v0.3 | **v0.3로 이관 (D71, 2026-12-10 승인)** |
| K-14 | Platform Backend 경계: 자원 도메인·프로세스 신원·터미널 백엔드를 `vivarium-sys` trait 뒤로, Core는 trait에만 의존, 가짜 백엔드로 Core 테스트, Core에 `cfg(target_os)` 0 | D71 | 필수 | v0.2 |

### 2.9 검증과 릴리스

| ID | 요구 사항 | 출처 |
|---|---|---|
| V-1 | 기준 검증: fmt --check, check, clippy -D warnings, test (빌드 동시성 제한) | O-2, N-13 |
| V-2 | 장애 주입 18개 시나리오 (O-3 목록 전체)와 불변식 8개 | O-3 |
| V-3 | 격리된 합성 부하 스트레스 9개 시나리오. A 비관리 / B v0.1 스케줄러 / C v0.2 실행 구조 비교, O-4 지표 13개 | O-4 |
| V-4 | 합성 부하 테스트와 실제 AI CLI 테스트를 구분. 모델 응답·네트워크 지연을 런타임 오버헤드와 분리해 측정 | N-13 |
| V-5 | Provider 호환성은 실행 성공만으로 완료가 아님: 실행, 입출력, 취소, 종료, 자원 격리, 세션 재개, 장애 복구를 수준별로 검증 | N-13 |
| V-6 | 독립 리뷰(동시성, 자원 회계, 소유권, 데이터 유실, 보안 경계, 장애 복구, 성능 회귀, O-13 목록). 실제 diff를 읽음. CRITICAL/HIGH 0건 | O-13, N-12, N-15 |
| V-7 | 같은 검증에 2~3회 실패한 작업은 PM이 인수하고 설계를 다시 본다 | N-13, O-14 |
| V-8 | 문서: README, CLI 문서, 설계 명세, INV-6, 통합 예제, 벤치마크 방법론, 호환성 표, 알려진 한계, API·SDK 문서 | O-15, N-15 |
| V-9 | 결과를 지어내지 않는다. 플랫폼 제약으로 못 하면 BLOCKED | O-4, v0.1 |
| V-10 | main 병합, upstream PR, 정식 릴리스는 사용자 승인 뒤 | N-16 |

## 3. 충돌·중복 분석과 해결

| # | 내용 | 해결 (제안) |
|---|---|---|
| C1 | O-10 예약 API(reserve/claim/…)와 N-7 하네스 API(워커 실행·대기열·취소)가 겹친다 | **두 층으로 둔다.** 예약 API가 기본 단위이고, `worker.*`는 그 위의 편의 API다 (`worker.start` = reserve + claim + launch를 한 요청으로). 상태 기계는 하나만 둔다 (ARCHITECTURE §4). 둘 다 유지 |
| C2 | O-5는 Terminal/Stdio 두 모드, N-5는 Headless/Interactive/PTY | 실행 모드를 **Terminal(tmux) · Stdio · Pty** 세 가지로 둔다. "Interactive" = Terminal 또는 Pty, "Headless" = Stdio 또는 Pty(하네스가 PTY를 원할 때). 하나의 `ExecutionBackend` enum |
| C3 | O-12/D1은 binaryPath 래퍼(`vivarium exec`)로 T3에 끼우기, N-8은 "선택 가능한 Runtime Backend"와 별도 adapter·upstream PR | **두 단계.** Tier A: upstream 변경 없는 래퍼 경로(이미 설정으로 가능한 곳만). Tier B: 하네스 안의 정식 Runtime Backend adapter (별도 통합 브랜치, upstream PR은 사용자 승인 뒤). Tier A가 Tier B의 기반 |
| C4 | 설계 문서는 macOS를 v0.2로 적었고, N은 macOS를 언급하지 않는다. N의 범위만으로도 크다 | **삭제하지 않고 사용자 결정으로 올린다.** 권장안: v0.2에서는 Platform Backend 경계를 macOS가 들어올 수 있게 정리하고(코드 구조), macOS 백엔드 구현과 검증은 v0.3로 옮긴다. 승인 전까지 MASTER SPEC에는 K-13으로 남긴다 |
| C5 | DD "턴마다 자동 체크포인트"와 N-11 체크포인트·복구 | 합친다. 자동 체크포인트는 provider adapter가 **구조화된 턴 종료 신호**(hook, stream event)를 선언한 경우에만 켠다. 신호가 없는 provider는 축출 직전 체크포인트(v0.1)만. 외부 소유 worktree에서는 사용자 브랜치·인덱스·작업 트리를 건드리지 않는 기존 방식(커밋 객체만 생성)을 유지 |
| C6 | DD `adopt <pid>`와 N-8 "하네스 세션을 중복 생성하지 않음" | adopt는 **관찰 전용**으로 정의한다: 이미 떠 있는 하네스 프로세스(예: 공유 app-server)를 측정·표시만 하고 신호를 보내지 않는다. 소유권 3요소가 맞을 때만 제어로 승격 (S-1) |
| C7 | O-11 "근거 없는 새 휴리스틱 금지" vs N-6 "동적 Headroom, 압박 기반 동시성 조절" | 같은 방향이다. 둘 다 **실험 정책, 기본 off, 벤치마크+회귀 통과 뒤에만 기본값 변경 제안** |
| C8 | O-8 "다른 관리자의 scope에서 프로세스를 옮기지 않음" vs N-5 "실행 전에 admission과 격리 완료" | 양립한다. **(개정, 사용자 승인)** 처음 안(데몬이 별도 scope에서 생성)은 T3 Code가 이미 provider마다 위임 scope와 slice 한도를 두는 것이 확인되어 버렸다 — 그 안은 하네스 한도를 벗어난다. 대신 Placement 추상화(PL-1): 호출자가 위임 cgroup의 payload면 그 **안에** 하위 cgroup을 만들고(Nested), 위임이 아니면 상한 있는 조상이 없을 때만 Vivarium scope로(Standalone), 그 밖은 거절. 어느 경우에도 하네스 scope에서 프로세스를 빼내지 않는다 |
| C9 | N-8/N-9는 Orca GUI 통합을 요구하지만, Orca는 Windows 쪽에서 실행되는 앱일 수 있다 (`orca-ide` 1.4.266, Windows 관리 CLI). Vivarium은 Linux 프로세스만 제어한다 | 조사 결과([INTEGRATION.md](INTEGRATION.md) §Orca)에 따라 판정한다. Orca가 WSL 안의 프로세스를 띄우는 경로만 L3 대상으로 하고, Windows 쪽 프로세스는 `unsupported`로 표시. 소스나 확장 지점이 없어 GUI를 넣을 수 없으면 BLOCKED로 기록하고 사용자 결정 |
| C10 | O-0 컨텍스트 문서(`.vivarium-dev/`, 커밋 금지)와 N-16 "MASTER_SPEC·ARCHITECTURE·… 작성" | 공개 설계 문서는 `docs/v0.2/`(커밋 대상), 작업 기록은 `.vivarium-dev/`(커밋 안 함). DECISIONS는 v0.2 공개 결정만 `docs/v0.2/DECISIONS.md`, 내부 결정 로그는 기존 `.vivarium-dev/DECISIONS.md`에 계속 |
| C11 | v0.1 D16 "설정 변경은 실행 중 에이전트에 적용하지 않음" vs N-7 "자원 정책 설정" API | 양립한다. `policy.set`은 **다음 admission부터** 적용하고 실행 중 워커의 한도는 바꾸지 않는다. 워커 단위 한도 변경은 v0.2 범위 밖 (명시) |
| C12 | v0.1 D30 저장소 설정 신뢰 경계 vs N-4 사용자 정의 provider와 N-7 정책 API | provider 정의(`command`, `args`, hooks)는 전역 설정에서만. API로 provider를 등록하지 못한다 (정책 API는 기존 신뢰 계층과 같은 권한: 본인 UID 소켓 = 전역 설정 작성자와 같은 신뢰 수준). 저장소 설정은 v0.1과 같은 tighten-only |
| C13 | N-4 예시의 `[providers.custom]`과 기존 `[agents.<name>]` (`cmd`, `hooks`, 자원 키) | 새 테이블을 만들지 않는다. **`[agents.<name>]`을 확장**해 `adapter`, `args`, `mode` 키를 더한다. `cmd`는 그대로 받는다 (하위 호환). ARCHITECTURE §6 |

## 4. 사용자 결정 (2026-12-10 승인, DECISIONS D71~D76)

아래 네 질문은 모두 답을 받았다. 원래 질문은 기록으로 남긴다.


1. **macOS (C4):** v0.2 Release Gate에서 빼고 v0.3로 옮겨도 되는가?
2. **Orca (C9):** Orca가 Windows 앱이고 확장 지점이 없으면, Orca 통합을 "WSL 쪽 워커 실행 제어 + GUI는 BLOCKED"로 줄여도 되는가?
3. **Release Gate의 provider 범위:** 필수는 Codex·OpenCode·Claude Code·Gemini CLI·사용자 정의 CLI (D73). 나머지(Copilot, Aider, Cursor, Qwen)는 "조사 + 검증된 만큼 L1/L2 표시"로 두는 안.
4. **실제 AI CLI 테스트 비용:** 실제 provider 호출은 사용량을 쓴다. 테스트 계정과 호출 상한(예: provider당 짧은 프롬프트 N회)을 정해 주어야 한다.
