# Provider 호환성

상태: **조사 완료, 검증 결과 §7 (2026-12-11)**

이 문서는 두 열을 구분한다.

- **조사상 가능 수준:** 공식 문서·소스·로컬 `--help`로 확인한, 도달할 수 있는 최대 수준
- **검증된 수준:** 실제 실행 테스트(V-5)를 통과한 수준. §2·§7에 기록한다.

검증되지 않은 provider는 README와 CLI에서 정식 지원으로 표시하지 않는다 (P-3, N-15).

근거 원문: `.vivarium-dev/v0.2/research/providers-a.md`, `providers-b.md`. 증거 수준 표기: LOCAL(이 호스트에서 실행), SOURCE(upstream 소스, 커밋 명시), DOCS(공식 문서), UNCONFIRMED.

## 1. 지원 수준 정의

| 수준 | 내용 | 필요한 것 |
|---|---|---|
| L1 Generic Runtime | 프로세스 실행, 프로세스 트리 추적, cgroup 격리, 메모리 예약·admission, CPU·메모리 모니터링, 종료·취소, 빌드 게이트 | 실행 파일 하나. provider 협조 불필요 |
| L2 Provider Integration | provider별 실행 옵션, headless, stdio 또는 PTY, 구조화된 이벤트, 세션 ID 매핑, provider 상태 감지, 지원되는 세션 재개 | provider가 해당 기능을 upstream에서 제공 + adapter |
| L3 Harness Integration | 하네스 워커 생명주기, 작업·세션 ID 매핑, 대기열 동기화, GUI 모니터링, 하네스 연동 종료·복구, 정책 제어 | 하네스 쪽 연결 ([INTEGRATION.md](INTEGRATION.md)). provider 단독으로는 도달 불가 |

L3는 provider 속성이 아니라 (provider × 하네스) 조합의 속성이다. 조사한 provider CLI 어느 것도 단독으로 L3 표면을 제공하지 않는다.

## 2. 요약

| Provider | 이 호스트 | 최신 (확인일) | 조사상 가능 | 검증된 수준 | Release Gate |
|---|---|---|---|---|---|
| OpenAI Codex CLI | 0.172.0 Linux (LOCAL) | 0.175.0 (2026-12-09) | L2 | **L1 검증**(0.172.0) · **L2 검증**(headless·파싱·세션 ID·resume 연속성·취소·종료 코드). 2026-12-11, §7 | **필수** |
| Anthropic Claude Code | 2.1.339 Linux ELF (LOCAL) | 2.1.340 (2026-12-08) | L2 | **L1 검증**(2.1.339) · **L2 검증**. 2026-12-11, §7 | **필수** |
| Google Gemini CLI | 0.73.0 Linux (D75로 설치, 2026-12-10). 이전에는 Windows npm shim 0.45.2만 있었음 | 0.73.0 (2026-12-08) | L2 (Linux 설치 후) | L1 부분(0.73.0 Linux 설치, 대기 화면 기준 검증) · L2 BLOCKED(미인증). 2026-12-11, §7 | **필수** |
| OpenCode | v2.3.2 Linux (LOCAL) | v2.5.0 (2026-12-09) | L2 | L1 부분(v2.3.2, 대기 TUI 기준 검증) · L2 부분(미인증, 턴 BLOCKED). 2026-12-11, §7 | **필수** |
| GitHub Copilot CLI (`@github/copilot`) | 1.0.124 Linux (D75로 설치) | 1.0.123 (2026-12-08) | L2 | **L1 검증**(1.0.124 Linux) · **L2 검증**. 대기 상태 메모리 약 732 MiB로 768 MiB 상한에 가까움. 2026-12-11, §7 | 최선 |
| Aider | 0.86.2 Linux (설치됨) | 0.86.2 (2026-02-12) | L1 + 부분 L2 (구조화 출력·세션 ID 없음, upstream 미지원) | L1 부분(0.86.2, 대기 화면 기준) · L2 BLOCKED(API 키 없음). 2026-12-11, §7 | 최선 |
| Cursor CLI (`cursor-agent`) | 2026.12.04 Linux (설치됨) | 설치 스크립트 2026.12.04 | L2 (문서상, `--help` 미확인) | L1 부분(2026.12.04, 대기 화면 기준) · L2 BLOCKED(미인증). 2026-12-11, §7 | 최선 |
| Qwen Code | 0.29.7 Linux (설치됨) | 0.29.7 (2026-12-08) | L2 | L1 부분(0.29.7, 대기 화면 기준) · L2 BLOCKED(미인증). 2026-12-11, §7 | 최선 |
| 사용자 정의 CLI | — | — | L1 | L1(generic 어댑터). L2는 upstream 선언이 없으므로 unsupported | **필수** (L1) |
| `gh copilot` 확장 (구) | 없음 | 2025-10-25 퇴역 (DOCS) | 대상 아님 | — | — |

