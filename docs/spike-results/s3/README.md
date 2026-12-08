# S3 플랫폼 체크 결과 (2026-12-07, WSL2)

- 스크립트: `spike/s3/probe_vivarium.py`
- 원시 결과: [`2026-12-07-vivarium-probe.json`](2026-12-07-vivarium-probe.json)
- 커널: `6.18.33.2-microsoft-standard-WSL2`, systemd PID 1, 사용자 관리자 `running`
- VM 메모리: MemTotal 7.57GiB (`.wslconfig` 한도), swap 2GiB, 16 cores
- 실행: `systemd-run --user --scope -p Delegate=yes --unit=ework-s3-probe-$$ ... --functional`
- 종료 코드 0 (필수 항목 FAIL 0건). 실험 뒤 `ework-s3-*` scope와 하위 cgroup이 남지 않은 것을 확인했다.

## 항목별 결과

| 항목 | 통과 기준 | 2026-12-07 측정 |
|---|---|---|
| PSI memory | /proc/pressure/memory 읽기 | PASS |
| PSI cpu, io | 각 파일 읽기 | PASS (둘 다 읽힘) |
| MemAvailable | /proc/meminfo에 존재 | PASS |
| memory·pids 위임 | scope의 cgroup.controllers에 있고 하위에서 켜짐 | PASS |
| cpu 위임 | 하위에서 켜고 값 read-back | PASS (`cpu.weight=50`, `cpu.max=50000 100000`) |
| io 위임 | 위와 동일 | UNAVAILABLE (user@1000.service에 위임되지 않음, `io.weight` 파일 없음) |
| memory.high / max / oom.group / swap.max, pids.max | 쓴 값이 그대로 읽힘 | PASS |
| cgroup.kill | 트리 전체 종료 | PASS (손자까지 7개 프로세스 → 0개) |
| cgroup.freeze | 파일 존재, frozen 1 | PASS |
| memory.peak, memory.reclaim, memory/cpu/io.pressure | 파일 존재 | PASS (cgroup별 io.pressure는 있음, io.weight만 없음) |
| freeze 뒤 메모리 유지 | memory.current 90% 이상 유지 | PASS (99MiB → 99MiB) |
| memory.reclaim 효과 | 32M 요청 뒤 회수량 기록 | 32MiB 회수 (96 → 64MiB). 회수분은 swap으로 이동 (`memory.swap.current`≈33MiB) |
| OOM 격리 | 64MiB 제한, 160MiB 할당 시 oom_kill ≥ 1, 프로브 계속 실행 | PASS (oom_kill=2, 할당 프로세스 SIGKILL, 프로브 생존) |
| Windows 호스트 압박 | — | UNAVAILABLE (VM 밖) |

## 설계 분기 판정

| 결과 | 해당 여부 | 설계 반영 |
|---|---|---|
| io 위임 불가 | **해당** | WSL2에서 디스크 I/O 대응은 unavailable. `io.weight` 대신 게이트 토큰 축소만 쓴다. PSI io(시스템·cgroup별)는 읽히므로 감지는 유지 |
| memory.reclaim 회수량 ≈ 0 | 해당 안 함 (swap 있을 때) | swap 2GiB 환경에서는 요청량만큼 회수됐다. 다만 익명 메모리는 swap으로 옮겨졌을 뿐이므로 reclaim은 swap 사용량을 늘린다. swap이 없거나 `memory.swap.max=0`인 scope에서는 여전히 ≈0일 것으로 예상(미측정). 2단계 회수는 "swap 여유가 있을 때만"으로 조건을 단다 |
| OOM이 cgroup 안에서 끝나지 않음 | 해당 안 함 | memory.max 하드 상한 설계 유지 |
| freeze가 메모리를 줄임 | 해당 안 함 | 메모리 압박에 freeze를 쓰지 않는 설계 유지 |

## 확인하지 못한 것

- 16GB 머신: 이 WSL2 VM은 `.wslconfig` 한도로 약 7.6GiB다. 벤치마크 목표(16GB)와 다르다.
- swap이 없는 환경에서의 reclaim 회수량.
- memory.high를 걸었을 때 실제 처리 속도 저하 정도 (S3 다음 실험 항목).
- Windows 호스트 쪽 메모리 압박.
