<p align="center">
  <img src="./assets/banner.png" alt="Vivarium" width="100%">
</p>




<p align="center"><b>1台のマシンでもっと多くのAIコーディングエージェントを実行し、メモリの受け入れときれいな停止を一緒に使います。</b></p>

<p align="center">
  <a href="#quick-start">クイックスタート</a> ·
  <a href="#how-it-works">仕組み</a> ·
  <a href="#commands">コマンド</a> ·
  <a href="#configuration">設定</a> ·
  <a href="#faq">FAQ</a>
</p>

<p align="center">
  <a href="README.md">English</a> ·
  <a href="README.ko.md">한국어</a> ·
  <b>日本語</b> ·
  <a href="README.zh-CN.md">简体中文</a>
</p>

---

コーディングエージェントはクラウドで思考しますが、ビルド、インストール、テストはあなたのノートパソコンで行います。同時に数個実行するとメモリが不足します。OOM killerがランダムなプロセスを終了させるか、デスクトップ全体が固まってしまいます。

Vivariumは、あなたのエージェントを代わりに実行する小さなデーモンです。余裕がある場合にのみエージェントを開始し、重いビルドを順番待ちにし、メモリが逼迫したときにはバックグラウンドエージェントを遅くするか停止し、何かを停止する前にその作業を保存します。エージェントは、Vivariumの存在を知る必要はありません。

```sh
vivarium run codex                     # starts now, or waits for room
vivarium run codex --prio background   # yields to the sessions you're watching
vivarium top                           # who is running, how much they use, why something stopped
```

<a id="why-vivarium"></a>

## なぜVivariumを使うのか

- **エージェント側の変更は不要です。** MCPサーバーも、プロンプトへの指示も、覚えておくラッパースクリプトも不要です。Vivariumがエージェントを起動し、プロセスツリー全体を制御します。
- **デスクトップは応答し続けます。** 新しいエージェントや重いビルドは積み重ならず、受け入れ（admission）を待ちます。インタラクティブなセッションが優先されます。受け入れはホストのメモリ圧力を軽減しますが、メモリ不足が決して起きないことを保証するものではありません。
- **1つのメモリ予算。** エージェント、そのビルド（ビルドが残したプロセスを含む）、およびエージェントが開始したDockerコンテナはすべて同じ受け入れ予算に入ります。リザベーションは未使用部分だけを数えるため、使用中のメモリが二重に数えられることはありません。測定できない使用量は0と数えます。
- **メモリの退避前にスナップショットを取ります。** メモリ不足のためにエージェントを停止する前に、そのworktreeをコミットオブジェクトとして保存します（追跡中のファイルと、リストされた未追跡ファイル。モデルの会話状態は復元されません）。エージェントはキューに戻り、余裕が戻ったときに再開します。
- **開始したものにのみ触れます。** プロセスが制御されるのは、3つの独立した記録がすべて、それがVivariumに属していると一致した場合のみです。それ以外は触れられません。
- **委譲パスにおけるきれいな停止。** エージェントを停止すると、cgroupツリー全体が終了します。内蔵CLI 8種のアイドル状態で検証済みです。このリリース候補では、`exec`/DaemonSpawnワークロードの停止はまだサポートしていません。プロセスグループのフォールバックでは、グループを変更したプロセスが抜け出すことがあります（既知の制限を参照）。

<a id="quick-start"></a>

## クイックスタート

**要件：** cgroup v2とsystemdユーザーセッションを備えたLinuxまたはWSL2、tmux、git、およびビルドにはRust 1.80+が必要です。

WSL2では、systemdが有効になっていることを確認してください：`/etc/wsl.conf`には次が含まれているはずです

```ini
[boot]
systemd=true
```

**1. インストール**

```sh
git clone https://github.com/Duioolllll/Vivarium.git
cd Vivarium
cargo install --path crates/vivarium-cli
```

**2. マシンを確認します**

```sh
vivarium doctor
```

```
cgroup v2               available
delegated (mem/pids/cpu/io) true/true/true/false
memory.reclaim          available
PSI                     available
admission memory        4462788608 bytes (bound by MemAvailable)
tmux                    available
git                     available
inside git repo         available
process control         cgroup v2
daemon socket           available
```

