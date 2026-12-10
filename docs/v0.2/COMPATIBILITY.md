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
- 테스트: `crates/vivarium-cli/tests/compat_v01.rs` (23개). 기존 테스트·제품 코드는 건드리지 않는다.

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
| 2026-12-10 | D93: slice 이름 설정화. 기본값 `vivarium.slice` 불변, 신뢰된 전역 설정 `slice` 키로만 변경 가능(저장소 설정은 `can only be set in the global config` 거부). tmux.rs의 `--slice=vivarium.slice` 리터럴 핀을 `--slice={slice}` 포맷 핀으로 교체하고 기본값은 cgroup.rs 상수 핀으로 유지 | 사용자 승인 D93; additive 키라 기존 v0.1 설정 파싱은 불변 |
