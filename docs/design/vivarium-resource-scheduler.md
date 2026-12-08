# VIVARIUM. 리소스 스케줄러 설계 문서

2026년 12월 7일 · @안호영

## 개요

Vivarium은 여러 코딩 CLI 에이전트가 한 머신을 같이 쓸 때 머신이 버티도록 실행 허용, 제한, 축출을 맡는 리소스 인지 런타임(resource-aware runtime)이다. 한 줄로 말하면 "AI coding agents share your machine without exhausting it."

**문제.** 모델 추론은 클라우드에서 돌지만 빌드, 의존성 설치, 테스트, dev server는 로컬에서 돈다. 16GB 머신에서 에이전트가 3개를 넘으면 OOM이나 시스템 프리즈가 반복해서 보고된다.

**포지셔닝.** 명령 단위 작업 큐(aq, qex)보다 한 층 아래에서 에이전트 프로세스의 생명주기 전체를 맡는다. 실행, 소유권 판정, 제한, 종료, 작업물 보존이 모두 여기에 들어간다. 벤치마크로 입증할 것은 세 가지다.

1. 에이전트가 협조하지 않아도(MCP 연동이나 지시 없이) 리소스를 제어한다.
2. 시스템 응답성을 지키면서 가능한 한 많은 작업을 처리한다.
3. 리소스 부족으로 종료돼도 사용자 작업물은 잃지 않는다.

**기존 ework 레포와의 관계.** 새 프로젝트가 아니라 Duioolllll/ework의 방향 전환이다. 현재 레포는 S2 웹 터미널을 동결했고, S3 소유권·자원 실험은 2026-10-07에 dummy runtime으로 착수했지만 종료 조건은 아직 못 채웠다. 이 문서는 남은 S3 실험과 v0.1 범위를 정한다. AI 구현 가이드의 INV-6(DB, tmux metadata, /proc 3중 일치 소유권과 후손 전체 단위 종료), 종료 절차, 데몬 장애 복구 원칙은 그대로 이어받는다.

| 항목 | 기존 ework (가이드 v3) | 이 설계 |
|---|---|---|
| 핵심 목적 | 워커 실행 환경과 작업 공간 관리 | 리소스 안전과 프로세스 소유권 |
| 플랫폼 | Linux, WSL2 | v0.1은 Linux와 WSL2, macOS는 v0.2 이후 |
| 에이전트 | Codex, OpenCode | Codex, OpenCode 먼저. Claude Code와 Gemini CLI는 훅 조사 후 추가 |
| 인터페이스 | 웹 터미널 (S2, 동결) | CLI, TUI, Unix 소켓 API. 웹 터미널은 동결 상태 유지 |
| cgroup v2 | S3 선택 실험 | Linux의 핵심 제어 수단. 쓸 수 없으면 프로세스 그룹으로 대체 |
| 구현 언어 | Rust (crates/, S4 이후) | Rust |

## 목표 (v0.1)

1. 16GB Linux/WSL2 머신에서 에이전트 6개를 동시에 요청해도 호스트 OOM과 시스템 프리즈가 0회다.
2. 메모리 압박이 오면 사람 개입 없이 새 실행을 막고, 사용량을 제한하고, 필요하면 축출한다. 축출된 작업은 대기열로 돌아간다.
3. 소유권이 3중 일치로 확인된 프로세스만 제어한다. 종료 뒤 남은 후손 프로세스는 0개다.
4. 에이전트의 상태, 리소스 사용량, 멈춘 이유를 한 화면에서 본다.

## 비목표

- 칸반, diff 리뷰, PR 생성 UI
- 모델 컨텍스트 최적화, 모델 간 인계 (v0.3)
- 비용 예산과 정책 엔진 (Omnigent 같은 meta-harness 영역)
- Docker 컨테이너 내부 제어. 외부 리소스로 분류하고 예약만 한다
- macOS (v0.2), Windows 네이티브, 팀 서버 (v0.3 이후)

## 시장 근거와 차별점

에이전트용 리소스 스케줄러는 이미 여러 오픈소스가 있다. 그래서 Vivarium은 기능이 있느냐가 아니라 얼마나 깊이 제어하는지, 실측 성능이 어떤지로 차별화해야 한다. 아래 표는 2026-12-07에 각 README를 직접 읽고 정리했다. 소스코드나 실제 성능은 확인하지 않았다.

