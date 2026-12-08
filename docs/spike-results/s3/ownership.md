# S3 소유권과 데몬 장애 복구 실측

2026-12-07 11:28:10 KST에 WSL2 커널 `6.18.33.2-microsoft-standard-WSL2`와 tmux 3.6에서 실행했다. `ework-s3-own-54540.scope`에 `Delegate=yes`를 적용하고 에이전트마다 하위 cgroup과 전용 tmux 세션을 만들었다. 종료 코드는 0이었고 원시 JSON의 검증 항목 9개가 모두 통과했다. [원시 JSON](2026-12-07-ownership.json)

```sh
python3 -B -m unittest -v spike.s3.test_ownership
systemd-run --user --scope -p Delegate=yes --unit=ework-s3-own-$$ \
  python3 -B -m spike.s3.daemon_proto \
  --report docs/spike-results/s3/2026-12-07-ownership.json
```

## 소유권, 종료, 복구

| 항목 | 통과 기준 | 실측 |
| --- | --- | --- |
| 격리 실행과 3중 일치 | SQLite, tmux 세션의 에이전트 ID·토큰, `/proc`의 PID 시작 시각·cgroup·부모 계보가 일치 | **PASS**. 두 실행 모두 pane 포함 4개. 정상 실행의 손자 PID `54573`은 이중 fork와 `setsid`를 거쳐 pane PID `54565`와 다른 PGID·SID `54572`를 가졌다. pane의 subreaper에 재입양된 뒤 같은 cgroup에 있었다. |
| 정상 종료 | graceful 요청 → 유예 → SIGTERM → 후손 재확인 → 강제 종료 → 최종 확인 후 잔존 0개 | **PASS**. dummy가 `SIGUSR1`에 응답했다. 유예 306ms 뒤 4개에 SIGTERM을 보냈고, 206ms 뒤 분리된 손자를 포함해 3개가 남았다. `cgroup.kill` 뒤 cgroup과 기존 `/proc` 프로세스 식별자 모두 0개였다. |
| 불일치 시 측정만 | 시작 시각, tmux 토큰, pane cgroup 각각의 불일치에 신호 0건 | **PASS**. 시작 시각에 1 tick을 더해 PID 재사용을 모사했고, tmux 토큰을 교체하고, pane을 같은 위임 scope의 `manager` cgroup으로 옮겨 세 경우를 개별 확인했다. 각 경우 기존 PID 4개가 모두 생존했다. |
| 고아 탐지 | DB 행 없는 소속 프로세스와 토큰 보유 프로세스, 프로세스가 사라진 DB 행을 탐지 | **PASS**. 행을 뺀 상태에서 에이전트 cgroup의 4개와 `manager` cgroup에서 토큰만 가진 1개를 탐지했다. 종료 신호는 0건이었다. 정상 종료 뒤 복원한 행 1개를 탐지했고, 최종 감사의 고아 수는 0이었다. |
| 데몬 장애 복구 | 실행 중 데몬 SIGKILL 뒤 기존 프로세스를 3중 일치로 재식별하고 잔존 0개로 종료 | **PASS**. 데몬 PID `54561`이 SIGKILL로 종료됐다(반환값 `-9`). 재시작한 PID `54723`이 기존 에이전트 1개를 찾았다. 에이전트의 PID와 시작 시각 4쌍이 장애 전, 장애 직후, 복구 뒤 종료 직전에 일치했다. SIGTERM 뒤 3개, `cgroup.kill` 뒤 0개였다. |
| 단위 테스트와 실험 정리 | 3중 일치와 `/proc` 파서 테스트 통과, 실험 리소스 제거 | **PASS**. `unittest` 8개 통과. 실행 후 scope, 전용 tmux 소켓, 임시 디렉터리가 사라진 것을 확인했다. |

## 호스트 응답성

WSL2 VM 안에서 단계마다 `/bin/true`를 5회 실행해 호출부터 반환까지 쟀다. 총 25회 모두 2초 타임아웃 안에 성공했고, 모든 샘플에서 memory와 CPU PSI를 읽었다. 이 실험의 응답성 항목은 명령 성공과 PSI 읽기를 기준으로 통과했다.

| 시점 | 중앙값 (ms) | 최대 (ms) |
| --- | ---: | ---: |
| 시작 전 | 1.46 | 1.56 |
| 에이전트 실행 중 | 1.71 | 1.83 |
| 데몬 SIGKILL 직후 | 2.17 | 4.38 |
| 데몬 재시작 직후 | 4.23 | 4.42 |
| 종료 후 | 1.42 | 1.45 |

PSI의 memory와 CPU `avg10`은 모두 `0.00%`로 표시됐다. memory `some`과 `full`의 누적값은 그대로였고, CPU `some` 누적값은 8,550µs 늘었다. 측정은 유휴 dummy 1개를 실행한 짧은 구간의 결과다.

## 설계에 반영할 사항

- pane의 cgroup 배치를 완료하고 확인한 뒤 워크로드를 실행한다. 이 호스트의 tmux는 처음에 pane을 별도의 `tmux-spawn-*.scope`로 옮겼다. 실험에서는 전용 tmux 프로세스에만 연결 불가능한 세션 버스 주소를 주고 재실행했다. v0.1의 실행기에도 이 배치 조건을 검증하는 절차가 필요하다. [tmux 3.6 pane 생성 코드](https://github.com/tmux/tmux/blob/3.6/spawn.c#L360-L368)
- 데몬이 재시작돼도 전용 tmux 서버와 위임 scope, SQLite 파일의 수명이 유지돼야 한다. 실험에서는 데몬 외부의 실행기가 scope를 유지했다. pane의 subreaper가 이중 fork로 분리된 프로세스의 부모 계보를 유지했고, 실행기는 종료 뒤 입양한 프로세스의 좀비를 수거했다.
- SIGTERM 이후에도 cgroup 소속과 부모 계보를 다시 확인한다. 이 실험은 개별 신호에 pidfd를 썼고, 강제 종료는 cgroup 디렉터리의 inode를 다시 확인한 뒤 `cgroup.kill`을 썼다. 세 증거가 어긋난 대상은 고아 감사와 상태 조회에만 남긴다.

실행 기록 커밋 직전이나 종료 도중의 데몬 장애, tmux 서버 또는 scope 자체의 장애, 종료 유예 중 pane이 먼저 사라지는 경우, 에이전트가 cgroup 자체를 벗어나는 경우는 미측정이다. 부하 상태의 응답성, Windows 호스트 PSI, 프로세스 그룹 대체 경로도 별도 검증 대상이다.
