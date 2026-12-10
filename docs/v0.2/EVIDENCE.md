# Vivarium v0.2 근거 기록

원본 로그와 스크립트는 저장소 밖 `.vivarium/evidence/<dir>/`에 있다 (커밋하지 않음). 이 문서는 결론과 경로만 남긴다.
분류: **K** = 커널·systemd 거동 실측 (Vivarium 코드 없이), **P** = Vivarium 정책·구현 검증, **T** = 도구·환경 검증, **C** = 경쟁 비교. K 통과를 P 통과로 쓰지 않는다.

**빌드 등급 (D92):** 이 표의 cargo 테스트 결과는 모두 **공유 target 등급**이다(공유 `CARGO_TARGET_DIR` + touch 규칙, 작업 트리 간 산출물 섞임을 완화할 뿐 증명하지 않음). Release Gate 판정에는 쓰지 않는다. 최종 판정은 아래 "Release Gate 격리 빌드" 절에만 기록한다(새 target 디렉터리, 검증 대상 commit ↔ 실행 바이너리 sha256 일치 확인, 전체 테스트). 9b8f226의 432개 결과는 무효로 유지한다.

| ID | 분류 | 날짜 | 내용 | 결과 | 경로 |
|---|---|---|---|---|---|
| SP-3 | K | 2026-12-10 | 위임 scope 안 Nested: 컨트롤러 활성화, leaf 한도, 부모 한도 우선, leaf kill, 하네스 속성 변경 뒤 유지, 하네스 stop 시 정리 | PASS | `v0.2-sp3/` |
| SP-3 OOMPolicy | K | 2026-12-10 | 같은 leaf OOM(150 MiB 한도, 250 MB 할당): `OOMPolicy=stop` → systemd가 scope 전체 종료 (`Failed with result 'oom-kill'`, supervisor 포함). `OOMPolicy=continue` → OOM된 자식만 죽고 supervisor·scope 유지 | 차이 확인 | `v0.2-sp3/run-stop-*`, `run-continue-*` |
| SP-3b | K | 2026-12-10 | `OOMPolicy=stop` 6종: 형제 증가 시 slice 여유 289.7→37.5 MiB(워크로드 영향 없음) PASS; 익명 메모리 `memory.reclaim` EAGAIN·변화 없음 vs 캐시 정확히 −50 MiB PASS; leaf OOM → scope `oom-kill` 종료 1.6 s PASS; 급증 — leaf `memory.high` 초과 뒤 할당이 거의 정지(10 MiB당 0.1→5.4→56 s, PSI full ~98 %, 330 MiB 미도달); 상위 한도 — 같은 이유로 300 s 내 OOM 없음(slice 최대 198.7/400 MiB); continue 대조 BLOCKED(OOM 미발생). 사후 `Result=success`는 collect된 scope에서 신뢰 불가 | 4 PASS · 1 기대와 다름(정지) · 1 BLOCKED → 2b/6b로 대체 | `v0.2-sp3b/` |
| SP-3b 2b/6b | K | 2026-12-10 | leaf `memory.high`=max, 익명 600 MiB → 400 MiB slice 한도 도달. **stop**: ~4.1–4.3 s에 커널 OOM(`oom_kill`=1), systemd가 supervisor 포함 scope 전체 종료 `Failed 'oom-kill'`, cgroup 소멸. **continue**: 같은 OOM에서 자식만 SIGKILL, supervisor 생존, scope active·populated=1. 상위 한도 OOM에서도 OOMPolicy가 하네스 scope의 생사를 가른다 | 2/2 PASS | `v0.2-sp3b/run-parent-limit-2b-*`, `run-control-continue-6b-*` |
| L4 | K | 2026-12-10 | 실행 중 T3 scope `OOMPolicy`: claude=`stop`, opencode=`continue` (읽기만) | 기록 | DECISIONS L4 |
| SP-5 | K+P(프로토타입) | 2026-12-10 | probe 판정 6종과 도메인 회계 12검사 (Python 프로토타입, Rust 구현 아님) | PASS | `v0.2-sp5/` |
| SP-1 | K+T | 2026-12-10 | `SCM_RIGHTS` stdio 전달 + supervise(subreaper, GO 전 exec 금지): 256 MiB 해시 일치, EOF, SIGPIPE→141, 종료 코드 0~255, 시그널 14종→128+sig, 비 UTF-8 argv | 31/31 PASS | `v0.2-sp1/` |
| SP-2 | K+T | 2026-12-10 | 데몬 openpty, master를 클라이언트에 전달·중계: `/dev/tty`, ^D, winsize 24x80→40x120 SIGWINCH, ^C→SIGINT, `opencode --help`·`claude --help` PTY 경유(help만) | 10/10 PASS | `v0.2-sp2/` |
| SP-4 | K+T | 2026-12-10 | 데몬 SIGKILL 중 supervisor·워크로드 계속, 상태 파일 완결, 재시작 sweep·reap로 회수, `vvtest-` scope cgroup 유지 | 12/12 PASS | `v0.2-sp4/` |
| PL-10 | P | Phase 2 뒤 | D77 대응 순서·memory.max 옵트인·OOM 뒤 정리를 Vivarium 구현으로 검증 | 미실행 | — |
| memgate | T | 2026-12-10 | 원자성, 동시 경쟁, 비정상 종료 반환, PID 재사용, 중복 차감 없음, 상위 cgroup 도메인, exclusive 창 | 15/15 PASS | `v0.2-memgate/` |
| installs | T | 2026-12-10 | Gemini CLI 0.73.0, Copilot CLI 1.0.123 사용자 영역 설치 (`--version`/`--help`만, 호환성 검증 아님) | 설치 완료 | `v0.2-installs/` |
| mock | T | 2026-12-10 | `vivarium-mock-agent` 17 unit + 43 integration. PM 전체 회귀에서 재실행 (경쟁 조건 1건 `no_stdin_skips_piped_input` EPIPE 수정 뒤 5/5) | PASS | `v02-mock-agent/`, `v0.2-baseline/53-*` |
| bench | C | 진행 중 | 경쟁 비교 (예비 측정 진행 중, 최종은 exclusive 창) | — | `v0.2-competitors/` |
| P1-freeze | P | 2026-12-10 | 계약 동결 전 병합 트리 `2458211`: fmt, clippy -D warnings, test 401/0/9, v0.1 공개 항목 추가만 | PASS | `v0.2-baseline/20-22` |
| P1-shared-target | T | 2026-12-10 | 공유 cargo target에서 다른 worktree 소스로 만든 테스트 바이너리가 실행됨 (A 없는 트리에서 A의 core 테스트 114개). 이후 모든 cargo 실행은 같은 memgate 작업 안에서 추적 파일 touch 뒤 실행, 그 전 수치(9b8f226의 432)는 무효 처리 | 발견·대응 | `v0.2-baseline/32-*`, `44-*` |
| P1-merge | P | 2026-12-10 | Phase 1 병합 트리 `1ee1829` (A·B·C·D84), 6개 crate 재컴파일 확인: fmt, clippy -D warnings, test --no-fail-fast 477/0/11 (11 = v0.1 실 cgroup 9 + 실 CLI opt-in 2) | PASS | `v0.2-baseline/60-62` |
| P1-fault | P | 2026-12-10 | 장애 주입 1차 (단위·통합, 실 cgroup 아님): 예약·취소 동시 경쟁(정확히 하나 성공), 중복 완료 no-op, stale generation 폐기, 트랜잭션 중 크래시 롤백, 상태 파일 위조·불일치·손상 무시 | PASS | `v02-p1-a/`, `v0.2-p1-b/` |
| D84 | P | 2026-12-10 | v0.1 golden fixture 13종 251항목 + 테스트 23개, 의도적 이름 변경 시 4개 실패 확인 (bite proof) | PASS | `v0.2-p1-compat/` |
| D82 기준선 | P | 2026-12-10 | v0.1 `bf0d6a3` vs feat/v0.2 `1ee1829` (추상화 전), bench 전용 slice 이름만 다름, exclusive 창 3 rep씩 교차: RSS +1.6~2.2 %, PSS +3.1~3.5 %, 부하 CPU −0.7 %, 실행 지연 p95 277.1→274.4 ms; 유휴 CPU는 60 s 창에서 0.07→0.08 s(+14.3 % = CLK_TCK 1틱)였고 600 s 창 3 rep씩 재측정에서 0.82 vs 0.82 s/600 s (0 %, 차이가 측정 분해능 이하), 유휴 RSS +0.5 %, PSS +0.6 %; tick 시간·텔레메트리 비용은 노출 안 됨/Phase 3 → unavailable | 기준선 확보 (제안 허용치 안) | `v0.2-p1-perf/` |
| cargo peak | T | 2026-12-10 | memgate 예약 근거: JOBS=2, touch 전체 재컴파일 test 501~545 MiB, clippy 229~391 MiB → 예약 800 MiB (×1.5). cold build는 디스크 때문에 미측정 | 기록 | `v0.2-memgate/cargo-peak/` |
| P2-contract | T | 2026-12-10 | D91 resume 계약 변경 + adapter registry (`v02/contract-resume`), memgate touch form, `--locked`, 공유 target (D92: 출처 증명 아님). 첫 실행은 테스트의 `IoMode::Terminal` 오타로 컴파일 실패 → e4eb097 수정 | PASS: clippy `-D warnings`, test 530 / 0 / 19 무시 | `v0.2-p2-contract/verify-e4eb097.log`, `verify-0c7e47b.log` |
| D82 3구간 | P | 2026-12-10 | v0.1 `bf0d6a3` / pre `1ee1829` / post `ee61410`(추상화 후), bench 전용 slice 패치만 다름. 사용자 지시로 추가 rep 중단: pre n=2(r3 noisy), post r3 의심, r4 중단(ABORTED) | **INCOMPLETE**: CPU·RSS·PSS 중앙값 +10% 이내; launch p95 post−pre +29.9 ms(+13.0%), post−v0.1 +12.7 ms(+5.1%) → 제안 허용치 +5 ms 초과 ⚑, 확정 회귀 아님, 별도 단독 구간 재측정 필요 | `v0.2-p1-perf/RESULTS.md` Addendum 2, `results-full.jsonl` |
| W-4 | T | 2026-12-10 | 축출 재진입·resume 재시작 판정(SessionResume / ProcessRerun, 작업 파일 상태 별도), migration 10, daemon `providers.rs` 단일 연결 모듈. 실제 adapter 9종 argv = v0.1 (테스트), mock-agent e2e: 세션 재개 turn 1→2, NotSupported 재실행 시 진단 기록·세션 파일 유지. PM 수정: 기록 실패를 best-effort로 (e98d69c). 공유 target (D92: 출처 증명 아님), mock-agent 바이너리 경로 탐색 | PASS: clippy `--locked` 통과, test 541 / 0 / 19 무시 | `v02-p2-w4/summary.txt`, `v02-p2-w4/pm-verify-merge.log` |
| P2-placement | P | 2026-12-10 | D80 dirfd+inode 고정(쓰기·kill·삭제·생성·prepare·procs 이동, 교체 시 `placement_changed:inode`) + Linux PlacementProber(SP-5 이식, 제품 코드 쓰기 없음, systemctl 5 s 제한) + §2.1 순수 선택. 실 cgroup SP-5 회귀 1회(`vvtest-*`, 300 MiB slice): shell·(a)~(f) Python 판정과 일치. 편차(유지): memgate 예약 40 MiB vs slice 상한 300 MiB, 실제 사용량은 측정하지 않음 — 상한이 있다는 것만으로 호스트 안전이 보장되지 않는다. 이후 실 cgroup 실행은 실측 peak 기반 예약(첫 실행은 상한 전체 예약 후 peak 기록, impl-common). PM 후속 수정 691b13a (clippy 통과, sys test 201 / 0 / 18 무시, 일반·fake-backend 합계): `cgroup.type`·조상 한도를 못 읽으면 `domain_metrics_unavailable`로 거절(fail-closed). 공유 target (D92) | PASS: 병합본 clippy(전체·fake-backend) 통과, workspace 578 / 0 / 20 무시, fake-backend sys 100 / 0 / 9 | `v0.2-p2-placement/SUMMARY.md`, `pm-verify-merge.log`, `run_memgate2.out`, `cases/` |
| P2-exec1 | P | 2026-12-10 | `vivarium exec` Standalone × InPlaceExec × {Stdio, Tty}: 1 GiB 스트리밍 해시(64 KiB 청크, 임시 파일·전체 버퍼 없음), 인자 경계(빈 값·공백·개행·`-`·`$`·비 UTF-8), 종료 코드 0~255, 시그널 14종, 같은 PID, stdout 무출력, TTY·제어 터미널, SIG_IGN 리셋, 데몬 부재 75, 거절 78, 예약 1회 claim/해제(fake backend). systemd 259 scope `$` 확장 실측(`a$$b`→`a$b`) → `$$` 이스케이프 정확. **BLOCKED:** 실 scope·cgroup e2e (`vivarium.slice` 하드코딩, 호출자 T3 slice 상한 → Standalone `parent_limit_escape`). 공유 target (D92) | PASS(공유 target 등급): 최신 feat/v0.2와 병합본 clippy 통과, workspace 601 / 0 / 20 무시, fake-backend sys 105 / 0 / 9 | `v0.2-p2-exec1/pm-verify-integrated.log`, `test-all2.log` |

## Release Gate 격리 빌드

아직 없음. 실행 시 기록: 검증 대상 commit, 새 target 경로, 빌드 명령, 실행 바이너리 sha256 ↔ commit 일치 확인, 전체 테스트 결과, 디스크 부족 시 BLOCKED.