| 프로젝트 | 제어 방식 | 플랫폼 | Vivarium과 겹치는 점 / 다른 점 |
|---|---|---|---|
| aq | 명령을 제출받아 대기열에 넣고 systemd와 cgroup v2로 메모리, CPU, 실행 시간을 제한. 이름 붙은 작업의 메모리·시간 학습, Docker 예약, MCP, 에이전트 스킬 | Linux 전용 (systemd 254+) | 가장 직접적인 경쟁자. 다만 명령 단위라 에이전트 프로세스 자체는 관리하지 않음 |
| FIREFIGHTER | 에이전트가 CLI나 MCP로 무거운 작업을 넘기는 방식. 사용자 몫을 항상 남겨 두고, 작업을 일시정지하거나 대기열로 되돌림. GPU·VRAM 포함 | Windows, macOS, Linux | 동적 압박 대응의 직접 경쟁자. setup이 에이전트에 지시를 넣는 협조형 |
| qex | 여러 에이전트와 하네스가 같이 쓰는 단일 리소스 스케줄러. 작업을 제출받아 자원이 맞는 것만 실행 (Rust) | 크레이트 배포 | admission 방식 비교 대상 |
| Rota | CPU, 메모리, GPU를 줄 세우는 로컬 gatekeeper. 사용자 우선 (Go, SQLite) | macOS 14+, Linux | 협조형 게이트 |
| Agent Guard | 래퍼나 지시 없이 프로세스 커넥터로 Codex·Claude 워크로드를 잡아 cgroup으로 제한 | Linux (systemd 255+) | 비협조형 제어는 이미 있음. 대기열과 축출은 README에서 확인되지 않음 |
| Cordon | 도구 호출 단위로 측정·제한 | 측정은 3개 OS, 제한은 Linux와 Windows (macOS는 권고만) | 측정 단위 비교 대상 |

병렬 실행 UI 쪽(Claude Squad, Orca, Conductor, Vibe Kanban)과 벤더 기본 기능(Claude Code Agent Teams, Codex 서브에이전트)은 에이전트 수를 늘리는 쪽이라, Vivarium이 필요해지는 상황을 만든다. Vibe Kanban의 폐업과 Conductor의 Meta 합류는 이 분야 사용자가 잘 결제하지 않는다는 근거다.

리소스 문제의 근거: 16GB Mac에서의 Cursor OOM 보고, Codex 멀티 에이전트 메모리 부족 이슈, Vercel의 빌드·테스트 원격 오프로드, AgentCgroup 논문.

### 입증해야 할 차별점 (지금은 설계상 주장일 뿐이다)

1. **에이전트 단위 제어를 한 런타임에서.** 비협조형 제한(Agent Guard)과 admission·대기열(aq, qex), 축출 후 재실행을 하나로 묶는다. 판정 근거는 3중 일치 소유권이다.
2. **작업물 보존.** 축출하기 전에 worktree 스냅샷을 남기고, 사용자 변경을 덮어쓰지 않는다.
3. **실측 비교.** 같은 워크로드로 aq, qex, FIREFIGHTER와 나란히 돌린 벤치마크를 공개한다 (MVP 절).

## 아키텍처

Vivarium은 사용자 단위 데몬 하나와 얇은 CLI로 구성된다. 에이전트는 각자 tmux 세션, worktree, cgroup scope를 하나씩 가진다. 차별점은 Enforcer · Build Gate다.

위에서는 CLI, 오케스트레이터, 에이전트 훅이 같은 소켓으로 데몬에 요청한다. 아래로는 데몬이 각 에이전트를 실행하고, 측정하고, 멈춘다.

### 요청 흐름 (`vivarium run codex`)

1. CLI가 소켓으로 실행을 요청한다.
2. Admission이 Monitor의 현재 사용량과 이력 추정치를 비교해 바로 실행할지, 대기열에 넣을지 정한다.
3. 허용되면 worktree, cgroup scope, tmux 세션을 만들고 PATH shim과 훅을 설치한 뒤 에이전트를 띄운다.
4. 실행 중에는 Detector가 상태를 갱신하고, 무거운 명령은 shim을 거쳐 Build Gate의 토큰을 받아야 실행된다.
5. Monitor가 압박 단계를 올리면 Enforcer가 상태를 보고 압박 유형에 따라 제한할 대상이나 축출할 대상을 고른다. 메모리 압박에는 freeze를 쓰지 않는다.

## 핵심 설계: 리소스 스케줄링

CPU 압박과 메모리 압박은 서로 다른 수단으로 다룬다. SIGSTOP이나 cgroup.freeze는 CPU 사용을 멈추지만, 이미 할당된 메모리는 돌려주지 않는다. 그래서 메모리 압박에는 freeze를 쓰지 않는다. 스케줄링 단위는 에이전트가 띄운 프로세스 트리 전체이고, 제어 대상은 소유권이 3중 일치로 확인된 프로세스만이다.

### 리소스 측정

- **Linux/WSL2:** 에이전트마다 cgroup v2 scope(`vivarium.slice/agent-<id>.scope`)를 만들고 `memory.current`, `memory.peak`, `cpu.stat`, `/proc/pressure/*`(PSI)를 1초마다 읽는다. WSL2에서 PSI 읽기와 memory·pids 위임은 2026-10-07 S3 프로브로 확인됐다. io 위임과 `memory.reclaim` 같은 나머지는 S3 플랫폼 체크에서 확인한다. 쓸 수 없으면 프로세스 그룹과 /proc 합산으로 대체하고, 값이 없는 지표는 0이 아니라 unavailable로 표시한다.
- **macOS (v0.2):** 사용률 대신 시스템 메모리 압박 수준을 기준으로 삼는다. macOS는 압축 메모리, 스왑, 캐시를 합쳐서 압박을 판단하기 때문이다. 강제 수단은 Linux보다 약하다고 문서에 분명히 적는다.
- **명령별 이력:** 에이전트 단위뿐 아니라 명령 시그니처(정규화한 명령과 레포) 단위로 최대 메모리와 CPU 시간의 p90을 저장한다. git status와 next build에 같은 예약량을 걸지 않기 위해서다.