Release Gate 열 (D73): **필수** = 이 수준을 검증해야 v0.2 릴리스. **최선** = 가능한 범위까지 구현·검증하고, 검증된 항목만 표시. 최종 표는 "실행 가능(L1 launch)"과 "정식 Provider Integration(L2 항목별 verified)"을 별도 열로 나눈다. 실제 AI 호출은 provider당 10회 이내 (D76).

## 3. Provider별 L2 항목

`S` = 지원, `U` = upstream 미지원, `?` = 문서상 있으나 미확인(UNCONFIRMED), `B` = 이 호스트에서 BLOCKED.

| 항목 | Codex | Claude Code | Gemini | OpenCode | Copilot | Aider | Cursor | Qwen |
|---|---|---|---|---|---|---|---|---|
| headless 진입 | `exec` (LOCAL) | `-p` (LOCAL) | `-p` (SOURCE) / B | `run` (LOCAL) | `-p` (DOCS) | `--message --yes-always` (SOURCE) | `-p` (DOCS) | `-p` (SOURCE) |
| 구조화 출력 | `exec --json` JSONL (LOCAL); app-server JSON-RPC (experimental) | `--output-format json\|stream-json`, `--input-format stream-json` (LOCAL) | `-o json\|stream-json` (SOURCE) | `run --format json` (LOCAL) | `--output-format json` JSONL + 스키마 파일 (LOCAL/DOCS) | U | `json\|stream-json` (DOCS) | `json\|stream-json` (SOURCE) |
| 세션 ID 얻는 곳 | `thread.started.thread_id` 이벤트 (LOCAL) | 출력의 `session_id`, `--session-id` 지정 (LOCAL) | `init` 이벤트, `--session-id` (SOURCE) | 서버 할당, `-s` 지정·생성 (LOCAL) | `session.start`의 `data.sessionId`, `result.sessionId` (LOCAL) | U (파일 기록만) | `session_id` 이벤트 (DOCS) | `--session-id`, 이벤트 (SOURCE) |
| headless 재개 | `exec resume <id>\|--last` (LOCAL) | `-p --resume <id>` / `-c` (LOCAL) | `-r` (LOCAL), `-p`와 조합 ? | `run -s <id>` / `-c` (LOCAL) | `-p --resume=<id>` (LOCAL) | 부분 (`--restore-chat-history`) | `--resume` ? | `--resume <id> -p` (SOURCE) |
| 턴 종료 신호 (W-5) | JSONL `turn.completed` (LOCAL); notify 훅 (v0.1 사용 중) | stream `result` (LOCAL), `Stop` 훅 (DOCS) | hooks (SOURCE) | 이벤트 (DOCS) | 이벤트 스키마 (LOCAL) | U | stream 이벤트 ? | 훅 (SOURCE) |
| 승인 대기 관찰 | app-server `requestApproval` (exec에는 없음) | `PermissionRequest`/`Notification` 훅 (DOCS) | ACP `request_permission` (SOURCE) | API 권한 이벤트 (DOCS) | 훅 (DOCS) | U | ACP ? | `PermissionRequest`/`Notification` 훅 (SOURCE) |
| 프로토콜 취소 | app-server `turn/interrupt` (DOCS) | SDK interrupt (DOCS) | ACP `cancel` (SOURCE) | API (DOCS) | ? | U | ? | ? |
| 시그널 처리 | ? | SIGTERM → 143 + SessionEnd 훅 (DOCS) | SIGINT/SIGTERM → AbortController (SOURCE) | SIGINT/SIGTERM → 세션·작업 취소 (SOURCE) | ? | ? | ? | ? |

