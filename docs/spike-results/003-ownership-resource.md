# 003. S3 소유권·자원 실험 결과

2026-12-07, WSL2 (`6.18.33.2-microsoft-standard-WSL2`, tmux 3.6, systemd 사용자 관리자, MemTotal 7.57GiB, swap 2GiB, 16 cores). 모든 실험은 `systemd-run --user --scope -p Delegate=yes --unit=ework-s3-*` 안에서만 실행했고, 실험 뒤 scope, 하위 cgroup, 전용 tmux 소켓이 남지 않은 것을 확인했다.

| 실험 | 결과 | 상세 |
|---|---|---|
| 플랫폼 체크 | 필수 FAIL 0건. io 위임만 불가 | [README.md](s3/README.md) |
| 3중 일치 소유권, 후손 종료, 고아 탐지, 데몬 크래시 복구 | 9개 항목 PASS | [ownership.md](s3/ownership.md) |
| admission 식 | 단위 테스트 9건 통과, 실측 6건 중 2건 즉시 실행·4건 대기 후 모두 완료 | [admission.md](s3/admission.md) |
| 메모리 대응 비교 | 13회 실측 PASS | [memory-response.md](s3/memory-response.md) |

단위 테스트: `python3 -B -m unittest spike.s3.test_ownership spike.s3.test_admission spike.s3.test_memory_response` (25건 OK).

## 소유권과 종료 (INV-6)

- SQLite 기록, 전용 tmux 세션의 에이전트 ID·토큰, `/proc`(PID 시작 시각, cgroup, 부모 계보)이 모두 일치할 때만 제어했다.
- 이중 fork와 `setsid`로 프로세스 그룹을 빠져나간 손자도 같은 cgroup에 남아 있었다. 종료 절차(SIGTERM → 후손 재확인 → `cgroup.kill` → 재확인) 뒤 남은 후손은 정상 실행과 크래시 복구 실행 모두 **0개**였다.
- 시작 시각 불일치(PID 재사용 모사), tmux 토큰 불일치, cgroup 불일치 3건 모두 신호 0건으로 측정만 했다.
- 고아 탐지: DB 행 없는 cgroup 프로세스 4개, cgroup 밖의 토큰 보유 프로세스 1개, 프로세스가 사라진 DB 행 1개를 찾았다.
- 데몬을 SIGKILL한 뒤 새 데몬이 기존 에이전트를 재식별했다(PID·시작 시각 4쌍 일치). 실험 중 `/bin/true` 최대 4.42ms, memory·cpu PSI avg10 0.00%.

## admission

- 계산식은 설계 문서 그대로 구현했다: `A - H - \sum_{i=1}^{n} \max(0,\ R_i - U_i) \ge R_{new}`.
- 설계 예시(16GB, OS 4GB, 에이전트당 2.5GB, H 15%)에서 6건 중 3건 허용, 3건 대기.
- 실측에서는 앞선 작업이 끝난 뒤 interactive가 먼저 시작했고, 동시 memory.current 합계 최대 455.53MiB였다.
- MemAvailable이 실험 중 4,659~5,199MiB로 흔들렸다. 기록된 24건의 판정을 최초 A로 고정해 재계산하면 12건이 달라진다.

## 메모리 대응

| 수단 | 실측 | 판정 |
|---|---|---|
| memory.high | 상주 약 160MiB 유지, 할당 속도는 2~6%만 감소, high 이벤트 380~384회 | 증가는 막지만 넘친 만큼 swap으로 감 |
| memory.reclaim | 61~70ms에 94~96MiB를 swap으로 이동, 5초 안에 다시 증가. `memory.swap.max=0`에서는 EAGAIN, 회수 0MiB | 시간 벌기용 |
| 축출 (cgroup.kill) | 약 100ms에 158~160MiB 해제 | 메모리를 실제로 돌려주는 유일한 수단 |
| freeze | 5초 뒤에도 99.7% 이상 유지 | 메모리 압박에 쓰지 않는 설계 유지 |

## 설계 분기와 반영할 변경

1. **io 위임 불가** (해당): WSL2에서 디스크 I/O 대응은 PSI io 감지와 게이트 토큰 축소만 쓴다.
2. **memory.reclaim 회수량 ≈ 0** (swap 없을 때 해당): reclaim은 swap 여유가 있을 때만 시도하고, 실제 회수는 축출에 맡긴다.
3. **memory.high 유지 시간 상한**: 상한 시간 안에 MemAvailable이 회복되지 않거나 swap이 계속 늘면 축출로 넘어간다 (리스크 표의 대응과 같은 방향).
4. **tmux pane의 cgroup 이탈**: 이 호스트의 tmux 3.6은 새 pane을 별도 `tmux-spawn-*.scope`로 옮긴다. 실험에서는 전용 tmux 서버에만 연결 불가능한 세션 버스 주소를 줘서 막았다. v0.1 실행기는 pane이 에이전트 scope 안에 있는지 확인한 뒤에만 워크로드를 시작해야 한다.
5. **admission의 A 흔들림**: MemAvailable 순간값에 판정이 크게 좌우된다. 평활화나 히스테리시스가 필요한지는 v0.1에서 정한다 (S3 측정만으로는 기본값을 바꿀 근거 없음).

## 미검증

- 16GB 머신 (이 VM은 `.wslconfig` 한도로 7.57GiB)
- 실행 기록 커밋 직전이나 종료 도중의 데몬 장애, tmux 서버·scope 자체의 장애, 에이전트가 cgroup을 벗어나는 경우
- 부하 상태의 응답성, 심한 VM 메모리 압박, 할당 페이지를 다시 쓰는 워크로드, Windows 호스트 압박
- 축출 뒤 실제 재기동 (판정 로직만 검증)
- 프로세스 그룹 대체 경로