### 실행 허용 (admission control)

현재 가용 메모리에서 보호 여유와 각 작업의 아직 사용하지 않은 예약분을 뺀 뒤, 남은 양이 새 작업의 예상량 이상일 때만 실행한다. 이미 쓰는 메모리를 두 번 빼는 일을 막기 위해 "현재 사용량"과 "앞으로 더 쓸 양"을 나눠 계산한다.

A - H - \sum_{i=1}^{n} \max(0,\ R_i - U_i) \ge R_{new}

| 변수 | 의미 | 얻는 곳 |
|---|---|---|
| A | 유효 가용 메모리 | `MemAvailable`과 cgroup 여유 중 작은 값. `vivarium.slice`에서 cgroup 계층의 루트까지 올라가며 각 cgroup에서 유한한 `memory.max`와 `memory.high` 중 낮은 한도에서 그 cgroup의 `memory.current`를 뺀다. 남은 여유가 가장 작은 cgroup을 사용한다. |
| H | 시스템 보호 여유 | 기본 RAM의 15%. 동적 여유를 켜면 `max(최소 여유, headroom × RAM) + pressure_beta × RAM × P`를 사용한다. P는 메모리 PSI `some avg10`을 100으로 나눈 뒤 0~1로 제한한 값이다. |
| Rᵢ | 시작 중이거나 실행 중인 에이전트, 빌드, Docker 컨테이너 i의 예약량 | 에이전트와 빌드는 명령 이력으로 추정한다. 종료 후 프로세스가 남은 빌드는 실측값이 있으면 그만큼 예약한다. Docker 컨테이너는 설정된 추정량을 쓴다. |
| Uᵢ | 예약 i의 현재 사용량 | 시작 중인 에이전트는 0, 위임된 에이전트와 빌드는 `memory.current`, Docker 컨테이너는 `docker stats`를 사용한다. 실측값이 없으면 0으로 계산한다. |
| R_new | 새 에이전트나 빌드의 예약량 | 기본은 명령 이력의 p90이며 이력이 없으면 1.5GB를 쓴다. `estimate_quantile`로 분위수를 바꾸고, `estimate_gamma`를 곱한 뒤 `estimate_min_mb`를 하한으로 적용할 수 있다. 이력이 없으면 분위수 대신 기본 추정량을 사용한다. |

동적 여유와 추정량 보정은 기본 설정에서 꺼져 있다. 계수는 실제 워크로드로 검증되지 않았다. 데몬 전체에 적용하는 보호 여유는 전역 설정에서 읽는다. `vivarium doctor`와 실행 허용 이벤트에서 A를 결정한 한도를 확인할 수 있다.

- **예시:** `MemAvailable`이 A를 결정하는 16GB 머신에서 OS와 기타 작업이 4GB를 쓰고 보호 여유가 15%라면 할당 가능한 양은 12 − 2.4 = 9.6GB다. 에이전트당 2.5GB를 예약하면 6개 요청 중 3개는 실행되고 3개는 대기한다.
- **동시 결정 경합:** admission은 데몬 안에서 한 번에 하나씩 처리한다. 허용하자마자 R_new를 예약으로 잡아(U = 0으로 합산에 포함) 다음 결정에 반영한다.
- **우선순위:** interactive(사용자가 보고 있는 세션)가 background보다 먼저 실행되고, 축출은 가장 나중에 당한다.
- **하드 상한:** 에이전트마다 memory.max를 Rᵢ의 2배(설정 가능)로 건다. 폭주하는 에이전트 하나가 호스트 전체 OOM을 일으키지 않고, 그 에이전트의 cgroup 안에서만 OOM이 나게 하려는 것이다. 보고서에서도 호스트 OOM과 작업 내부 OOM을 구분한다.

### 빌드 게이트

npm/pnpm install, build, test, cargo 같은 무거운 명령은 PATH shim을 거쳐 `vivarium gate`가 실행한다. 실행하려면 두 가지 조건을 모두 만족해야 한다. 동시 실행 토큰(기본 `max(1, cores / 4)`)이 남아 있어야 하고, 명령별 예상 메모리로 계산한 admission 식도 통과해야 한다.

- **안전 조건은 절대 건너뛰지 않는다 (fail-open 없음).** 대기 시간이 끝났다고 그냥 실행하면, 기다리던 에이전트들이 한꺼번에 실행돼 오히려 폭주를 일으킨다.
- **시간 초과 처리:** `max_wait_s`(기본 90초)를 넘기면 종료 코드 75(EX_TEMPFAIL)로 재시도 가능한 오류를 돌려준다. stderr에는 "vivarium: 메모리 부족으로 대기 시간 초과. 같은 명령을 다시 실행하면 순번이 유지됩니다 (현재 3번째)."처럼 남은 순번을 알려준다.
- **재시도 폭주 방지:** 같은 명령과 같은 worktree에서 다시 요청하면 새 요청이 아니라 기존 순번을 이어받는다.

### 외부 리소스 (Docker 등)