모든 provider에 대해 SIGTERM 유예 동작은 테스트 전까지 믿지 않는다. Vivarium은 provider와 무관하게 **시그널 → 유예 → `cgroup.kill`** 순서를 강제한다 (ARCHITECTURE §5 `stop_plan`).

## 4. 래핑할 때 주의 (adapter가 처리할 것)

| Provider | 문제 | adapter 처리 |
|---|---|---|
| Codex | app-server가 daemon으로 남을 수 있음 | app-server 모드는 어댑터에 아직 없다(**v0.2 미구현**). 기본 L2 경로는 `exec --json`이며 검증된 형태만 translate()가 소비한다(세션 재개는 CR7). |
| Claude Code | `--bare`는 훅을 끈다 → 상태 신호가 사라짐. `--bg` 백그라운드 세션 | `--bare` 금지(상태 훅이 필요할 때), `--bg` 금지. 자동 업데이트는 `DISABLE_AUTOUPDATER` 권장 |
| Gemini CLI | WSL에서 PATH의 `gemini`가 Windows npm shim (`/mnt/c/...`)이라 Linux 프로세스가 아님 → cgroup 제어 불가 | 감지 단계에서 `/mnt/` 아래 실행 파일과 Windows shim을 `unavailable: windows binary`로 표시. Linux 설치 필요 |
| OpenCode | 공유 백그라운드 서비스에 붙으면 실제 작업이 그 서비스(다른 cgroup)에서 돎 | `--standalone`은 향후 headless 경로에서 강제할 예정이며 현재 어댑터는 주입하지 않는다(**v0.2 미구현**) |
| Copilot | Linux 설치 완료(§2). Windows interop 경로는 Gemini와 같음 | Gemini와 같음 |
| Aider | 기본값으로 자동 커밋·dirty 커밋을 함 → 외부 worktree에서 사용자 변경을 커밋할 수 있음 | 외부 worktree 강제 플래그는 opt-in(`with_no_auto_commits`)만 제공되며 기본값으로 강제하지 않는다(제품 결정 필요). |
| Cursor | `--force`와 편집 의미가 문서마다 다름 | 실측 전까지 L1만 |
| 공통 | MCP 서버, LSP, 셸 도구 같은 자식 프로세스 | 대기 상태에서는 전부 워크로드 cgroup 안에 있음을 확인했다(§7). 턴 중 도구·MCP 자식은 확인하지 않았다(AI 호출 0회 원칙). 자식이 `setsid`로 떨어져도 cgroup에서 못 나감 |
| 공통 | Windows 실행 파일 (`/mnt/c/...`, `.exe`) | Vivarium이 제어할 수 없는 프로세스. 실행은 허용하되 `cgroup_control = unavailable`로 표시하거나, 전역 설정에서 거절 (기본: 거절하고 이유를 알려 줌 — 제어를 조용히 약하게 하지 않음) |

## 5. 사용자 정의 CLI (P-5)

Vivarium이 임의의 CLI에 대해 가정하는 것은 OS 계약뿐이다: 실행 파일 경로, argv, cwd, env, PTY 또는 파이프, 시그널, 종료 코드. 나머지는 선언이 있어야 한다.

- 선언 없음 → L1만 (`generic` adapter, 모든 L2 capability = `unsupported`).
- PTY 출력 긁기로 상태를 추정하는 것은 v0.1 Terminal 모드의 낮은 신뢰도 신호로만 남긴다 (`source = "pane_heuristic"`로 표시).
- 사용자 정의 CLI는 전역 설정 `[agents.<name>] cmd = "…"`만으로 등록한다. `adapter`, `mode`, `args` 키는 **v0.2 미구현**이며 현재 설정에 넣으면 거부된다. 구조화 이벤트 같은 L2 선언을 사용자 설정으로 여는 기능은 v0.2 범위 밖이다 (근거 없이 L2를 표시할 위험).

## 6. 검증 계획 (V-5)

provider마다 지원 수준별 테스트를 돌리고 이 문서의 "검증된 수준"을 채운다.

