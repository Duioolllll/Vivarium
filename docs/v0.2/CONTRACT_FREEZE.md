# v0.2 Contract Freeze

- 동결 시점: 2026-12-10 01:20 (KST), 커밋 `2458211` (merge of `v02/contract` @ `09abb9b` into `feat/v0.2`)
- 로컬 태그: `v0.2-contract-freeze` = 이 문서를 추가한 커밋 (코드는 `2458211`과 동일, 원격 push 안 함)

## 동결 범위

| 파일 | 내용 |
|---|---|
| `crates/vivarium-core/src/runtime_model.rs` | Placement × Launch × I/O, reservation/worker 상태, 진단(`placement_changed:<field>`, `platform_capability_missing:<cap>` 등), `PlacementFingerprint` + `diff()`, `PlatformCapability`/`CapabilityStatus`/`PlatformCapabilities`, `required_capabilities`, `check_platform_capabilities` |
| `crates/vivarium-core/src/telemetry.rs` | telemetry 이벤트 타입 |
| `docs/v0.2/api/telemetry.schema.json` | telemetry JSON schema |
| `crates/vivarium-providers/src/lib.rs` | provider adapter trait, generic adapter skeleton |

이 범위의 공개 타입·필드·진단 문자열·schema 변경은 아래 변경 절차를 따른다. 범위 밖 구현(daemon wiring, backend 구현, adapter 구현)은 계약을 사용만 하며 자유롭게 진행한다.

## 동결 전 검증 (merge 트리 `2458211`)

| 항목 | 결과 | 근거 |
|---|---|---|
| `cargo fmt --all --check` | PASS | `.vivarium/evidence/v0.2-baseline/20-merge-fmt.log` |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS | `21-merge-clippy.log` |
| `cargo test --workspace` | 401 passed / 0 failed / 9 ignored | `22-merge-test.log` |
| v0.1 공개 인터페이스 호환 (D84) | PASS: `v0.1..2458211`의 `crates/` diff는 추가만 (8256 insertions, 0 deletions), `vivarium-cli`/`vivarium-daemon`/`vivarium-sys` 무변경, 제거·변경된 `pub` 항목 없음 | `git diff v0.1 2458211 -- crates/` |

모든 cargo 작업은 memgate(`--mib 1100`, `CARGO_BUILD_JOBS=2`, 공유 target, line-tables-only debug)로 한 번에 하나씩 실행했다. 9개 ignored는 v0.1부터 있던 실제 cgroup/systemd 테스트이며 Release Gate 전에 격리 환경에서 실행해야 한다(D83).

## 변경 절차 (동결 이후)

1. 계약 변경이 필요한 작업자는 구현을 멈추지 않고 PM에게 변경 요청(이유, 영향 받는 타입, 호환성)을 보낸다.
2. PM 검토 후 별도 contract 브랜치/PR로만 변경한다. 구현 브랜치에 계약 변경을 섞지 않는다.
3. 변경은 추가(additive)를 기본으로 한다. 제거·의미 변경은 v0.1 호환(D84) 영향과 migration을 함께 기록한다.
4. 모든 변경은 이 문서의 변경 기록 표에 남기고, 필요하면 DECISIONS.md에 D 항목을 추가한다.
5. 변경 후 동일한 fmt/clippy/test/호환 검사를 다시 통과해야 한다.

## 알려진 조정 후보 (동결 시점 기록)

- `required_capabilities`의 기본 집합은 ARCHITECTURE §2.13을 기계적으로 옮긴 것(Standalone/Adopt: identity+exit, Nested: delegated_nesting + domain/host pressure 추가). 구현 중 행 조정은 위 절차로 한다.
- `PlatformFeature`는 계약에서 새로 생긴 enum이며 ARCHITECTURE 본문에 같은 이름으로 있지 않다.

## 대기 중인 변경 요청

