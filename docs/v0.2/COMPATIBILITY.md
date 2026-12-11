# v0.1 호환 고정 (D84)

v0.1 공개 인터페이스를 golden fixture로 고정한다. 이후 변경이 표면을 바꾸면
`crates/vivarium-cli/tests/compat_v01.rs` 테스트가 실패해야 하며, 의도된 변경은
이 문서에 기록하고 fixture를 같은 커밋에서 갱신한 뒤 PM 승인을 받는다.
**추가(additive)는 실패시키지 않는다** (새 명령·플래그·키·RPC 메서드·테이블 허용).
제거·이름 변경·의미 변경은 실패시킨다.

- 기준: `v0.1` 태그 소스 (`git show v0.1:<path>`). fixture 각 줄의
  `# v0.1 <path>:<line>`이 근거 위치다. 추출 스크립트는 증거 디렉터리
  `.vivarium/evidence/v0.2-p1-compat/extract_fixtures.py`에 둔다.
- fixture 위치: `crates/vivarium-cli/tests/fixtures/compat_v01/` (정렬됨, 항목당 한 줄).
- 테스트: `crates/vivarium-cli/tests/compat_v01.rs` (31개). 기존 테스트·제품 코드는 건드리지 않는다.

## 고정된 표면

| 표면 | fixture | 고정 방법 |
|---|---|---|
| CLI 서브커맨드·플래그·enum 값 | `cli_subcommands.txt`, `cli_flags.txt`, `cli_values.txt` | 실행: 빌드된 바이너리의 `--help`/`__shim --help` 출력과 대조, 잘못된 값은 clap 종료 코드 2 확인 |
| 필수 인자·사용법 오류 | (위와 동일) | 실행: `restore`( `--cp` 없음)·`gate`(명령 없음)·`run`/`stop`/`attach`/`event` 인자 누락, 범위 밖 값 → 종료 코드 2 |
| 종료 코드 | `exit_codes.txt` | 실행+상수: 0(성공)·1(오류)·2(사용법, `init` 정책 없음/`config --edit` 비대화형)·75(`GATE_TEMPFAIL`/`EX_TEMPFAIL` 상수, 가짜 소켓의 gate 타임아웃). gate 자식 코드 전파·128+시그널, attach의 daemon 보고 코드는 tty/실데몬이 필요해 소스 고정 |
| 전역 설정 키·기본값·경로 | `config_global_keys.txt` | 실행: 모든 v0.1 키를 서로 다른 값으로 파싱해 필드별 의미(값·타입) 단언, `deny_unknown_fields`로 이름 변경 검출. `GLOBAL_PATH`/`REPO_PATH` 상수 대조 |
| 저장소 설정 키 (D30 신뢰 경계) | `config_repo_keys.txt`, `config_global_only_keys.txt` | 실행: 허용 키는 clamp/union/출처(Repo) 의미 단언, 전역 전용 키와 새 에이전트 정의는 "can only be set in the global config" 거부, 미지 키·최솟값(64 MiB, 5%)·`fail_open=true` 거부 |
| RPC 메서드 | `rpc_methods.txt` | 실행 일부(`ls`·`event`·`run`·`gate.acquire`: 가짜 소켓 서버가 메서드·파라미터 수신) + 나머지(`top`·`attach`·`resume`·`stop`·`restore`·`events.follow`·`gate.poll`·`gate.started`·`gate.finish`·`doctor`)는 현재 트리 dispatch의 match arm 소스 고정 |
| RPC 오류 코드 | `rpc_error_codes.txt` | 실행: `RpcError::is_busy`/`is_timeout` 동작으로 -32001/-32002 고정. 전 코드(-32700, -32600~32603, -32000~32002)는 소스 리터럴 고정 |
| 데몬 소켓 경로 | `names.txt`의 `daemon_socket_name` | 실행: fixture 이름으로 바인딩한 가짜 서버에 실제 바이너리가 접속 |
| systemd unit 파일 | `names.txt`의 `systemd_unit`, `systemd_exec` | 파일 내용 단언(`ExecStart=…vivarium daemon`, `Delegate=yes`, `WantedBy=default.target`) + `UNIT` 상수 소스 고정 |
| slice·tmux 이름 | `names.txt` | 소스 고정(`vivarium.slice`, `agent-{id}`, `agent-{id}.scope`, `tmux-{uid}/runtime`, `--vivarium-pane`, shim·codex-notify 파일명). 내부 전용(`pub(crate)`) 이름이라 공개 API 실행 고정이 불가하다 |
| 환경 변수 | `env_vars.txt` | 실행 일부(`VIVARIUM_AGENT_ID`를 `event`가 읽음, `HOME`/`XDG_RUNTIME_DIR`/`XDG_CONFIG_HOME`/`XDG_STATE_HOME` 사설 환경의 `ls`/`doctor`/daemon 접속) + 나머지(`VIVARIUM_OWNER_TOKEN`·`VIVARIUM_PREPARING_TOKEN`·`VIVARIUM_RPC_TIMEOUT_SECS`·`TERM`·`VISUAL`/`EDITOR`·`WSL_DISTRO_NAME`·`DOCKER_*`·`GIT_*`·`TMUX*`·`DBUS_SESSION_BUS_ADDRESS`·`PATH`)는 제품 소스 리터럴 존재로 고정 |
| doctor 출력 모양 | `doctor_checks.txt` | 실행: `vivarium doctor` 출력의 검사 이름 집합·순서(값이 아닌 모양). `admission fallback`은 선택 줄, degraded 에이전트 줄("agent <id> delegated control degraded")은 실데몬 열화가 필요해 소스 고정 |
| SQLite 스키마 (user_version 6) | `sqlite_v6.txt` | 실행: v6 스키마 DB를 사설 `XDG_STATE_HOME`에 만들어 실제 데몬을 띄우면 전진 마이그레이션되고, 모든 v0.1 테이블·컬럼·타입·인덱스가 **슈퍼셋**으로 남으며 기존 행이 보존됨을 단언(새 테이블/컬럼/버전 허용). `store.rs` 소스 고정 병행 |