docker build나 docker run이 띄우는 컨테이너는 dockerd 소속이라 에이전트 cgroup의 후손이 아니다. v0.1은 Docker를 제어한다고 주장하지 않는다. 대신 이런 명령을 외부 리소스로 분류하고, 설정이나 이력에서 가져온 예약량을 admission에서 빼기만 한다. 공유 tmux 서버나 adopt로 등록한 기존 프로세스도 3중 일치를 통과하지 못하면 측정만 하고 제어하지 않는다.

### 압박 유형별 대응

| 압박 유형 | 신호 | 대응 (순서대로) |
|---|---|---|
| 메모리 | MemAvailable, PSI memory some/full | 1) 새 실행과 게이트 차단 → 2) background 에이전트의 memory.high를 현재 사용량 근처로 낮춰 증가를 막고, memory.reclaim(커널 5.19+)으로 회수 요청 → 3) 유휴 dev server 종료 → 4) 축출 |
| CPU | PSI cpu some, load | cpu.weight 낮춤 → cpu.max 쿼터 → background 자식 프로세스 freeze |
| 디스크 I/O | PSI io | io.weight 낮춤, 게이트 토큰 줄임 |
| Swap | swap 증가율 | 새 실행 제한, 계속되면 메모리 단계로 올림 |

- **축출 대상 고르기:** background 에이전트 중 Idle이나 WaitingInput 상태인 것을 먼저 고르고, 그다음은 메모리를 많이 쓰는 순서다. interactive는 마지막이다.
- **축출 절차:** 먼저 worktree 스냅샷을 만든다. 그다음 기존 가이드의 종료 절차(graceful → grace → SIGTERM → 후손 재확인 → SIGKILL 또는 cgroup.kill → 재확인)를 따른다. 종료한 작업은 Evicted 상태로 대기열에 돌아간다.
- **재개 조건:** 메모리 쪽은 "얼마나 오래 Green이었나"가 아니라 admission 식으로 판단한다. 축출된 작업도 새 요청과 같은 식을 통과해야 다시 실행된다. 메모리에는 freeze를 쓰지 않으므로 "메모리가 회수되지 않아 영원히 깨어나지 못하는" 교착이 생기지 않는다. CPU freeze는 PSI cpu가 임계치 아래로 30초 동안 유지되면 풀어준다.
- **freeze 주의:** 모델 응답을 스트리밍하고 있는 에이전트 본체를 멈추면 API 연결이 끊길 수 있다. 그래서 CPU freeze도 자식 프로세스(빌드, 테스트)에만 건다. 예외는 본체가 Idle이나 WaitingInput 상태일 때뿐이다.

## 에이전트 상태 감지와 관측성

상태는 세 가지 신호를 신뢰도 순서로 합쳐서 판정한다. 에이전트 자체 훅이 있으면 그걸 우선하고, 없으면 tmux 출력과 프로세스 지표로 추정한다. 스케줄러는 이 상태를 보고 CPU freeze나 축출 대상을 고른다.

1. **에이전트 훅 (가장 신뢰도 높음):** Codex는 notify 설정에서 `vivarium event`를 호출한다. Claude Code는 훅 조사를 마친 뒤 Stop, Notification 이벤트로 연결한다.
2. **tmux 출력:** 2초마다 capture-pane으로 에이전트별 패턴(승인 프롬프트, 에러 문자열)을 찾고, 출력이 멈춘 시간을 잰다.
3. **프로세스 지표:** 프로세스 트리의 CPU 사용률, 자식 프로세스 수, 네트워크 소켓 활동.

| 상태 | 판정 신호 | 스케줄러 취급 |
|---|---|---|
| Queued | admission 대기 | 아직 시작 전 |
| Running | 출력이 계속 나오거나 CPU 사용 중 | 본체 freeze 금지, 축출은 마지막 순위 |
| Gated | 빌드 게이트에서 대기 | 대기 시간과 순번 집계 |
| WaitingInput | 훅 알림 또는 승인 프롬프트 패턴 | 사용자에게 알림, 축출 우선 후보 |
| Idle | 훅 Stop 이후 입력 없음 | 축출 1순위 후보 |
| Throttled | CPU 압박으로 자식 프로세스 freeze, 또는 memory.high로 제한 중 | 압박이 풀리면 해제. 메모리는 freeze로 돌아오지 않음 |
| Evicted | 메모리 압박으로 종료되고 대기열로 복귀 | admission을 통과하면 재실행 |
| Error | 종료 코드 ≠ 0 또는 에러 패턴 반복 | 복구 절차로 이동 |
| Done | 사용자가 완료 처리하거나 세션 종료 | worktree 보존 |

**지표 (에이전트별):** 메모리(memory.current, memory.peak), CPU %, 자식 프로세스 수, 게이트 대기 시간, 제한·축출 횟수와 사유, 상태별 체류 시간. 측정할 수 없는 값은 unavailable로 표시한다.

**보여주는 곳:**

- `vivarium top`: 에이전트별 상태, 메모리, CPU, 압박 유형, 멈춘 이유를 보여주는 TUI
- `vivarium events --follow`: JSONL 이벤트 스트림. 다른 오케스트레이터가 이걸 읽어 연동한다
- WaitingInput으로 바뀌면 데스크톱 알림
- Prometheus /metrics는 팀 서버 단계(v0.3 이후)

## 격리, 체크포인트, 복구