cgroupの委譲が不足している場合、Vivariumはプロセスグループにフォールバックし、そのことをここで知らせます。測定できない値は、0ではなく利用できませんと表示されます。

**または、セットアップウィザードに任せます。** `vivarium init`は5ステップのターミナルUIを開きます。このマシンとあなたの`PATH`上のエージェントCLI（Codex、OpenCode、Claude Code、Gemini CLI、Copilot、Qwen Code、Cursor、Aider）を検出し、リソースポリシー（`conservative`、`balanced`、`performance`）を提案し、各エージェントの設定を調整できるようにし、何も書き込む前に設定を表示します。systemdユーザーサービスをインストールして開始するには、`--start-daemon`を追加してください。スクリプト用には、`vivarium init --non-interactive --policy balanced --yes`を使用してください。`--dry-run`は、保存せずに提案された設定を表示します。

**3. ログイン時にデーモンを開始します**

```sh
mkdir -p ~/.config/systemd/user
cp crates/vivarium-cli/systemd/vivarium.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now vivarium.service
```

エージェントはデーモンの`PATH`を継承します。systemdユーザーサービスはユーザー・マネージャの`PATH`を受け取りますが、通常、そこにはエージェントCLIやビルドツールが置かれている`~/.local/bin`や`~/.cargo/bin`のようなユーザーごとのディレクトリは含まれていません。サービスには、あなたのシェルの`PATH`を指定してください（WSLではWindowsの`/mnt/`ディレクトリを除いてください。[既知の制限](#known-limits-in-v01)を参照してください）：

```sh
mkdir -p ~/.config/systemd/user/vivarium.service.d
printf '[Service]\nEnvironment="PATH=%s"\n' \
  "$(printf %s "$PATH" | tr ':' '\n' | grep -v '^/mnt/' | paste -sd: | sed 's/%/%%/g')" \
  > ~/.config/systemd/user/vivarium.service.d/path.conf
systemctl --user daemon-reload
systemctl --user restart vivarium.service
```

`sed`のステップは`%`を二重にします。そうしないとsystemdがそれを仕様子として読み取ってしまいます。`"`または`\`を含むディレクトリ名は、手動でエスケープする必要があります。

**4. エージェントを実行します**

```sh
cd ~/code/my-app
vivarium run codex
vivarium attach <id>       # Ctrl-b d to detach
```

各エージェントは、ブランチ`vivarium/<id>`上の`.vivarium/worktrees/<id>`にある専用のgit worktreeで動作するため、並行するエージェントが互いに上書きしたり、あなたのチェックアウトを上書きしたりすることはありません。

<a id="how-it-works"></a>

## 仕組み

<a id="admission-start-only-what-fits"></a>

### 受け入れ：収まるものだけを開始します

新しいエージェントは、想定メモリが収まる場合にのみ開始されます：

$$
A-H-\sum_{i=1}^{n}\max(0,R_i-U_i)\geq R_{\mathrm{new}}
$$

$`A`$と$`H`$は常に同じドメインから取得されます。Vivariumはすべてのドメイン$`d \in D`$を評価します。ホストと、有限の`memory.max`または`memory.high`を持つ設定されたslice（デフォルトは`vivarium.slice`。グローバル設定の`slice = "…"`でのみ変更可能）およびその祖先です。最もタイトなドメインが実効予算を決定します：

$$
B_{\mathrm{eff}}=\min_{d\in D}(A_d-H_d)
$$

$$
B_{\mathrm{eff}}-\sum_{i=1}^{n}\max(0,R_i-U_i)
\geq R_{\mathrm{new}}
$$

これは、$`A`$と$`H`$を拘束ドメインから取得した最初の不等式です。

| | 意味 | 出典 |
|---|---|---|
| $`A_d`$ | ドメイン$`d`$で現在利用可能なメモリ | ホスト：`MemAvailable`。Cgroup：`memory.max`と`memory.high`のうち有限な小さいほうから、そのcgroupの`memory.current`を差し引いたもの。 |
| $`H_d`$ | ドメイン$`d`$であなたのために空けておくヘッドルーム | デフォルトではドメイン合計の15%です。ホストの場合は`MemTotal`、cgroupの場合は`memory.max`と`memory.high`のうち有限な小さいほうです。任意の動的ヘッドルームは$`H_d=\max(m,\ h\,T_d)+\beta\,T_d\,P`$を使用します。ここで、$`m`$はバイト単位の`headroom_min_mb`、$`h`$は`headroom`、$`\beta`$は`pressure_beta`、$`T_d`$はドメインの合計、$`P`$はメモリPSIの`some avg10`を100で割り、0–1にクランプしたものです。 |
| $`R_i`$ | 起動中または実行中のエージェント、ビルド、Dockerコンテナのリザベーション | エージェントとビルドの履歴が見積もりを提供します。残っているビルドは、利用可能であれば測定された使用量をリザーブします。Dockerは設定されたコンテナ見積もりを使用します。 |
| $`U_i`$ | リザベーション$`i`$がすでに使用しているメモリ | 起動中のエージェントはゼロ、委譲されたエージェントとビルドは`memory.current`、コンテナは`docker stats`です。使用量が不明な場合はゼロとして数えます。 |
| $`R_{\mathrm{new}}`$ | 新しいエージェントまたはビルドのリザベーション | デフォルトでは、過去の実行のp90、履歴がなければ1.5GBです。任意の見積もり設定では、分位点を選択し、それに`estimate_gamma`を掛け、下限`estimate_min_mb`を適用します。設定されたフォールバックは、履歴が空の場合に分位点の代わりに使われます。 |

各リザベーションの未使用部分だけを数えることで、ワークロードがすでに保持しているメモリの二重カウントを避けます。決定は1つずつ行われ、受け入れられたエージェントは直ちにリザーブされるため、リクエストの集中がすべて同時にすり抜けることはありません。それ以外はすべてキューで待ち、インタラクティブがバックグラウンドより優先されます。必要なドメインの制限または使用量を読み取れない場合は、ホストの数値だけでは受け入れず、待ちます（fail-closed、理由は`domain_metrics_unavailable`）。測定の失敗だけでは実行中の作業は停止しません。`vivarium doctor`と受け入れイベントは、どのドメインが予算を拘束したかを示します。他に何も実行されていない状態でも収まらなかったリザベーション――$`\min_{d\in D}(T_d-H_d)`$より大きく、ここで$`T_d`$はドメインの合計です――は、永遠に待たされるのではなく、エージェントを実行した時点で拒否されます。

動的ヘッドルームと見積もりのインフレーションはデフォルトではオフです。任意の係数は、まだワークロードに対して検証されていません。ヘッドルーム設定はデーモン全体に適用され、グローバル設定から読み取られます。

ホストが拘束ドメインである場合、OSが4GBを使用している16GBマシンでは、ヘッドルームを引いてエージェント向けに9.6GBが残ります。1エージェントあたり2.5GBであれば、6件のリクエストのうち3件が直ちに開始し、3件は待ちます。

各エージェントにはハードなメモリ上限も与えられます（デフォルトは見積もりの2×、`hard_limit_factor`）。そのため、暴走したエージェントはまず自身のcgroup制限に達します。これはエージェントを制限するものであり、ホストのOOMを保証するものではありません。

<a id="build-gate-heavy-commands-take-turns"></a>

### ビルドゲート：重いコマンドは順番に実行されます

`npm install`、`pnpm install`、`* build`、`* test`、`cargo *`は小さなshimを経由します。ビルドスロット（デフォルトではコアの4分の1）とメモリが空いたときにのみ実行されます。

ゲートが諦めてそのまま実行することは決してありません。それでは、待っているビルドの群れがクラッシュに変わってしまいます。ビルドが90秒以上待つと、コード75で終了し、明確なメッセージが表示されます：

```
vivarium: timed out waiting for memory. Run the same command again to keep your place in line (currently #3).
```

同じworktreeで同じコマンドを再実行すると、順番待ちでの位置が保持されます。

検証済みの委譲されたエージェント内では、ビルドプロセスはエージェントのワークロード上限の下にある別のcgroupで実行されます。元の命令は、終了時にビルドスロットを返します。子孫がまだ実行中の場合は、cgroupが空になるまで`top`と`ls`に残っているビルドとして表示されます。受け入れ処理はその間、ビルドの測定されたメモリを追跡します。デーモンは再起動後に、実行中のビルドのリザベーションを復元します。

履歴は、利用可能であればcgroupのピークメモリとCPU時間、および各測定値の出典を記録します。ピークにはcgroupに計上されたページキャッシュが含まれ、プロセスRSSより高くなることがあります。スタンドアロンのゲート、委譲されていないエージェント、古いスコープでは、プロセスグループのフォールバックが使用されます。これは同じグループ内の観測可能な子孫を待ち、履歴には`wait4`を使用します。グループを変更するプロセスはこのフォールバックから逃れることができ、`wait4`は並行ビルドのピークを過小評価することがあります。

<a id="under-pressure-the-right-tool-for-each-resource"></a>

### 圧力下で：リソースごとに適切なツールを使います

| 圧力 | Vivariumの対応（順序順） |
|---|---|
| メモリ | 新しい作業の受け入れを停止 → バックグラウンドエージェントを現在の使用量付近にキャップ（余裕があればスワップへ回収） → 退避 |
| CPU | バックグラウンドの優先度を下げる → CPUクォータを設定 → バックグラウンドのビルドプロセスを一時停止 |
| Disk I/O | 対応している場合はI/Oの重みを下げ、そうでなければビルドスロットを減らす |
| スワップの増加 | 新しい作業の受け入れを停止し、次にメモリ圧力として扱う |

メモリ圧力は一時停止で対処されることは決してありません。一時停止されたプロセスはすべてのメモリを保持し続けます。一時停止が使われるのはCPUに対してのみであり、ビルドとテストのプロセスに対してのみで、モデルの応答をストリーミングしているエージェントに対して使われることは決してありません。

退避が必要な場合、アイドルなバックグラウンドエージェントが最初に選ばれ、次に最も大きいエージェントが選ばれます。インタラクティブなセッションは最後です。Dockerのメモリはこの順位付けから除外されます。エージェントを停止してもそのコンテナは停止しないためです。

Vivariumが適用するすべての制御は、それが有効になったことを確認するためにcgroupから読み戻されます。失敗したアクションはバックオフ付きで再試行され、対象のcgroupが消えている場合はそのアクションは破棄され、エージェントのcgroupへの書き込みアクセスが失われた場合は、そのエージェントは`vivarium doctor`で劣化していることが示されます。メモリのキャップが失敗し続ける場合、Vivariumは無限に再試行するのではなく、退避へ進みます。繰り返し失敗した場合は、件数とともに1つの`enforcement_failed`イベントとして報告されます。

<a id="docker-counted-not-controlled"></a>

### Docker：制御せず、数えます

コンテナはDockerデーモンに属し、あなたのエージェントに属しないため、Vivariumがそれらを制限したり停止したりすることは決してありません。ただし、数えることはします。一致した`docker run`コマンドと`docker compose run`コマンドは、エージェントとゲートでラベル付けされます。`docker compose up`と`start`については、Vivariumはそのプロジェクトで開始されたコンテナを拾い上げます。デーモンはDockerイベントを追跡し、`docker ps`と照合して、各コンテナをIDで追跡するため、切り離された実行や再起動ポリシーによる再起動もカバーされます。各実行中のコンテナは、設定された見積もりから`docker stats`で測定した使用量を差し引いたものをリザーブし、下限はゼロです。そのリザベーションはコンテナが停止したときに解放されます。リザベーションはデーモンの再起動を生き延びます。

Dockerに到達できない場合、新しいDockerコマンドは実行中にゲートのリザベーションを保持し、既知のコンテナのリザベーションはDockerが再び応答するまで保持されます。

<a id="snapshots-what-comes-back"></a>

### スナップショット：戻ってくるもの

退避の前に、エージェントのworktreeは`refs/vivarium/<id>/cp-<n>`配下のコミットオブジェクトとして保存されます。あなたのブランチ、履歴、作業ツリーには触れられません。

| 復元されるもの | 復元されないもの |
|---|---|
| 追跡中のファイル、および`copy_untracked`に列挙した未追跡ファイル | モデルの会話の状態、実行中のテスト、バックグラウンドプロセス、データベースの変更、外部API呼び出し |

`vivarium resume`は現在のファイルで続行します。ファイルがロールバックされるのは、あなたが`vivarium restore <id> --cp <n>`で求めた場合のみであり、その場合でも現在の状態が先に保存されます。

<a id="ownership-three-records-must-agree"></a>

### 所有権：3つの記録が一致しなければなりません

Vivariumがプロセスに作用するのは、自身のデータベースレコード、tmuxセッションのメタデータ、および`/proc`（開始時刻、cgroup、親チェーン）がすべて、それがVivariumに属していることで一致する場合のみです。たとえばPIDが再利用されたためにどれかが一致しない場合、そのプロセスは測定されますが、シグナルを送られることは決してありません。デーモンが再起動した後、すべてのエージェントは何かに触れる前にこの方法で再確認されます。

<a id="commands"></a>

## コマンド

| コマンド | 内容 |
|---|---|
| `vivarium run <agent> [--prio interactive\|background] [--memory-reserve <サイズ>] [--memory-max <サイズ>] [--cpu-max <コア\|%>] [--mode terminal\|stdio\|pty]` | 現在のリポジトリでエージェントを開始するか、キューに入れます |
| `vivarium exec --agent <agent> --worktree <path> -- <cmd>` | 受け入れ（admission）の下で、同じPIDで実行します（tmuxなし） |
| `vivarium ls` | 状態、優先度、理由とともにエージェントを一覧表示します |
| `vivarium top` | ライブビュー：状態、メモリ、CPU、圧力、停止した理由 |
| `vivarium attach <id>` | エージェントのターミナルを開きます |
| `vivarium stop <id>` | エージェントと、それが開始したすべてを停止します |
| `vivarium resume <id>` | 現在のファイルで再び開始します |
| `vivarium restore <id> --cp <n>` | 現在の状態を保存し、スナップショット`n`へロールバックします |
| `vivarium gate --class build -- <cmd>` | ビルドゲートを経由してコマンドを実行します（shimが使用します） |
| `vivarium event <type>` | フックからエージェントの状態を報告します |
| `vivarium events --follow` | イベントをJSONLとしてストリーミングします |
| `vivarium doctor` | このマシンが何をサポートしているか確認します |
| `vivarium init` | ターミナルウィザードでこのマシンをセットアップします：ポリシー、エージェント、設定、任意のsystemdサービス |
| `vivarium config [--edit]` | 各値の出典とともに実効設定を表示するか、グローバル設定を編集します（保存前に検証されます） |
| `vivarium daemon` | デーモンをフォアグラウンドで実行します |

<a id="agent-states"></a>

### エージェントの状態

| 状態 | 意味 |
|---|---|
| `Queued` | メモリを待っています |
| `Starting` | 受け入れ済み；worktreeとターミナルを準備中です（メモリはすでにリザーブされています） |
| `Running` | 動作中です |
| `Gated` | ビルドスロットを待っています |
| `WaitingInput` | あなたの対応が必要です |
| `Idle` | ターンを終えました |
| `Throttled` | 圧力下で速度を落とされています |
| `Evicted` | メモリのために停止し、スナップショットを保存済みで、キューに戻っています |
| `Error` | エラーで終了しました |
| `Done` | 終了しました；worktreeは保持されています |

終了したもののプロセスを残しているビルドは、そのエージェントの隣に、測定されたメモリとともに残っているビルドとして表示されます。そのプロセスが終了するまで表示されます。

<a id="supported-agents"></a>

### サポートされているエージェント

| エージェント | 状態 |
|---|---|
| Codex | 実際のCLIでL2検証済み（0.172.0）：headless実行、構造化イベント、セッションID、再開の継続性、キャンセル、終了コード。ターミナルモードでは、worktree内のみで設定される`notify`フックからも状態を取得します。あなたのCodex設定は変更されません |
| Claude Code | 実際のCLIでL2検証済み（2.1.339）：headless stream-jsonの解析、セッションID、再開の継続性、キャンセル、終了コード |
| Gemini CLI | ターミナルモードのアイドル状態を検証済み（ツリーの内包、制限、停止、再起動）。Headlessはブロックされています：検証ホストではログインされていません |
| OpenCode | 部分検証：ターミナルアイドルを検証済み。Headlessイベントの解析とセッションIDの位置は確認できましたが、検証ホストにはプロバイダが接続されていない（フリーモデル上限）ため、実際のターンは未検証です |
| Copilot | 実際のCLIでL2検証済み（バナー1.0.124／セッション1.0.123）：headless実行、構造化イベント、セッションID、再開の継続性、キャンセル、終了コード |
| Qwen Code | ターミナルアイドルを検証済み。Headlessはブロックされています：検証ホストでは認証タイプが設定されていません |
| Cursor | ターミナルアイドルを検証済み。Headlessはブロックされています：検証ホストではログインされていません |
| Aider | ターミナルアイドルを検証済み。Headlessはブロックされています：検証ホストにAPIキーがありません。Aiderには上流に構造化出力とセッションIDがありません |
| その他のターミナルCLI | `cmd = "..."`とともに`[agents.<name>]`を追加してください（汎用アダプタ：L1リソース制御のみ） |

上の表の「検証済み」は、実際のCLI自体のプロトコルをVivariumのアダプタのパーサーで確認したという意味です。Vivarium自身がプロバイダのセッションIDを追跡したり、プロバイダのセッションを再開したりする機能はまだありません。

すべてのエージェントは、同じ受け入れ処理、ビルドゲート、圧力処理、スナップショット、きれいな停止を受けます。すべてのエージェントについて、Vivariumはtmuxペインを読み取ります。認識された承認プロンプトは`WaitingInput`として表示され、しばらく活動がない場合は`Idle`として表示されます。どのエージェント自身のフックも、`vivarium event`で状態を報告できます。

<a id="configuration"></a>

## 設定

グローバル設定は`~/.config/vivarium/vivarium.toml`にあります。リポジトリは`.vivarium/vivarium.toml`でそれらを上書きできます。

起動時には、キューに入った後や`vivarium resume`の後も含め、Vivariumは保存されたエージェントのコマンドとフックを、現在のグローバル設定および組み込みのデフォルトと照合します。どちらかが異なる場合、またはエージェント定義が削除された場合、起動は`provider_changed`で失敗します。更新されたコマンドまたはフックを使用するには、以前の信頼された定義を復元するか、新しいエージェントを開始してください。再開時には、エージェントの保存されたリソース設定が引き続き使用されます。

```toml
slice = "vivarium.slice"     # workload slice name (global config only)

[admission]
headroom = 0.15              # share of each memory domain kept free for you
dynamic_headroom = false
headroom_min_mb = 0
pressure_beta = 0.0
default_estimate_mb = 1500   # estimate for an agent with no history
estimate_quantile = 0.90
estimate_gamma = 1.0
estimate_min_mb = 0
max_agents = 8
hard_limit_factor = 2.0      # memory cap = estimate x 2

[pressure.memory]
psi_some_avg10 = 10          # stop admitting new work
psi_full_avg10 = 5           # start evicting

[pressure.cpu]
psi_some_avg10 = 40          # pause background builds
thaw_after_s = 30

[gate.build]
tokens = "auto"              # max(1, cores / 4)
max_wait_s = 90
match = ["npm install", "pnpm install", "* build", "* test", "cargo *"]

[external.docker]
match = ["docker build *", "docker run *", "docker compose *"]
reserve_mb = 2048            # Docker is reserved for, not controlled

[agents.codex]
cmd = "codex"
hooks = "codex-notify"

[worktree]
copy_untracked = [".env", ".env.local"]
```

`[gate.build]`の`fail_open = true`は意図的に拒否されます。

<a id="integrations"></a>

## 統合

何もかもが、`$XDG_RUNTIME_DIR/vivarium.sock`にあるローカルソケット（改行区切りのJSON-RPC 2.0）を通じてVivariumを駆動でき、またはそのイベントストリームを追跡できます：

```sh
vivarium events --follow
```

```json
{"ts":"2026-12-07T10:52:03+09:00","agent":"a3f2","type":"state","from":"Running","to":"Evicted","reason":"memory_psi_full","mem_mb":2140,"snapshot":"cp-1"}
```

イベントタイプには`state`、`build_lingering`、`enforcement_failed`が含まれます。

ソケットが受け付ける接続は、あなた自身のユーザーからのもののみです。通常のリクエストと長期セッション（ゲートの待ち、`events --follow`、`attach`）は、それぞれ32接続の別々のプールを持っています。そのため、待っているビルドの山が`vivarium ls`をロックアウトすることは決してありません。クライアントは最初のリクエストを5秒以内に送信しなければならず、通常の接続は30秒アイドル状態が続くと閉じられ、リクエスト行は128 KiBに制限されます。プールが満杯の場合、デーモンは`vivarium daemon is busy, retry`と応答します。ゲートはその待ち時間の制限内で自動的に再試行します。

<a id="faq"></a>

## FAQ

**macOSやWindowsでも動作しますか？**
まだです。現在はLinuxとWSL2です。macOSは、cgroupがないため強制力が弱くなりますが、予定されています。

**Dockerコンテナを制御しますか？**
いいえ。受け入れ処理でメモリを数え、Dockerに任せます。[Docker：制御せず、数えます](#docker-counted-not-controlled)を参照してください。

**ビルドに待つよう指示された場合、エージェントは失敗しますか？**
ゲートは75（`EX_TEMPFAIL`）で終了し、エージェントに再試行するよう促すメッセージを表示します。再試行しても順番待ちでの位置は保持されます。

**デーモンがクラッシュしたらどうなりますか？**
エージェントは実行を続けます。デーモンが戻ってきたら、再び制御を引き継ぐ前に各エージェントを再検証します。

**エージェントが停止した理由を確認できますか？**
はい。`vivarium top`と`vivarium ls`に理由が表示され、すべての状態変更は`vivarium events`で確認できます。

<a id="contributing"></a>

## コントリビューション

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -- --ignored   # real cgroups, gate and Docker; needs a systemd user session
```

ワークスペースには6つのクレートがあります。`vivarium-core`（スケジューリングロジック、I/Oなし）、`vivarium-sys`（Linuxプラットフォームレイヤー）、`vivarium-daemon`（ソケットAPI、SQLite、スケジューラループ）、`vivarium-providers`（CLIごとのアダプタ）、`vivarium-mock-agent`（テストエージェント）、`vivarium-cli`（`vivarium`バイナリ）です。設計ドキュメントは[`docs/design`](docs/design/vivarium-resource-scheduler.md)にあります（韓国語）。

---

<a id="notice"></a>

## お知らせ

- **初期リリースです。** v0.1は最初のリリースです。コマンド、設定、ソケットAPIは1.0前に変更される可能性があります。失うわけにはいかない作業のための唯一のセーフガードとしては頼らないでください。いつもどおり作業をコミットしてください。
- **プラットフォームカバレッジ。** WSL2（カーネル6.18、tmux 3.6、systemdユーザーセッション）でテストされています。他のLinuxディストリビューションでも動作する見込みですが、まだテストされていません。WSL2ではI/Oコントローラが委譲されていないため、ディスク圧力はビルドスロットを減らすことでのみ処理され、Windowsホスト側のメモリ圧力は見えません。
- **ベンチマークはまだ1つだけです。** [v0.1リリースノート](https://github.com/Duioolllll/Vivarium/releases/tag/v0.1)には、WSL2ホストでのエンドツーエンドの測定が1つ含まれています。スワップなしの2560 MiBのsliceで6つのエージェントを実行しました。Vivariumなしでは6つのうち最大4つしか完了せず、残りはメモリ不足で強制終了されました。Vivariumありでは6つすべてがOOM killなしで完了し、エージェントがキューで待った分だけ時間がかかりました。これは1台のホストでの1つの合成ワークロードの結果であり、OOM killを防ぐ保証ではありません。各制御メカニズムは個別にも測定しています（[結果](docs/spike-results/003-ownership-resource.md)）。他のスケジューラとの比較は公開していません。
- **既知のギャップ。** `WaitingInput`に対するデスクトップ通知はまだ実装されていません。アイドルな開発サーバーの検出は実装されていないため、メモリへの対応はスロットリングから直接退避へ進みます。Dockerの追跡は、WSL2上のネイティブDockerでのみテストされています。Docker DesktopとリモートDockerエンドポイントは未テストです。
- **任意チューニングは未検証です。** 動的ヘッドルーム（`dynamic_headroom`、`pressure_beta`）と見積もりのインフレーション（`estimate_quantile`、`estimate_gamma`）はデフォルトでオフです。その係数は、実際のワークロードに対してまだ検証されていません。
- **長時間のストレステストはまだです。** v0.1はテストスイート、実際のcgroupでのテスト、スモークテストで確認しました（[リリースノート](https://github.com/Duioolllll/Vivarium/releases/tag/v0.1)）。長時間のストレステストはまだ実施していません。
- **ライセンス。** Vivariumは[Apache License 2.0](LICENSE)のもとでライセンスされています。

<a id="known-limits-in-v01"></a>

### v0.1の既知の制限

- **WSLの`PATH` shim。** エージェントの起動ごとに、デーモンは自身の`PATH`上のすべてのディレクトリをスキャンし、一致する実行可能ファイルごとにshimを書き込みます。デフォルトの`* build`パターンと`* test`パターンでは、見つかるすべての実行可能ファイルが対象です。インタラクティブなWSLシェルから起動されたデーモンは、通常、`/mnt/c`配下のWindowsディレクトリを`PATH`に含んでおり、そこにある数千ファイルを確認するのは遅くなります。あるWSL2ホストでは、6,822のshimとエージェント起動あたり約21 sを要しました。`/mnt/`ディレクトリを取り除いた場合は、約1,370のshimと0.6 sでした。`/mnt/`を除外しつつ、エージェントに必要なLinuxディレクトリを保持した`PATH`でデーモンを起動してください（ステップ3で、systemdサービスについてこれを示しています）。トレードオフとして、`dotnet.exe`のようなWindows実行可能ファイルは、エージェント内で見つからなくなり、ビルドゲートの対象にもならなくなります。スキャンの制限はまだ実装されていません（キャッシュを予定、D59/D90）。
- **容量低下後も残るリザベーション。** エージェントがキューに入った後に受け入れ容量が低下した場合――たとえばcgroup制限が引き下げられた場合――リザベーションは拒否も失敗もされません。エージェントは`Queued`のまま、順番待ちでの位置を保持し、理由として`reservation_exceeds_capacity (Reservation of … MiB exceeds admission capacity of … MiB. Lower memory_reserve_mb, raise the cgroup memory limit, or reduce headroom.)`を表示します。再び受け入れられるのは、容量が許す場合のみです。待ち続けたくない場合は、`vivarium stop <id>`で停止してください。
- **DockerデーモンはIDではなくソケットによって区別されます。** Vivariumは、Dockerデーモンに到達するために使用するソケットまたはコンテキストによってそれを認識します。追跡中のコンテナを起動したコンテキストまたはソケットが、コンテナの実行中に別のデーモンに到達するようになった場合（たとえば、コンテキストやソケットのsymlinkが向け直された場合）、そのデーモンのコンテナ一覧にはそのコンテナは含まれません。このホスト上のデーモンについては、コンテナのcgroupがまだ埋まっている間、Vivariumはリザベーションを保持します。cgroupがここから見えないコンテナ（リモートデーモン、Docker DesktopのVM）や、カスタムcgroup親を使用するコンテナについては、リザベーションが早期に解除されることがあり、同じフルIDを持つコンテナを列挙する置き換え先デーモンによって計上が止まることもあります。逆に、そのような切り替えの後、同じコンテナが時々二重に計上されることがあります。IDによるデーモンの識別はまだ実装されていません。
- **起動中のエージェントの停止。** `Starting`エージェントに対する`vivarium stop`は、すでに実行中の起動ステップ（shimのインストールを含む）を中断しません。キャンセルは起動ステップの間でのみ確認されるためです。停止が有効になるのは、そのステップが終了したときです。WSLデーモンの`PATH`にWindowsディレクトリがある場合、測定では最大約17 sかかりました。切り詰めた`PATH`では十分に1秒未満でした。デーモンは各停止リクエストに最大240 sを与え、デフォルトではCLIは応答を最大270 s待ちます（`VIVARIUM_RPC_TIMEOUT_SECS`でこれを大きくでき、`0`で無効化できます）。CLIが待つのを止めても、停止はデーモンに記録されたままになります。
