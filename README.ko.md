<p align="center">
  <img src="./assets/banner.png" alt="Vivarium" width="100%">
</p>

<p align="center"><b>AI 코딩 에이전트를 위한 OS 수준의 자원 스케줄러</b></p>

<p align="center">
  <a href="README.md">English</a> · <b>한국어</b> · <a href="README.ja.md">日本語</a> · <a href="README.zh-CN.md">简体中文</a>
</p>

WSL2에서 코딩 에이전트를 여러 개 실행하다가 메모리 부족으로 작업이 중단되는 일이 반복되어 만들었습니다.

Vivarium은 Rust로 개발한 Linux·WSL2용 데몬입니다. 에이전트를 실행하기 전에 메모리를 예약하고, 여유가 부족하면 대기열에 넣습니다. 프롬프트나 에이전트의 판단에 의존하지 않고 cgroup v2와 PSI를 활용해 시스템 자원을 제어합니다.

## 주요 기능

- **실행 스케줄링:** 가용 메모리와 예약량에 따라 에이전트 실행 여부 결정
- **빌드 제어:** 빌드·패키지 설치·테스트의 동시 실행량 제한
- **자원 관리:** 대화형 에이전트 우선 처리, 자원 압박 시 백그라운드 작업 제한
- **작업 복구:** 메모리 부족으로 종료하기 전 Git worktree 체크포인트 저장 및 재실행
- **모니터링:** TUI에서 메모리·CPU 사용량과 에이전트 상태 확인

<a id="quick-start"></a>

## 설치 및 실행

Linux 또는 WSL2, cgroup v2, systemd 사용자 세션, tmux, Git, Rust 1.80 이상이 필요합니다.

```sh
git clone https://github.com/Duioolllll/Vivarium.git
cd Vivarium
cargo install --path crates/vivarium-cli --locked
vivarium init --start-daemon
vivarium doctor
```

WSL2에서는 systemd를 먼저 활성화해야 합니다. 데몬에서 에이전트 CLI를 찾지 못한다면 [설치 및 PATH 설정](docs/reference.ko.md#quick-start)을 참고하세요.

작업할 Git 저장소에서 실행합니다.

```sh
vivarium run codex
vivarium attach <id>    # Ctrl-b d로 세션에서 나오기
vivarium top
```

`run` 실행 시 출력된 ID로 에이전트에 접속할 수 있습니다. 에이전트마다 별도의 Git worktree를 사용합니다.

| 에이전트 | 지원 범위 |
|---|---|
| Codex | 자원 제어 및 상태 연동 훅 |
| OpenCode | 자원 제어 |
| Claude Code / Gemini CLI | CLI 실행 및 자원 제어, 전용 상태 훅은 개발 예정 |

## 벤치마크

WSL2에서 메모리를 2.5 GiB로 제한하고 스왑 없이 합성 작업 6개를 실행했습니다.

| | 완료한 작업 | OOM 종료 |
|---|---:|---|
| Vivarium 미적용 | 최대 4/6 | 발생 |
| Vivarium 적용 | 6/6 | 0건 |

대기열을 사용하기 때문에 전체 작업 시간은 늘어났습니다. 단일 환경에서 진행한 합성 부하 테스트이며, 모든 환경에서 OOM 방지를 보장하지는 않습니다. 측정 조건과 결과는 [v0.1 릴리스 노트](https://github.com/Duioolllll/Vivarium/releases/tag/v0.1)에 있습니다.

<a id="commands"></a>

## 명령어

| 명령어 | 기능 |
|---|---|
| `vivarium init` | 초기 설정 |
| `vivarium run <agent>` | 에이전트 실행 또는 대기 |
| `vivarium exec --agent <agent> --worktree <path> -- <cmd>` | admission을 거쳐 명령을 같은 PID로 실행 |
| `vivarium attach <id>` | 에이전트 터미널 접속 |
| `vivarium top` / `vivarium ls` | 자원 사용량 및 상태 확인 |
| `vivarium stop <id>` | 에이전트 종료 |
| `vivarium resume <id>` | 현재 파일로 재실행 |
| `vivarium restore <id> --cp <n>` | 파일 체크포인트 복원 |
| `vivarium config --edit` | 전역 설정 수정 |

## 한계

- Vivarium을 통해 실행한 에이전트만 관리합니다.
- 공급자(모델) 세션을 추적하거나 재개하지는 아직 않습니다. v0.2 설계 문서의 일부 기능은 구현되지 않았습니다. [기술 문서](docs/reference.ko.md)를 참고하세요.
- 체크포인트는 Git 추적 파일과 지정한 미추적 파일을 보존합니다. RAM과 AI 대화 상태를 복원하지는 않습니다.
- Docker 컨테이너는 메모리 계산에 포함하지만 직접 제어하지 않습니다. 원격 Docker, Docker Desktop 및 엔드포인트 변경 시에는 계산에 한계가 있습니다.
- cgroup 위임이 필요하며, 현재 WSL2에서 검증했습니다. 장시간 스트레스 테스트는 아직 진행하지 않았습니다.

## 상세 문서

[기술 문서](docs/reference.ko.md) · [설정](docs/reference.ko.md#configuration) · [알려진 제한 사항](docs/reference.ko.md#known-limits-in-v01) · [설계 문서](docs/design/vivarium-resource-scheduler.md)

아직 초기 버전입니다. 사용 후기와 기술적인 피드백을 환영합니다.

[Apache License 2.0](LICENSE)