Git 체크포인트가 복구하는 것은 파일 상태뿐이고, 프로세스는 복구하지 못한다. 기본 동작은 항상 최신 작업 트리를 그대로 두는 것이고, 과거 시점으로 되돌리는 건 사용자가 명시적으로 요청할 때만 한다. 자동으로 되돌리면 마지막 스냅샷 이후 작업물을 잃을 수 있기 때문이다.

### 격리

- 에이전트마다 git worktree(`.vivarium/worktrees/<id>`)와 브랜치 `vivarium/<id>`를 만든다.
- git이 추적하지 않는 파일은 설정한 목록(`copy_untracked`, 예: .env)만 복사한다.
- pnpm store나 cargo registry 같은 패키지 캐시는 공유한다. 빌드 산출물 디렉터리(target/, .next/)는 동시에 쓰면 서로 깨뜨리므로 공유하지 않는다.

### 스냅샷

- v0.1: 축출 직전에만 스냅샷을 하나 만든다. 리소스 부족으로 종료돼도 작업물을 보존한다는 목표에 딱 필요한 만큼만 넣는다.
- v0.2: 에이전트 턴이 끝날 때마다 자동으로 체크포인트를 만든다.
- 스냅샷은 `git stash create`와 같은 방식으로 커밋 객체만 만들어 `refs/vivarium/<id>/cp-<n>`에 저장한다. 사용자 브랜치 히스토리나 작업 트리는 건드리지 않는다.

### 복구되는 것과 안 되는 것

| 복구됨 | 복구되지 않음 |
|---|---|
| git이 추적하는 파일과, 스냅샷에 포함한 추적 안 된 파일 | 모델 세션 내부 상태, 실행 중이던 테스트, 백그라운드 프로세스, 데이터베이스 변경, 외부 API 호출 결과, 스냅샷에서 빠진 추적 안 된 파일 |

### 명령의 의미

- `vivarium resume <id>` (기본): 현재 작업 트리를 그대로 두고 에이전트를 다시 띄운다. 축출된 작업이 admission을 통과하면 이 동작이 실행된다.
- `vivarium restore <id> --cp <n>`: 지정한 스냅샷으로 작업 트리를 되돌린다. 되돌리기 전에 현재 상태를 새 스냅샷으로 자동 보관하고, --cp를 생략하면 실행하지 않는다.

### 파일 기반 상태 인계 (v0.3)

모델끼리 컨텍스트를 직접 옮기지 않는다. 대신 `.vivarium/handoff.md` 한 파일(Task, Done, Next, State)을 표준으로 정하고, 어떤 에이전트든 시작할 때 이 파일을 읽게 한다. 리소스 안전성을 입증하는 데 필요하지 않아서 v0.3으로 미룬다.

## 인터페이스

모든 기능은 CLI와 로컬 Unix 소켓 API(`$XDG_RUNTIME_DIR/vivarium.sock`, JSON-RPC)로 제공한다. 오케스트레이터는 같은 소켓에 연결해 에이전트를 띄우고 이벤트를 받는다. 기존 가이드의 원칙에 따라, 사용자에게 내부 session이나 PID를 직접 다루게 하는 명령은 만들지 않는다.

### CLI

| 명령 | 하는 일 | 출시 |
|---|---|---|
| `vivarium daemon` | 데몬 실행 (systemd user unit으로 자동 시작) | v0.1 |
| `vivarium run <agent> [--prio interactive\|background]` | admission 검사 후 worktree, cgroup scope, tmux 세션을 만들고 에이전트 실행 | v0.1 |
| `vivarium ls` / `vivarium top` | 에이전트 목록 / 실시간 TUI (멈춘 이유 포함) | v0.1 |
| `vivarium attach <id>` | 해당 tmux 세션에 접속 | v0.1 |
| `vivarium gate --class build -- <cmd>` | 토큰과 메모리 admission을 통과한 뒤 명령 실행. 시간 초과 시 종료 코드 75 (shim이 호출) | v0.1 |
| `vivarium event <type>` | 에이전트 훅에서 상태 이벤트 전달 | v0.1 |
| `vivarium events --follow` | JSONL 이벤트 스트림 | v0.1 |
| `vivarium stop <id>` | 종료 절차로 에이전트와 후손 전체를 종료하고 남은 프로세스를 재확인 | v0.1 |
| `vivarium resume <id>` | 현재 작업 트리를 유지한 채 다시 실행 | v0.1 |
| `vivarium restore <id> --cp <n>` | 현재 상태를 보관한 뒤 지정한 스냅샷으로 되돌림 | v0.1 |
| `vivarium doctor` | cgroup 위임, PSI, memory.reclaim 지원, tmux, git 상태 점검 | v0.1 |
| `vivarium adopt <pid>` | 이미 떠 있는 프로세스를 등록. 3중 일치를 통과하지 못하면 측정만 | v0.2 |

### 설정 파일

`~/.config/vivarium/vivarium.toml`, 레포별 `.vivarium/vivarium.toml`이 덮어씀.

