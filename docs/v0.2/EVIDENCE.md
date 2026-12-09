# Vivarium v0.2 근거 기록

원본 로그와 스크립트는 저장소 밖 `.vivarium/evidence/<dir>/`에 있다 (커밋하지 않음). 이 문서는 결론과 경로만 남긴다.
분류: **K** = 커널·systemd 거동 실측 (Vivarium 코드 없이), **P** = Vivarium 정책·구현 검증, **T** = 도구·환경 검증, **C** = 경쟁 비교. K 통과를 P 통과로 쓰지 않는다.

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
| mock | T | 2026-12-10 | `vivarium-mock-agent` 17 unit + 43 integration (워커 보고, PM 재실행 예정) | 워커 PASS | `v02-mock-agent/` |
| bench | C | 진행 중 | 경쟁 비교 (예비 측정 진행 중, 최종은 exclusive 창) | — | `v0.2-competitors/` |