| 수준 | 테스트 | 실제 AI 호출 |
|---|---|---|
| L1 | 실행, 프로세스 트리 전부 scope 안, admission 대기·통과, `memory.max` 적용, CPU·메모리 측정, stop 뒤 남은 프로세스 0, 빌드 게이트 경유, 데몬 재시작 뒤 소유권 재확인 | 없음 (`--version`, `--help`, 대화형은 시작 직후 종료) |
| L2 | headless 실행 → 구조화 이벤트 파싱, 세션 ID 매핑, 재개, 취소(프로토콜·시그널), 정상·비정상 종료 코드, stderr 분리 | 있음 (짧은 프롬프트, provider당 상한은 사용자 결정 Q4) |
| L3 | [INTEGRATION.md](INTEGRATION.md) §검증 | 있음 |

실제 AI CLI 테스트와 합성 테스트는 결과를 따로 적고, 모델 응답 시간은 Vivarium 오버헤드와 분리한다 (V-4): 같은 명령을 Vivarium 없이 / 있이 실행해 시작 지연(프로세스 생성 → 첫 출력 바이트), 종료 지연(stop 요청 → 트리 소멸)만 비교한다.

### 이 호스트의 선행 조건

- Gemini CLI와 Copilot CLI의 Linux 설치는 완료되었다(D75, 2026-12-10). 이 절의 초기 조건은 §2·§7 결과로 대체되었다.
- Aider, Cursor, Qwen도 설치 완료(§2). 선택 범위 검증 결과는 §7 참조.

## 7. 검증 결과 (2026-12-11)

실제 CLI로 확인한 결과다. 근거는 [EVIDENCE.md](EVIDENCE.md)의 P2-clicompat, P2-clicompat-l1 행에 있다. `--version`·`--help`만으로는 검증으로 치지 않는다.

**L1** (`feat/v0.2` 트리 `d92d72e`의 실제 빌드, 사설 daemon, transient vvtest slice). 각 CLI를 terminal 모드로 대기 상태까지 띄우고 다음을 확인했다. AI 호출은 0회.
- 프로세스 트리가 전부 agent scope 안에 있다.
- `--memory-max 768 --cpu-max 1`이 workload cgroup의 `memory.max`·`cpu.max`에 적용된다.
- daemon을 재시작해도 같은 id·같은 트리로 추적되고, admission 표본이 두 번 계산되지 않는다(870.40 MiB 그대로).
- `stop` 뒤 남은 프로세스가 0이다.
미인증 CLI는 대기·로그인 화면까지만 확인했으므로 "부분"으로 적는다. 턴 중에 생기는 하위 프로세스(도구·MCP)는 확인하지 않았다(AI 호출 0회 원칙).

| Provider | 버전 | 인증 | 트리 scope 안 | scope 밖 helper | 상한 적용 | stop 후 잔여 0 | 재시작 복구 | L1 판정 | L2 판정 |
|---|---|---|---|---|---|---|---|---|---|
| codex | 0.172.0 | 됨 | 예 | 없음 | 예 | 예 | 예 | 검증 | 검증 |
| claude | 2.1.339 | 됨 | 예 | 없음 | 예 | 예 | 예 | 검증 | 검증 |
| copilot | 1.0.124 | 됨 | 예 | 없음 | 예 (대기 약 732 MiB) | 예 | 예 | 검증 | 검증 |
| opencode | 2.3.2 | 안 됨 | 예 (재시작 뒤 `opencode-pty`·셸 포함) | 없음 | 예 | 예 | 예 | 부분 | 부분 |
| gemini | 0.73.0 | 안 됨 | 예 | 없음 | 예 | 예 | 예 | 부분 | BLOCKED |
| qwen | 0.29.7 | 안 됨 | 예 (대기 중 `npm install` 하위 프로세스도 scope 안) | 없음 | 예 | 예 | 예 | 부분 | BLOCKED |
| cursor-agent | 2026.12.04 | 안 됨 | 예 | 없음 | 예 | 예 | 예 | 부분 | BLOCKED |
| aider | 0.86.2 | 키 없음 | 예 | 없음 | 예 | 예 | 예 | 부분 | BLOCKED |

관찰 사항(결함으로 판정하지 않음):
- `--memory-max`는 `memory.max`만 정하고 `memory.high`는 `max`로 남는다.
- copilot·opencode·qwen은 대기 상태에서도 메모리를 많이 쓴다(약 500–730 MiB). `memory_reserve_mb`를 정할 때 참고한다.