```toml
[admission]
headroom = 0.15              # H: 항상 비워 둘 RAM 비율
dynamic_headroom = false
headroom_min_mb = 0
pressure_beta = 0.0
default_estimate_mb = 1500   # 이력이 없을 때 R
estimate_quantile = 0.90
estimate_gamma = 1.0
estimate_min_mb = 0
max_agents = 8
hard_limit_factor = 2.0      # memory.max = R x 2

[pressure.memory]
psi_some_avg10 = 10          # 새 실행 차단
psi_full_avg10 = 5           # 축출 시작

[pressure.cpu]
psi_some_avg10 = 40          # 자식 프로세스 freeze
thaw_after_s = 30

[gate.build]
tokens = "auto"              # max(1, cores/4)
max_wait_s = 90
timeout_policy = "retryable" # 종료 코드 75
fail_open = false
match = ["npm install", "pnpm install", "* build", "* test", "cargo *"]

[external.docker]
match = ["docker build *", "docker run *", "docker compose *"]
reserve_mb = 2048            # 제어하지 않고 예약만

[agents.codex]
cmd = "codex"
hooks = "codex-notify"

[worktree]
copy_untracked = [".env", ".env.local"]
```

### 이벤트 형식 (JSONL)

```json
{"ts":"2026-12-07T10:52:03+09:00","agent":"a3f2","type":"state","from":"Running","to":"Evicted","reason":"memory_psi_full","mem_mb":2140,"snapshot":"cp-1"}
```

### 연동 방식

- **에이전트:** `vivarium run`이 에이전트 셸의 PATH 앞에 shim 디렉터리를 넣고, worktree 로컬 설정에만 훅을 추가한다. 기존 가이드 원칙대로 사용자의 공급자 설정은 자동으로 바꾸지 않는다.
- **오케스트레이터 (v0.2):** Claude Squad 같은 도구가 에이전트 실행 명령을 `vivarium run`으로 감싸거나, 이미 떠 있는 프로세스를 adopt로 등록한다.

## MVP 범위와 일정

v0.1은 리소스 안전성과 프로세스 소유권을 입증하는 데 직접 필요한 것만 담는다. 첫 검증 플랫폼은 Linux/WSL2, 구현 언어는 Rust다. 작업 순서는 기존 가이드의 단계를 따른다. 먼저 S3에서 스크립트와 작은 프로토타입으로 가정을 검증하고, 그 결과를 계약으로 삼아 v0.1을 Rust로 다시 쓴다.

| 기능 | 출시 |
|---|---|
| 리소스 측정 (cgroup v2, PSI, 명령별 이력) | v0.1 |
| 프로세스 소유권 3중 검증, 후손 전체 종료 | v0.1 |
| CPU·RAM admission과 대기열 | v0.1 |
| 빌드 게이트 (fail-open 없음) | v0.1 |
| 압박 유형별 대응과 축출, 축출 직전 스냅샷 | v0.1 |
| TUI와 이벤트 API | v0.1 |
| 기존 오케스트레이터 연동, adopt | v0.2 |
| 자동 체크포인트, macOS | v0.2 |
| 모델 간 인계 | v0.3 |
| 팀 서버 | v0.3 이후 |

### S3 실험 (기존 가이드 S3 목록을 이 설계에 맞춰 확장)

- [x] WSL2에서 `probe_vivarium.py --functional`을 실행하고, 결과를 `docs/spike-results/s3/`에 저장한 뒤 설계 분기를 반영 (S3 플랫폼 체크 절). 2026-12-07 완료, 필수 항목 FAIL 0건, 분기는 "io 위임 불가"만 해당 ([결과](../spike-results/s3/README.md))
- [x] 3중 일치 소유권 판정, 후손 전체 종료, 고아 프로세스 탐지 (2026-12-07, 남은 후손 0개)
- [x] admission 식을 dummy 워크로드에 적용해 허용·대기 결과 검증 (2026-12-07)
- [x] memory.high 제한, reclaim, 축출이 실제로 메모리를 돌려주는지 측정 (freeze와 비교) (2026-12-07, 실제로 돌려주는 것은 축출뿐)
- [x] 데몬 크래시 주입 뒤 소유권 재식별과 호스트 응답성 확인 (2026-12-07)
- [x] 결과를 `docs/spike-results/003-ownership-resource.md`에 기록

### v0.1 (Rust)

- [ ] 데몬, Unix 소켓 JSON-RPC, SQLite 이벤트 저장
- [ ] 측정, admission, 대기열, 명령별 이력
- [ ] PATH shim과 vivarium gate, 외부 리소스 예약
- [ ] 압박 유형별 대응, 축출, 스냅샷
- [ ] Codex·OpenCode 어댑터, vivarium top
- [ ] 벤치마크 자동화, README, 데모, 출시

## 벤치마크

16GB Linux 머신과 16GB WSL2에서, 중간 규모 Next.js 모노레포를 대상으로 에이전트 6개에게 "의존성 설치 → 기능 추가 → 테스트" 작업을 동시에 준다. 같은 워크로드를 아래 비교군 모두에 돌린다. 켜고 끈 비교만으로는 스케줄링의 효과는 보여도 경쟁 우위는 보여주지 못하기 때문이다.

| 비교군 | 목적 |
|---|---|
| 제한 없는 에이전트 6개 | 기본 비교군 |
| 동시 실행 2개 고정 | 단순 동시성 제한보다 나은지 |
| qex | admission 방식 비교 |
| aq | cgroup 기반 경쟁 도구 비교 |
| FIREFIGHTER | 동적 압박 대응 비교 |
| Vivarium | 제안 방식 |