실행 표면은 데몬을 쓰지 않거나, 쓰더라도 D78대로 전용 XDG 디렉터리·전용 소켓의
일회성 프로세스만 쓰고 종료한다. 시작하는 데몬은 테스트가 직접 SIGTERM으로 정리한다.

## 의도된 변경 절차

1. 이 문서 표에 변경 근거·영향 표면·마이그레이션 방법을 적는다.
2. 같은 커밋에서 해당 fixture 줄을 갱신한다 (근거 `file:line` 포함).
3. PM 승인을 받는다. fixture만 몰래 바꾸는 것은 금지 — 테스트가 번듯하게 깨져야 한다.

## 변경 기록

| 날짜 | 변경 | 근거/마이그레이션 |
|---|---|---|
| 2026-12-10 | 없음 (최초 고정, `feat/v0.2` @ `9b8f226`에서 통과) | — |
| 2026-12-10 | **오류 문구 앞에 접두어가 붙음.** v0.1 `cgroup was replaced at {path}` → v0.2 `placement_changed:inode: cgroup was replaced at {path}` (`crates/vivarium-sys/src/cgroup.rs`, Placement 병합 `36b4d2d`). 종료 코드와 RPC 코드는 같음 | 원래 문구는 접두어 뒤에 그대로 남는다. 따라서 부분 문자열로 비교하는 도구는 영향이 없고, 문구 전체가 같아야 하는 비교만 깨진다. D84 fixture는 오류 코드만 고정하므로 이 변경을 잡지 못했다 (리뷰 `p2-compat-lifecycle`). 오류 문구 fixture 보강은 후속 작업 |
| 2026-12-10 | **다운그레이드(v0.2 → v0.1): 지원 여부 미정. 현재 동작만 기록.** v0.1 바이너리는 v0.2 DB(`user_version=10`)를 오류 없이 연다. 다만 v0.2 전용 상태를 조용히 버리거나 무시한다: `pending_restart`, slot의 v0.2 필드, exec 예약 추적, `agent_ownership` 갱신. v0.2 전용 설정 키(`slice`, `admission.on_capacity_lost`, `scheduler.aging_s`)가 있는 설정 파일은 v0.1이 거부한다 (`deny_unknown_fields`) | 지원할지, "미지원"으로 명시할지는 사용자 결정 대기. 결정 전까지 다운그레이드는 권장하지 않는다 |
| 2026-12-11 (구현: exec3a `ed4d1f8`) | **admission fail-closed (D98).** v0.1은 Vivarium slice의 한도나 사용량을 읽지 못하면 호스트 메모리 기준으로 승인했다. v0.2는 이 경우 신규 실행을 승인하지 않고 대기시킨다. 실행 중인 작업은 종료하지 않는다 | 영향: cgroup 파일을 읽을 수 없는 환경에서 v0.1이면 실행되던 작업이 v0.2에서는 대기한다. doctor와 대기 사유에 `domain_metrics_unavailable`이 표시된다. 측정이 정상으로 돌아오면 자동으로 다시 평가한다. v0.1 고정 테스트 `unreadable_cgroup_uses_host_bounds_for_headroom_and_admission`의 기대값이 바뀐다 (exec3a) |
| 2026-12-11 (구현: pbfix `c7726b4`) | **`ExecutionMode` 역직렬화 검증 (D97).** 정상 조합의 JSON 형식은 그대로다. 잘못된 조합은 거절한다 | 영향: 잘못된 조합을 담은 요청이나 저장 데이터는 오류가 된다. 저장 데이터는 변환하거나 삭제하지 않는다. v0.1에는 이 타입이 없으므로 v0.1 사용자에게는 영향이 없다 (pbfix) |
| 2026-12-10 | D93: slice 이름 설정화. 기본값 `vivarium.slice` 불변, 신뢰된 전역 설정 `slice` 키로만 변경 가능(저장소 설정은 `can only be set in the global config` 거부). tmux.rs의 `--slice=vivarium.slice` 리터럴 핀을 `--slice={slice}` 포맷 핀으로 교체하고 기본값은 cgroup.rs 상수 핀으로 유지 | 사용자 승인 D93; additive 키라 기존 v0.1 설정 파싱은 불변 |
| 2026-12-11 | D61/D63: 배치 정책 키 추가. `placement.allow_parent_limit_escape`(기본 `false`)와 `placement.delegated_roots`(기본 빈 목록). 신뢰된 전역 설정에서만 설정할 수 있고, 저장소 설정은 `can only be set in the global config`로 거부한다. `delegated_roots` 항목은 `/` 아래의 정규화된 절대 cgroup 경로여야 하고, 중복은 거부하며 최대 32개다 | 추가 키라 v0.1 설정 파싱은 그대로다. 기본값이면 동작도 그대로다 |
| 2026-12-11 | **lease 토큰을 해시로 저장 (M-9, exec3a `ed4d1f8`).** `reservations.lease_token_hash`에 SHA-256 digest를 저장한다. 이전 v0.2 빌드가 평문으로 저장한 행은 DB를 열 때 한 번 다시 해시한다. 64자인 행은 건너뛰므로 같은 작업을 반복해도 결과가 같다. `user_version`은 바뀌지 않는다(11) | `reservations` 테이블은 v0.2에만 있어 v0.1 사용자에게는 영향이 없다. 재해시 뒤에는 이전 v0.2 빌드가 lease를 확인하지 못한다 (v0.2 내부 다운그레이드 미지원) |
| 2026-12-11 | **`agent_ownership`에 `provider`·`signature` 열 추가 (D96, exec3b `5a10846`).** DB를 열 때 열이 없으면 `ALTER TABLE ... ADD COLUMN ... TEXT`로 추가한다. 열이 있으면 건너뛰므로 반복해도 결과가 같다. `user_version`은 올리지 않는다(11). 기존 행의 두 열은 NULL로 남는다 | `agent_ownership`은 v0.2에만 있는 테이블이라 v0.1(`v0.1` 태그에 없음) 사용자에게는 영향이 없다. 버전을 올리지 않는 additive 변경을 허용할지는 사용자 결정 목록에 올린다 |
| 2026-12-11 | **`slice` 설정값 검증 강화 (SL-1, `6029cdc`).** `-`로 나눈 구성요소가 비어 있는 이름(`a--b.slice`, `a-.slice`)을 거부한다. systemd 259도 이런 slice를 만들지 않는다(transient slice로 확인). 기존에 받던 이름(`vivarium.slice`, `vvtest-p2.slice` 등)과 거부하던 이름은 그대로다. dash가 든 이름은 이제 systemd가 실제로 만드는 중첩 경로(`a.slice/a-b.slice`)로 admission과 소유 경로를 계산한다 | `slice` 키는 v0.2에서 추가된 키(D93)라 v0.1 설정에는 영향이 없다. 새로 거부되는 이름은 systemd가 원래 시작하지 못하던 이름이다 |
| 2026-12-12 (RC 결함 수정 D3, `d2f6c9d`) | **exec·DaemonSpawn에 메모리·CPU 상한 적용.** v0.2 RC 이전에는 `memory_max_mb`가 `run`(터미널) 경로에만 적용되고 exec·DaemonSpawn scope에는 적용되지 않았다. 이제 scope를 만들 때 `MemoryMax`(스왑이 있으면 `MemorySwapMax=0`, `run`과 같음), `CPUQuota`(백분율)·`CPUQuotaPeriodSec`, `CPUWeight`를 지정하고, 워크로드 실행 전에 커널 값을 다시 읽어 다르면 실행하지 않는다. `exec.prepare` 응답에 선택 필드 `memory_max_bytes`·`memory_swap_max_bytes`·`cpu_max`·`cpu_weight`가 추가됐다(설정이 없으면 없음) | exec·DaemonSpawn은 v0.2에만 있어 v0.1 사용자에게는 영향이 없다. 이전 v0.2 빌드에서 상한을 설정해 둔 exec 워크로드는 이제 그 상한에서 OOM 종료될 수 있다. 필드는 추가만 했으므로 필드가 없는 응답도 그대로 읽는다(테스트). 백분율 0.01% 단위로 표현할 수 없는 CPU 할당은 다시 읽은 값이 달라 거부된다 |
| 2026-12-12 (RC 결함 수정 D9·D10, `738cc98`·`d2f6c9d`) | **`admission.on_capacity_lost = "reject"`에서 거절된 exec·DaemonSpawn을 거부로 끝냄.** 이전에는 거절된 DaemonSpawn이 실행되거나(D9, admission 우회) 거절된 exec가 `queued`로 계속 대기했다(D10). 이제 예약을 종료하고 직접 거부와 같은 용량 거부(RPC `-32013`, CLI 종료 코드 78)로 응답한다. 대기 중인 `run`도 같은 거부를 받고 78로 끝난다 | 기본값 `wait`의 동작은 바뀌지 않는다 |
| 2026-12-12 (RC 결함 수정 D5, `738cc98`) | **실행되지 않은 spawn 예약을 `released`로 종료.** 대기 중(`queued`/`reserved`/`capacity_lost`) DaemonSpawn 예약을 끝낼 때 상태 기계가 허용하지 않는 `launch_failed`를 보내 행이 남고, 다음 데몬 시작이 실패했다. 이제 상태에 맞는 이벤트(`Cancel` → `released`, `starting`만 `launch_failed`)를 쓴다. 상태 기계 자체는 바꾸지 않았다 | 이전 v0.2 빌드가 남긴 `queued` spawn 행이 있으면 이 빌드가 시작할 때 `released`로 정리한다 |
| 2026-12-12 (RC 결함 수정 D7·D8, `738cc98`) | **CLI 대기 동작.** 대기 중인 PTY `run`은 SIGINT/SIGTERM/SIGHUP/SIGQUIT를 받으면 대기를 취소하고 128+신호 번호로 끝난다. `exec`는 예약이 이미 끝난 경우 바로 오류로 끝나고, busy·응답 시간 초과·연결 용량 초과는 같은 키로 다시 시도한다 | v0.2 전용 경로다. v0.1 CLI 동작은 그대로다 |

