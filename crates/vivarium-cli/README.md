# Vivarium CLI

Linux 또는 WSL2의 사용자 데몬이 Git 작업 트리에서 코딩 에이전트를 실행하고 메모리 예약과 빌드 대기열을 관리합니다. `cargo install --path crates/vivarium-cli`로 설치하고 `vivarium doctor`로 cgroup 위임, PSI, tmux, Git을 확인합니다.

`vivarium daemon`을 포그라운드에서 실행합니다. 로그인 시 시작하려면 [사용자 서비스](systemd/vivarium.service)를 `~/.config/systemd/user/vivarium.service`에 복사하고 `systemctl --user daemon-reload`와 `systemctl --user enable --now vivarium.service`를 실행합니다. 데몬은 `$XDG_RUNTIME_DIR/vivarium.sock`에서 줄 단위 JSON-RPC 2.0 요청을 받습니다.

| 명령 | 동작 |
| --- | --- |
| `vivarium run codex --prio background` | 현재 Git 저장소에서 에이전트를 실행하거나 대기열에 추가합니다. 기본 우선순위는 `interactive`입니다. |
| `vivarium ls` | 에이전트 ID, 상태, 우선순위, 상태 사유를 표시합니다. |
| `vivarium top` | 메모리, CPU, 압박 유형과 상태 사유를 갱신합니다. `q`로 종료합니다. |
| `vivarium attach <id>` | 현재 터미널을 해당 에이전트에 연결합니다. tmux의 기본 `Ctrl-b d`로 연결을 끊습니다. |
| `vivarium gate --class build -- cargo test` | 토큰과 메모리를 예약한 뒤 명령을 실행합니다. 시간 초과는 종료 코드 75이며 같은 명령을 같은 작업 트리에서 재시도하면 대기 순번을 이어받습니다. |
| `vivarium event <type>` | 에이전트 내부에서 상태 신호를 보냅니다. 현재 에이전트는 `VIVARIUM_AGENT_ID`로 식별합니다. |
| `vivarium events --follow` | 저장된 이벤트와 후속 이벤트를 JSONL로 출력합니다. |
| `vivarium stop <id>` | 검증된 에이전트와 후손을 종료합니다. |
| `vivarium resume <id>` | 현재 작업 트리에서 admission을 거쳐 에이전트를 재개합니다. |
| `vivarium restore <id> --cp <n>` | 종료된 에이전트의 현재 작업 트리를 새 체크포인트로 보관한 뒤 지정한 체크포인트를 복구합니다. |
| `vivarium doctor` | 리소스 제어 지원과 tmux, Git, 데몬 연결을 확인합니다. |

설정은 `$XDG_CONFIG_HOME/vivarium/vivarium.toml`(기본 `~/.config/vivarium/vivarium.toml`)과 저장소의 `.vivarium/vivarium.toml`에서 읽습니다. 데몬은 호스트 전체의 admission과 압박 임계값 및 토큰 상한을 전역 설정으로 적용합니다. 빌드 패턴, 게이트 대기 시간, 명령 추정량과 메모리 상한, 에이전트 명령, 복사할 파일은 저장소에서 덮어쓸 수 있습니다. SQLite 기록의 기본 위치는 `~/.local/state/vivarium/vivarium.sqlite3`입니다.

`run`은 에이전트의 PATH에 shim을 추가합니다. Codex notify는 에이전트 작업 트리의 설정에 저장하고 실행 시 `-c`로 적용합니다. CLI가 생성한 작업 트리 경로는 원래 저장소의 `.vivarium/worktrees/<id>`입니다.

OpenCode를 사용하려면 저장소 설정에 다음 항목을 추가한 뒤 `vivarium run opencode`를 실행합니다.

```toml
[agents.opencode]
cmd = "opencode"
```