**측정 지표:** 작업 성공률, 전체 완료 시간, 호스트 OOM과 작업 내부 OOM(따로 집계), 최대 메모리, swap 사용량, 메모리 PSI, interactive 세션 입력 지연 p95, 작업물 손실 건수, 데몬 자체 사용량.

**비교 규칙:** 비교군이 OOM으로 작업을 끝내지 못하면 완료 시간을 비교하지 않고 성공률로 비교한다. 완료 시간은 모든 비교군이 다 끝낸 조건에서만 비교한다.

**v0.1 합격 기준:** 호스트 OOM 0회, 작업물 손실 0건, 종료 뒤 남은 후손 0개, 데몬 메모리 50MB와 CPU 1% 이하.

### 출시 후 4~6주 검증 지표

- GitHub 스타와 외부 이슈 수 (기준선은 출시 후 1주 데이터를 보고 정함)
- "팀 서버에서 여러 명이 쓰고 싶다"는 요청 건수
- 다른 오케스트레이터의 연동 문의나 PR

## S3 플랫폼 체크

WSL2의 기본 제어는 2026-10-07 S3 프로브에서 이미 확인됐다. 커널은 6.18.33.2-microsoft-standard-WSL2였고, PSI 읽기, memory·pids 위임, 제한값 read-back이 됐다. 남은 것은 이 설계가 새로 기대는 동작이다. freeze 때 메모리가 그대로인지, memory.reclaim이 실제로 회수하는지, OOM이 cgroup 안에서 끝나는지, io 위임이 되는지다. 이걸 `spike/s3/probe_vivarium.py` 하나로 확인한다.

| 항목 | 설계에서 쓰는 곳 | 통과 기준 | 2026-10-07 WSL2 프로브 | 2026-12-07 probe_vivarium.py |
|---|---|---|---|---|
| PSI memory | 메모리 압박 감지 | /proc/pressure/memory 읽기 | 확인됨 | PASS |
| PSI cpu, io | CPU·I/O 압박 대응 | 각 파일 읽기 | 미기록 | PASS |
| MemAvailable | admission의 A | /proc/meminfo에 존재 | 미기록 | PASS |
| memory·pids 위임 | 에이전트별 제한 | 내 scope의 cgroup.controllers에 있고, 하위에서 켜짐 | 확인됨 | PASS |
| cpu 위임 | cpu.weight, cpu.max | 하위에서 켜고 값 read-back | 목록엔 있으나 하위에서는 안 켜봄 | PASS (weight, max read-back) |
| io 위임 | io.weight | 위와 동일 | 위임 목록에 없음. WSL2에서는 I/O 대응을 끄고 게이트 동시성으로만 대응하는 걸 예상 | UNAVAILABLE (예상대로) |
| memory.high, memory.max, memory.oom.group | 제한, OOM 격리 | 쓴 값이 그대로 읽힘 | 확인됨 | PASS |
| cgroup.kill, cgroup.freeze | 축출, CPU freeze | 파일 존재, 트리 전체 종료 | kill 파일만 확인, 동작은 미검증 | PASS (손자 포함 7개 → 0개, frozen 1) |
| memory.peak, memory.reclaim, cgroup별 *.pressure | 명령별 이력, 회수, 에이전트별 압박 | 파일 존재 | 미검증 | PASS |
| freeze 뒤 메모리 유지 | CPU와 메모리 대응을 나눈 근거 | 96MiB를 잡은 프로세스를 freeze해도 memory.current의 90% 이상 유지 | 미검증 | PASS (99MiB → 99MiB) |
| memory.reclaim 효과 | 메모리 대응 2단계 | 32M 요청 뒤 실제 회수량 기록 | 미검증 | 32MiB 회수, swap으로 이동 (swap 2GiB) |
| OOM 격리 | memory.max 하드 상한 | 64MiB 제한에서 160MiB 할당 시 oom_kill ≥ 1, 프로브는 계속 실행 | 미검증 | PASS (oom_kill=2) |
| Windows 호스트 압박 | — | — | VM 밖이라 측정 불가. .wslconfig 메모리 한도가 실제 상한 | UNAVAILABLE |

### 실행 방법 (레포 루트, WSL2에서)

```sh
# 1) 읽기 전용 점검: 설정을 바꾸지 않음
python3 spike/s3/probe_vivarium.py

# 2) 동작 실험: 자기 소유의 위임 scope 안에서만 실행
systemd-run --user --scope -p Delegate=yes --unit=ework-s3-probe-$$ \
  python3 spike/s3/probe_vivarium.py --functional \
  --report docs/spike-results/s3/$(date +%F)-vivarium-probe.json
```