## 업그레이드 전 백업과 복원

테스트로 확인한 범위: `backup_restore_v6_state_survives_upgrade` (v0.1 v6 DB 픽스처, 데몬이 멈춘 상태에서 복사).

1. daemon을 멈춘다: `systemctl --user stop vivarium.service`. 서비스로 설치하지 않았다면 `vivarium daemon` 프로세스를 끝낸다. `vivarium stop <id>`는 에이전트를 멈추는 명령이라 여기에 해당하지 않는다.
2. 다음 파일을 두 위치 밖의 날짜별 백업 디렉터리에 복사한다.
   - `$XDG_STATE_HOME/vivarium/vivarium.sqlite3`. `-wal`·`-shm` 파일이 있으면 함께 복사한다.
   - `$XDG_CONFIG_HOME/vivarium/vivarium.toml`
3. 새 버전으로 업그레이드하고 daemon을 시작한다. 시작할 때 DB가 제자리에서 앞으로 마이그레이션된다(현재 `user_version` 11). v0.1의 agents·events·history 행은 그대로 남는다.
4. 복원하려면 daemon을 멈추고, 백업 파일을 원래 경로에 덮어쓴 뒤 daemon을 다시 시작한다.

검증하지 않은 것:
- 업그레이드를 시도한 뒤에 만든 백업에서 복원하는 경우
- daemon이 실행 중일 때 복사한 경우

