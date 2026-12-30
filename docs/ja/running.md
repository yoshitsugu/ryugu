# Ryugu を実行する

> ステータス: 現在のユーザーガイドです。英語版（正本）: [../running.md](../running.md)。

[初回実行](../../README.md#try-the-demo) · [Claude Code](#use-claude-code-for-real-requests) · [対話型ターミナル](#interactive-terminals) · [リモートの Chief](#connect-to-another-chief) · [ワーカーの上限](#worker-limits) · [安全性](#safety-model)

<a id="use-claude-code-for-real-requests"></a>

## 実際のリクエストに Claude Code を使う

**信頼できるリポジトリを使ってください。** ワーカーはあなたのユーザーとして
実行されます。Chief は会話とタスクの文脈を Claude に送り、ワーカーは
ファイルの内容を送ることがあります。アクセスを許可する前に
[安全性モデル](#safety-model)を読んでください。

デーモンのホストで Claude Code にサインインしてください。デーモンが
PATH 上で `claude` と `ryugu-cli` の両方を見つけられるようにしてください。
ソースビルドの場合は、デーモンを起動するシェルで、リポジトリのルートから
次のコマンドを実行してください。

```bash
export PATH="$PWD/target/debug:$PATH"
mkdir -p ~/.config/ryugu
cp -n packaging/claude/claude-settings.json ~/.config/ryugu/claude-settings.json
```

インストーラはすでに[権限設定](../../packaging/claude/claude-settings.json)を
提供しています。既存のファイルがある場合は、権限ルールと
`PermissionRequest` フックを比較してください。コピーコマンドは既存の
ファイルを保持します。

次の 2 つのエントリを `~/.config/ryugu/config.json` にマージしてください。

```json
{
  "manager_cmd": ["ryugu-cli", "claude-manager"],
  "worker_cmd": ["ryugu-cli", "claude-worker"]
}
```

設定を適用するためにデーモンを再起動してください。デモをフォアグラウンドの
ターミナルで起動していた場合は、まず Ctrl+C で止めてください。リポジトリの
ルートから、`./target/debug/ryugu-daemon --allowed-root "$HOME/src"` で
再び起動してください。別のターミナルで `./target/debug/ryugu-cli doctor` を
実行し、接続、ワーカーコマンド、Claude の設定を確認してください。

### レポート要約のために何が送られるか

新しいレポートについては、Claude Code 上で動く Chief が、要約が 240 文字を
超える場合、空でない行が少なくとも 3 行ある場合、または複数の `PR #` への
言及がある場合に、バックグラウンドで追加の呼び出しを 1 回行います。
タイトル、要約、未解決の問題を、ツールを無効にした状態で Claude に
送ります。日次ビューには、要点、最大 3 つのアクション、文脈が、展開可能な
原文と並んで表示されます。このベストエフォートのステップは 16 KiB を超える
入力をスキップし、再起動や過負荷時には落とされることがあります。要約が
失敗しても原文のレポートは利用できます。要約が作業を承認したり、タスクを
キューに入れたりすることはできません。

## エージェントツール、モデル、effort を選ぶ

Chief とワーカーは Claude Code、Codex、pi、Mistral Vibe の上で動きます。
デーモンの設定でツールを指定し、ツールのデフォルト以外を使いたい場合は
モデルと effort も指定してください。

```json
{
  "manager_cmd": ["ryugu-cli", "manager", "--agent", "codex", "--effort", "low"],
  "worker_cmd": ["ryugu-cli", "worker", "--agent", "claude", "--model", "opus"],
  "worker_cmds": {
    "claude": ["ryugu-cli", "worker", "--agent", "claude"],
    "claude-interactive": ["ryugu-cli", "worker", "--agent", "claude", "--interactive"],
    "codex": ["ryugu-cli", "worker", "--agent", "codex", "--effort", "high"],
    "codex-interactive": ["ryugu-cli", "worker", "--agent", "codex", "--interactive"],
    "pi": ["ryugu-cli", "worker", "--agent", "pi", "--model", "anthropic/claude-sonnet-5-5"],
    "pi-interactive": ["ryugu-cli", "worker", "--agent", "pi", "--interactive"],
    "vibe": ["ryugu-cli", "worker", "--agent", "vibe"],
    "vibe-interactive": ["ryugu-cli", "worker", "--agent", "vibe", "--interactive"]
  }
}
```

`--model` と `--effort` は各ツール自身の表記で渡されるため、そのツールが
受け付ける名前を使ってください。`--arg X`（繰り返し可能で、`--` で始まる
値には `--arg=--flag`）は、その他の任意の引数をツールに渡します。
`claude-worker`、`claude-manager`、`codex-manager` は短縮形として残ります。
既知のツールを指定しないコマンドや、Chief に `--interactive` を求める
コマンドは、起動時にデーモンを止めます。Rex バックエンドでは、どのツールで
あってもすべてのワーカーが Rex セッションで実行されます。

| | Claude Code | Codex | pi | Mistral Vibe |
|---|---|---|---|---|
| Chief | ツールなし | 読み取り専用サンドボックス、あなたの設定なし | ツール、拡張、MCP なし | 承認ポリシー `ask`: 承認が必要なものは実行されない |
| ワーカーの承認 | Inbox | Inbox（ワークスペース内への書き込みには不要） | シェルコマンド、ワークスペース外への書き込み、その他のツールは Inbox | シェルコマンド、ワークスペース外への書き込み、その他のツールは Inbox。Ryugu プラグインが必要 |
| 同じセッションでのフォローアップ | はい | はい | はい | はい（モデルと effort は最初に設定したまま） |
| `--interactive` | はい | はい | はい | はい |

各ワーカーが尋ねずにできること:

- **すべてのツール**: 単純な `ryugu-cli` ワーカーコマンド（`report-result`、
  `ask-human`、`todo-add` など、それに何も連結されていないもの）は、承認
  フック自体によって許可されます。サンドボックス化されたツールはデーモンに
  到達する前に尋ねなければならず、その質問はあなたに向けたものでは
  ありません。
- **Codex** はワークスペースと `/tmp` の中へ書き込み、どこからでも
  読み取ります。ネットワークとそれ以外の場所への書き込みは Inbox に
  尋ねます。どこからでも読み取れることには、Ryugu の状態ディレクトリと
  その operator トークンも含まれます。サンドボックスは、ワーカーが尋ねずに
  トークンを使うことを防ぎますが、トークンを運ぶコマンドの承認カードは
  他のカードと同じように見えるため、`ryugu-cli` コマンドのカードは
  読んでください。Ryugu はそのフックを
  `--dangerously-bypass-hook-trust` 付きで渡します。これは、あなた自身の
  Codex 設定のフックも、その信頼チェックなしに実行します。Codex は、
  対話型ワーカーがディレクトリで初めて実行されるときに、ターミナルで
  フォルダ信頼の質問を表示します。そこで答えてください。
- **pi** には独自の承認プロンプトがないため、ワーカーは各ツール呼び出しに
  ついて `ryugu-cli` に尋ねる小さな拡張を読み込みます。下記の Vibe の
  プラグインと同じです。すでに別の方法で pi を制限している場合は、
  `--no-inbox-approvals` で尋ねることを省略できます。
  どちらの設定でも、拡張はワーカーの質問、完了報告、報告に添えた TODO も
  Ryugu に届けます。ワーカーはそれらを JSON として書いてターンを終え、拡張が
  ワーカーのシェルの外で `ryugu-cli` を実行します。そのため、サンドボックス内の
  シェルにデーモンのソケットや認証情報を渡す必要はありません。Inbox で質問に
  答えると同じセッションで作業が続き、Ryugu が受け付けなかったものは、直せる
  ようにワーカーへ戻ります。デーモンは再起動すると、どのツールのワーカーも
  引き継ぎません。開いている質問は閉じ、答えを待っていた実行は終わります。
  そのあとの報告は作業ログにだけ残ります。pi 0.87 以降が必要です。収集タスクの
  `todo-candidates` など、ほかの `ryugu-cli` ワーカーコマンドは、これまでどおり
  シェルで実行します。ほかの拡張が出す権限の確認には、pi の端末で答えます。
- **Vibe** は、Vibe がすべてのセッションで読み込むプラグインを通じて
  尋ねます。`ryugu-cli install-skills --agent vibe` でインストールして
  ください。これは `~/.vibe/plugins/ryugu` を書き込みます（`VIBE_HOME` が
  尊重されます）。そのフックは、Ryugu が起動していない Vibe では何も
  しません。ワーカーは Vibe を `auto-approve` ポリシーの下で実行し、
  代わりにプラグインのフックが判断します。プラグインがない場合、または
  このバージョンの `ryugu-cli` と異なるプラグインの場合、Vibe ワーカーは
  起動を拒否します。何も尋ねるものがなくなるためです。ワーカーは、あなたの
  設定がプラグインをオフにしている場合でもプラグインをオンにします。
  管理者の設定だけがオフのままにでき、`auto-approve` を禁じる設定があると、
  ワーカーは Inbox が許可したものを実行できなくなります。あなた自身の
  Vibe セッションではプラグインのフックは何もしませんが、そのスキルは
  一覧表示されます。`~/.vibe/hooks.toml` や他のプラグインのフックも実行
  され、一部は Ryugu の後に実行されます。ツール呼び出しを書き換えるフックは、
  Inbox が表示したものと異なるものにすることができます。

  pi と Vibe については、フックは読み取り、ツール自身の記録管理（Vibe の
  to-do リスト、そのプロセス出力、同じフックの下で実行されるその
  サブエージェント）、ワークスペース内への書き込みを通します。シェル
  コマンド、それ以外の場所への書き込み、その他すべてのツールは Inbox に
  尋ねます。ワークスペースの `.git`、`.vibe`、`.pi`、`.agents`、`.claude`、
  `.codex` への書き込みも同様です。これらは後でコードを実行するためです。
  パスはシンボリックリンクをたどった後に判定されます。Ryugu の状態
  ディレクトリと設定ディレクトリは、その中のワーカー自身のワークスペースを
  除き、ファイルツールに対して閉じられています。シェルコマンドは、あなたが
  承認すれば依然としてそれらを読み取ることができます。

レポート要約と使用量メーターは下記で Claude Code について説明されています。
要約はすべてのツールで動作し、使用量メーターは Claude Code と Codex でのみ
動作します。

## スキルとしての Chief のプロンプト

Ryugu が同梱するプロンプトは、`ryugu-cli` に組み込まれたエージェント
スキルです。

| スキル | 内容 |
|---|---|
| `ryugu-chief` | `chief.md`（Chief のチャットターンのプロンプト）と `digest.md`（レポート要約のプロンプト） |
| `ryugu-collect` | [収集タスク](../archive/usage-flows.md#collect-todos-on-a-schedule)が TODO 候補と待っている返信をどう報告するか |

Ryugu はそれらをインストールしなくても動作します。読んだり変更したりする
ためにインストールしてください。

```bash
ryugu-cli install-skills --agent claude,codex,agents   # or --dir PATH
ryugu-cli install-skills                               # show what is installed
```

`claude` は `~/.claude/skills` に、`codex` は `~/.codex/skills` に、`pi` は
`~/.pi/agent/skills` に（`CLAUDE_CONFIG_DIR`、`CODEX_HOME`、
`PI_CODING_AGENT_DIR` が尊重されます）、`vibe` は
`~/.vibe/plugins/ryugu/skills` の Ryugu プラグインにプラグインのフックと
ともに、`agents` は複数のツールが読む `~/.agents/skills` に書き込みます。

- **Chief** は毎ターン、自身のツールのディレクトリから、次に
  `~/.agents/skills` から `ryugu-chief` を読み、どちらにも見つからない
  ファイルについては組み込みプロンプトを使います。Chief はツールなしで
  実行されるため、`ryugu-cli` がファイルを読みます。エージェントが読み込む
  必要のあるものはありません。
- **収集ワーカー** は常に、そのブリーフに組み込みのステップを受け取り、
  そのツールにそのスキルがある場合は `ryugu-collect` にも従うよう指示
  されます。ソースごとの独自のステップをインストール済みのコピーに追加して
  ください。両者が異なる場合は、ブリーフが優先されます。

これらのディレクトリ内のファイルは Chief の指示となり、Chief はワーカーを
起動できます。そこにある `ryugu-chief` は、他のインストーラも書き込む
`~/.agents/skills` を含め、ツール自身の設定のように扱ってください。

編集したファイルが上書きされることは決してありません。再びインストール
しても保持されて一覧表示され、`--force` がそれを置き換えます。Ryugu を
アップグレードした後は、`ryugu-cli install-skills` を実行して、インストール
済みのコピーが新しいバージョンと異なるかどうかを確認してください。古い
`chief.md` は、それ以降に追加されたアクションを知りません。Chief が組み込み
プロンプトと異なるコピーを使っている間は、毎ターン、デーモンのログに
その旨が表示されます。

Codex 上の Chief は、読み取り専用サンドボックスで、あなたの `config.toml`
なしに `codex exec` を実行するため、MCP サーバーは得られず、`--model` が
別途指定しない限り Codex のデフォルトモデルを使います。Codex はそこで
シェルを保持するため、Codex 上の Chief はデーモンのユーザーが読める
ファイルを読むことができます。Vibe はそのコネクタが追加するツールを保持
します。承認が必要な呼び出しは拒否され、各 Chief ターンは Vibe セッション
として保存されます。

## 作業ログ

**作業ログを見る** を押すと、ワーカーの発言と実行したことが、実行中でも
表示されます。実行中の作業の詳細には、何も開かなくても最後の 3 手が出ます。
Ryugu はこれらを、ワーカーが実行されるホストでワーカーのツールが保持する
トランスクリプトから読み取ります。

| ツール | トランスクリプト | 場所を変える変数 |
|---|---|---|
| Claude Code | `~/.claude/projects/*/<session-id>.jsonl` | `CLAUDE_CONFIG_DIR` |
| pi | `~/.pi/agent/sessions/*/*_<session-id>.jsonl` | `PI_CODING_AGENT_DIR`、`PI_CODING_AGENT_SESSION_DIR` |
| Codex | `~/.codex/sessions/*/*/*/rollout-*-<codex-id>.jsonl` | `CODEX_HOME` |

Codex はセッションの ID を自分で決めます。Ryugu が Codex ワーカーに渡すフックが、
その ID をワーカーのホストの
`~/.local/state/ryugu/codex-sessions/<session-id>.seen` に書き、作業ログは
それをたどります。`ryugu-cli` を通さず `codex` を直接起動するワーカーコマンドには
このフックがないため、履歴は見つかりません。

変数には絶対パスを書いてください。このマシンではデーモンに、リモートホストでは SSH ログインに設定
されたものを使います。リモートのトランスクリプトは SSH 経由で読み取ります。
ローカルの Rex ワーカーは Rex サーバーの環境で実行されるため、Rex サーバーと
デーモンに同じ `HOME` と変数を与えてください。pi の設定 `sessionDir` は
読みません。

print ワーカーと対話型ワーカーの両方にトランスクリプトがあります。まだ
終わっていないコマンドの出力は入りません。続きの作業が別のツールで実行
されると、作業ログには最後に書いたツールのものが出ます。Mistral Vibe、
シミュレーション、採用されたワーカーには、Ryugu が読めるトランスクリプトが
ありません。その場合と、最後の実行が失敗した場合は、作業ログにその実行の
標準出力が出ます。それより前の実行の履歴があれば、その上に残ります。
いちばん新しいトランスクリプトが最後の実行とは別のツールのものであるとき
(最後の実行のものが削除された場合など)も、その標準出力を知らせとともに
出します。

Claude Code はデフォルトで 30 日後にトランスクリプトを削除します
（`cleanupPeriodDays`）。トランスクリプトの形式はリリース間で変わることが
あるため、Ryugu が認識しないエントリはスキップされます。権限がなくて
読めないディレクトリは飛ばして探し、作業ログにその場所を出します。

Codex が圧縮またはアーカイブしたセッションは読みません。長くかかるコマンドは、
終わる前に Codex がいったん結果を受け取り、`write_stdin` か `wait` で残りを
待つため、作業ログでは待っているほうが実行中と出ます。新しい Codex のモデルは、
スクリプトの中からコマンドを実行します。スクリプトがエラーで止まったとき
（中の操作が拒否され、スクリプトがそれを受け止めなかったときを含む）は失敗と
出ますが、中のコマンドの終了コードが 0 以外だっただけのときは失敗と出ません。

```bash
ryugu-cli transcript --worker WORKER_ID [--follow] [--json]
```

別のツールで続きを実行したときのように、ワーカーの読むファイルが別のものに
替わると、`--follow` のようにトランスクリプトを追うビューは、新しいファイルの
末尾を表示します。同じ名前のまま置き換えられたファイルには、すでに読み取った
ものより短い場合にのみ気づきます。すでにその地点を超えて成長した置き換えは、
同じバイトオフセットから読み続けられます。

`--json` では、ワーカーの履歴に最新のタスク 200 件とリクエスト 500 件が
一覧表示され、要約は 1,000 文字で切り取られ、JSON 全体で最大 3 MiB です。
`tasks_omitted` と `requests_omitted` は、省略された古いものの数を数えます。

`--json` では、`entries` に作業の各手が入ります。`kind` が `compact` の
ものは、それより前の会話の代わりになる要約です。`--follow` では、その直前に
出力した `assistant` に同じ文が入っていることがあります。

`--json` では、上の場合と履歴を読めなかった場合に、`output` が最後の実行の
標準出力を持ちます。
読めなかったときと、実行を始められなかったときは、`output_error` がその理由を
持ちます。`output_run` はどの実行のものかを示します。

トランスクリプト内のツール出力には秘密情報が含まれることがあります。
operator だけがそれを読み、Chief には送られません。

<a id="interactive-terminals"></a>

## 対話型ターミナル

すべての Claude Code ワーカーを対話型にするには、デーモンの設定で
`"backend": "rex"` と
`"worker_cmd": ["ryugu-cli", "claude-worker", "--interactive"]` を設定して
ください。承認と結果は依然として Ryugu を通ります。Claude Code が
リポジトリを信頼するかどうか尋ねた場合は、ターミナルでプロンプトを自分で
確認してください。Ryugu は、1 分経っても起動していないワーカーを報告
します。[Rex 統合](application-structure.md)を
参照してください。

print モードをデフォルトのままにし、Chief がタスクごとに
対話型モードを選べるようにするには、`worker_cmds` で両方のコマンドを
設定してください。

```json
{
  "backend": "rex",
  "manager_cmd": ["ryugu-cli", "claude-manager"],
  "worker_cmd": ["ryugu-cli", "claude-worker"],
  "worker_cmds": {
    "claude": ["ryugu-cli", "claude-worker"],
    "claude-interactive": ["ryugu-cli", "claude-worker", "--interactive"]
  }
}
```

Chief は、ユーザーが途中で介入する作業、またはターミナルで追いたい作業に
対してのみ、対話型コマンドを選びます。コード変更、調査、レビュー、無人の
作業はデフォルトのままです。

ワーカーの作業を選んで **端末で操作する** を押すと、詳細エリアにその
ターミナルが開きます。このボタンは対話型ワーカーのときだけ出ます。ほかの
ワーカーは入力を受け取らず、生の出力はワーカーのメニューの **標準出力** で
見られます。そうした実行がパスフレーズなどの入力待ちで止まったときは、
作業をキャンセルし、対話型のコマンドで始め直してください。
ターミナル出力または入力フィールドをクリックしてフォーカスして
ください。フィールドが空の場合、矢印キー、Enter、Esc は実行中のワーカーに
送られます。メッセージを編集中、または IME で変換中の場合、フィールドが
それらのキーを保持します。入力後に Enter を押すとメッセージが送信されます。
画面上のボタンも、表示されている attempt にそれぞれ 1 つのキーを送ります。
Ryugu が信頼プロンプトに自動で答えることは決してありません。キーサポートの
ない古いローカルデーモンは、ライブブロックが一意に特定される場合にローカルの
Rex CLI を使うことができます。**Back to overview** を使って、ターミナルを
閉じずにタスクに戻ってください。

<a id="connect-to-another-manager"></a>
<a id="connect-to-another-chief"></a>

## 別の Chief に接続する

各デーモンには Chief が 1 つあります。デーモンごとに接続プロファイルを追加し、
GUI の接続メニューを使って切り替えてください。クライアントでは
[SSH とトークンのセットアップ](wsl2-windows.md#6-place-the-operator-token-and-connection-profile)に
従ってください。[プロファイルテンプレート](../../packaging/profile.example.json)を
`~/.config/ryugu/profiles/desktop.json` にコピーし、SSH ホストとリモート
ソケットを調整してください。対応する operator トークンは非公開に保って
ください（モード 0600）。

```bash
ryugu-cli --profile desktop status
ryugu-app --profile desktop
```

<a id="worker-limits"></a>

## ワーカーの上限

デフォルトでは、ワーカーの上限はこのマシンのメモリに従います。4 GiB を
予約した後、3 GiB あたりワーカー 1 つを許可し、最大で 8、最大で CPU 数
まで、ただし決して 2 未満にはなりません。自分で数を選ぶには、
`ryugu-cli limit --n 4` を実行してください。`ryugu-cli limit --n auto` は
自動値に戻します。スペースは、他のスペースが残りを得られるように、自身の
タスクをより少なく制限することもできます。たとえば、
`ryugu-cli space-set --space work --cap 1` を実行してください。

<a id="local-state-and-worktrees"></a>

## ローカル状態と worktree

デフォルトの状態ディレクトリは `~/.local/state/ryugu` です。

Git リポジトリが指定されると、各ワーカーは専用の worktree とブランチを
得ます。フォローアップタスクはそれらを再利用します。worktree が自動で
削除されることは決してありません。

<a id="safety-model"></a>

## 安全性モデル

- 外部操作は実行前に記録されます。
- 結果が不明なものは自動で再試行されません。
- 権限カードは回答を 1 つだけ受け付けます。
- ワーカーの capability は 1 つの attempt にスコープされ、ハッシュ化して
  保存されます。
- リポジトリへのアクセスは `--allowed-root` で制限できます。リモートホスト上の
  `repo_path` は、そのホストの `rex_hosts[].allowed_roots` の下になければ
  なりません。それらを持たないホストは `repo_path` を受け付けません。
  不明なキーや誤った型を持つ設定ファイルは、無視されるのではなくデーモンを
  止めます。
- Chief は名前によってのみコマンドを実行できます。設定ファイルの
  `worker_cmds` のワーカーコマンドと `sidecar_cmds` のサイドカーを使います。
  任意のコマンドには operator（GUI または `ryugu-cli`）が必要です。
  `cargo test` のようなプリセットは依然としてワーカーの worktree でコードを
  実行し、Chief は権限カードなしにそれを起動できるため、それを念頭に置いて
  プリセットを追加してください。
- リモート GUI アクセスは、公開 TCP ポートではなく、SSH で転送された
  Unix ソケットを使います。

Ryugu は信頼できるローカルユーザーとリポジトリを前提としています。同じ UID
の下で実行されるプロセス間の強い分離は提供しません。ワーカーはあなたの
ユーザーとして実行されるため、状態ディレクトリ内の `operator.token` を読む
ワーカーは、自身の権限カードに答えることを含め、operator ができることを
何でもできます。同梱の `claude-settings.json` は、デフォルトの状態
ディレクトリの下にあるトークンとデータベースファイルの Claude Code による
読み取りを拒否しますが、それはシェルコマンドを止めません。`install.sh` は
既存の `~/.config/ryugu/claude-settings.json` を上書きしません。アップグレード
時には、その `permissions` ブロックを手でコピーしてください。権限カードは、
協力的なワーカーに対するチェックとして扱ってください。プロセスを分離する
ものではありません。