- 각 항목을 PASS, FAIL, UNAVAILABLE 중 하나로 출력하고, 필수 항목이 하나라도 FAIL이면 종료 코드 1을 돌려준다. 필수 항목은 cgroup2, systemd 사용자 관리자, MemAvailable, PSI memory, memory·pids 위임, 핵심 제한값, cgroup.kill, OOM 격리다.
- 기존 probe.py와 cgroups.py의 규칙을 따른다. 표준 라이브러리만 쓰고, `ework-s3-*.scope` 아래에서만 쓰며, root나 WSL 설정은 바꾸지 않는다.
- 샌드박스 검증 범위: 읽기 전용 점검, hybrid cgroup과 systemd 부재 감지, 위임이 없을 때의 안전한 실패까지 확인했다. 그런데 샌드박스의 memory 컨트롤러가 cgroup v1에 묶여 있어서 freeze, reclaim, OOM 실험은 아직 어디서도 돌리지 못했다. 첫 실측은 WSL2에서 한다.

### 결과에 따른 설계 분기

| 결과 | 설계 변경 |
|---|---|
| io 위임 불가 | 디스크 I/O 대응을 unavailable로 두고 게이트 동시성만 사용 |
| memory.reclaim 회수량 ≈ 0 | swap이 없거나 memory.swap.max=0이면 익명 메모리는 회수할 곳이 없다. 그러면 메모리 대응 2단계를 "증가 억제"로만 보고, 실제 회수는 축출에 맡긴다 |
| OOM이 cgroup 안에서 끝나지 않음 | 하드 상한 설정을 다시 보고, 그 전까지 에이전트 동시 실행 수를 보수적으로 잡음 |
| freeze가 메모리를 줄임 (예상 밖) | 결과를 기록하고, 메모리 대응에서 freeze를 쓸지 다시 검토 |

## 리스크와 열린 질문

가장 큰 리스크는 두 가지다. 하나는 WSL2에서 io 위임과 메모리 회수·OOM 격리가 실제로 동작하는지 아직 모른다는 점이고, 다른 하나는 aq와 FIREFIGHTER가 이미 비슷한 기능을 갖고 있다는 점이다. 둘 다 S3 실험과 경쟁 벤치마크로 가장 먼저 확인한다.

| 리스크 | 영향 | 대응 |
|---|---|---|
| WSL2에서 cgroup 위임·PSI·memory.reclaim을 못 씀 | 메모리 제한과 압박 감지가 약해짐 | 기본 위임과 PSI는 확인됨. 나머지는 probe_vivarium.py로 확인. 안 되면 프로세스 그룹과 /proc 합산으로 대체하고, doctor가 제어 수준을 정직하게 표시 |
| aq·FIREFIGHTER와 기능이 겹침 | 리소스 스케줄러라는 것만으로는 차별화가 안 됨 | 에이전트 단위 생명주기, 작업물 보존, 비협조형 제어를 경쟁 벤치마크로 입증 |
| memory.high 제한으로 에이전트가 심하게 느려짐 | 제한 중인 작업의 진행이 사실상 멈춤 | 제한 시간에 상한을 두고, 넘으면 축출 단계로 넘김 |
| 게이트의 재시도 오류(종료 코드 75)를 에이전트가 실패로 보고 다른 우회로를 찾음 | 빌드를 건너뛰거나 방식을 바꿈 | stderr 안내문 문구를 벤치마크에서 에이전트별로 시험하고, 필요하면 에이전트 지침 파일에 한 줄 추가 |
| freeze로 API 스트림이 끊김 | 에이전트 턴 실패 | freeze는 CPU 압박 때 자식 프로세스에만. 본체는 Idle/WaitingInput일 때만 |
| 에이전트 CLI 출력 형식이 바뀜 | 상태 감지 오판 | 훅 우선, 패턴은 에이전트별 플러그인 파일로 분리 |
| macOS에는 cgroup이 없음 (v0.2) | 메모리 상한을 강제할 수 없음 | 압박 수준 기반 admission과 게이트 중심으로 설계하고, 제어 수준이 Linux보다 약하다고 명시 |

### 결정 사항

- 이름: Vivarium
- 구현 언어: Rust (기존 ework의 crates/ 계획을 따름)
- 첫 플랫폼: Linux/WSL2. macOS는 v0.2

### 열린 질문

- [x] 라이선스: Apache-2.0으로 확정했다(저장소 루트 `LICENSE`). 지금은 수익화보다 사용자 확보와 외부 하네스 연동이 중요하고, 경쟁 도구들도 MIT나 Apache-2.0이다. 검토했던 대안은 AGPL-3.0(클라우드 복제 방지)이었다.
- [ ] 레포 이름: 기존 ework 레포를 유지할지, vivarium으로 바꿀지
- [ ] Vivarium이라는 이름의 동명 프로젝트, 패키지명(crates.io, Homebrew), 상표 충돌 확인
- [ ] 메모리 압박 임계값(PSI some 10 / full 5)을 S3 측정값으로 다시 정하기
- [ ] 팀 서버 모드의 격리 방식: 사용자별 Unix 계정과 cgroup으로 충분한지, 컨테이너가 필요한지

## 출처

- 기존 ework 레포와 AI 구현 가이드
- 경쟁 프로젝트 README (2026-12-07 확인): aq, FIREFIGHTER, qex, Rota, Agent Guard, Cordon
- Linux cgroup v2 문서, PSI 문서
- Claude Squad, Vibe Kanban 종료 공지, Conductor Series A, Omnigent
- Codex 이슈 #34685, Vercel 원격 샌드박스, AgentCgroup 논문