다운그레이드는 위 "변경 기록"의 2026-12-10 항목대로 지원 여부가 아직 정해지지 않았다. 필요하면 업그레이드 전 백업을 복원하고, 그 백업을 v0.1로 실행한다.

## `vivarium exec` 지원 상태와 systemd 버전 (D95, D96)

- `vivarium exec` Standalone × InPlaceExec × {Stdio, Tty}: **끝단 검증 완료(2026-12-11, flat/dash 14/14)**. 지원 버전 범위(254 미만·254–258)는 아래 표대로 미검증이다.
- **해결됨 (exec3a `ed4d1f8`):** 1단계 코드의 `exec.prepare`는 `T - H` 상한만 확인했다. 이제 exec도 `run`과 같은 admission 판정(공식 `A - H - Σmax(0, R_i - U_i) ≥ R_new`, H, pressure 차단, 측정 불가 시 fail-closed)을 거친다. 맞지 않으면 대기열에 들어가고, 같은 키와 lease로 다시 요청하면 재평가된다. 끝난 예약의 재요청은 실행 허가를 받지 못한다.
- `systemd-run --scope`의 명령줄 환경변수 확장:

| systemd 버전 | 확장 동작 | argv 보존 방식 | 검증 |
|---|---|---|---|
| 259 (이 개발 호스트) | 확장함 (`a$$b`→`a$b`, `$HOME` 확장) | 버전 감지 시 `--expand-environment=no` + 원본 argv 그대로. 감지 불가/구버전은 `$`→`$$` 이스케이프 | 실측 2026-12-10 (`vvtest-exprobe` scope); 2026-12-11 두 모드 argv 바이트 동일 검증 (`vvtest-exec3b.slice`, MemoryMax=512M, scope/slice 자동 정리) |
| 254~258 | `--expand-environment=` 옵션이 있는 버전대로 알려져 있음 | 미정 (D95: 명시적 비활성화 검토) | **미검증** |
| < 254 | 확장 여부 미확인 | `$$`가 그대로 남을 위험 | **미검증** |