| 접수 | 요청자 | 내용 | 영향 | 상태 |
|---|---|---|---|---|
| 2026-12-10 | P2-C | `SessionSupport::resume_argv`가 계약 본문에서 항상 `None`을 돌려 adapter가 재개 argv를 줄 수 없음. W-4(세션 재개) 구현 전에 adapter가 채우는 형태로 바꿔야 함 | 추가 변경(기존 호출부 호환 가능) | **반영** (2026-12-10, 사용자 승인 D91, `v02/contract-resume`) |
| 2026-12-10 | P1-C | trait 문서의 detect "no provider execution" 문구가 ARCH §5의 bounded `--version` probe와 다름 | 문서만 | **반영** (`v02/contract-resume`) |
| 2026-12-11 | PM (PLATFORM_BACKEND 검증 항목 7) | `ExecutionMode` 필드가 `pub`이고 `Deserialize`가 `validate_combination`을 거치지 않아, 잘못된 조합이 역직렬화로 들어올 수 있음. 역직렬화에서 검증하도록 바꾼다(정상 wire format 불변) | 지금까지 받던 **잘못된** JSON이 거절됨. 정상 producer 중 그런 JSON을 만드는 곳은 없음(검증 예정). 저장 데이터에 잘못된 조합이 있으면 변환·삭제하지 않고 거절과 진단만 | **승인** (2026-12-11, D97). 구현 완료: pbfix `c7726b4` |

## 변경 기록

| 날짜 | 커밋 | 변경 | 승인 |
|---|---|---|---|
| 2026-12-10 | `2458211` | 최초 동결 | PM |
| 2026-12-10 | `v02/p1-c` merge | `GenericAdapter::build` 본문: `program`을 그대로 argv[0]으로 (시그니처·enum·serde 무변경). 워커가 넣은 shell-words 분해는 v0.1과 달라 PM이 되돌림. 후속 정리 후보: trait 문서의 detect "no provider execution" 문구는 ARCH §5의 bounded `--version` probe와 맞춰야 함 | PM |
| 2026-12-10 | `v02/contract-resume` merge (0c7e47b·5a0d217·e4eb097; clippy `--locked` clean, test 530/0/19) | **추가 변경 (D91):** `ProviderAdapter::resume(&ResumeRequest) -> Result<ResumePlan, ResumeUnsupported>` (기본 구현 = `NotSupported`, 기존 adapter 무수정 컴파일), `ResumeRequest`, `ResumePlan`, `RestartKind {SessionResume, ProcessRerun}`, `ResumeUnsupported` (NotSupported/Unverified/NoSessionId/InvalidSessionId/ExecutableUnavailable, serde `kind`/`detail`), `validate_session_id` + `MAX_SESSION_ID_LEN = 128`. `SessionSupport::resume_argv`는 v0.1 호환용으로 남김(항상 `None`, 의미 무변경). 작업 파일 복구는 계약 밖(daemon, ARCH §10)이며 두 RestartKind와 독립. 같은 PR에서 detect 문서 문구를 ARCH §5에 맞춤. W-4·exec의 daemon 연결용으로 `ADAPTER_IDS`와 `adapter(id) -> Option<Box<dyn ProviderAdapter>>`(기본 형태 조회, provider 이름 분기 없음) 추가. telemetry/runtime_model/schema 무변경 | 사용자 (D91) + PM |
| 2026-12-11 | `v02/p2-pbfix` merge `dce95c5` (구현 `c7726b4`) | **D97:** `ExecutionMode`의 `Deserialize`가 shadow wire struct를 거쳐 `validate_combination`을 적용한다. 정상 조합의 wire format은 그대로이고 바이트 단위로 왕복한다. 잘못된 조합(예: Nested×Terminal, Adopt×DaemonSpawn, Standalone×None)은 모든 serde 진입 경로(`from_str`, `from_value`)에서 거절된다. 24개 조합 전체를 테스트(`execution_mode_deserialize_enforces_combination_matrix`). DB 행과 slot JSON에는 `ExecutionMode`가 저장되지 않는다(daemon은 `io_mode` 문자열을 저장하고 `ExecutionMode::new`로 만든다). 따라서 읽을 수 없게 되는 기존 데이터는 없다 | 사용자 D97 |
