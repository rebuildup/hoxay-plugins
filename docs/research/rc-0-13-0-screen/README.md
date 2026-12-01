# RC 0.13.0 実画面キャプチャ証跡

#298 受入準備の一環として、**実ターミナル上の実画面**を取得した記録。
テキストフレーム証跡 (`../rc-0-13-0-tui/`) に対し、こちらは macOS
Terminal.app にアタッチした herdr TUI の**実ピクセル**である。
静止画 14 枚に加え、タブ切替を含む **10 秒の実画面動画**
(`rc298t-screen.mp4`、1600px h264、Terminal 前面で `tab focus` を
7 タブに対して実行しながら `screencapture -V` で録画) も収録。

## 対象ビルド

- リリースブランチ `release-0-13-0`、payload ビルド元コミット `aae6c16`
  (merge `fdd0d14`、#378 修正込み)。14 plugin × macOS arm64 payload。
- herdr `0.9.5`、隔離セッション `rc298t`
  (`scripts/herdr-isolated.sh`、ユーザーの live セッションには未接続)。

## 取得方法（通常利用経路）

1. `herdr --session rc298t server`（隔離 root `/tmp/herdr-rc298t`）
2. `herdr plugin pane open --plugin rebuildup.<name> --entrypoint main`
   を 14 plugin 分実行（manifest `[[panes]]` の通常 entrypoint）
3. Terminal.app で `herdr session attach rc298t` を実行
4. `herdr tab focus <tab>` で各タブへ切替えながら
   `screencapture` でウィンドウ領域のみ撮影

## 内容検証

画像はエージェント環境の制約上ピクセル目視レビューができないため、
macOS Vision 相当の OCR（tesseract）で各画面の描画文字列を検証した。
全 14 枚で対象 plugin の TUI ヘッダ/空状態/キーガイドが確認できた:

| ファイル | OCR 確認内容 |
| --- | --- |
| artifacts.jpg | `registry empty — n register an artifact` |
| automations.jpg | `no automation tasks — n create · d drivers` |
| checkpoints.jpg | `no checkpoints — c capture · w capture by repo · s save group` |
| controls.jpg | `no agents reported — s start an agent on a shell pane` |
| conversations.jpg | `rebuildup.conversations — sessions` |
| git.jpg | `release-0-13-0 -> origin/release-0-13-0` / `Changed files` / `Commit history` |
| handoff.jpg | `no handoff records — c create one from a pane` |
| inbox.jpg | pane 一覧 (`:p19`, `:p1A` …) の描画 |
| machines.jpg | `Machines v0.1.0 — session rc298t` |
| mcp.jpg | `contract: herdr-plugins.mcp/v1 (stable)` |
| projects.jpg | `active projects - session rc298t` / `registry empty` |
| secrets.jpg | `Secrets v0.2.0 — session rc298t` + config path |
| textgen.jpg | task fields (`thread_title`, `branch_name`, `commit_message` …) |
| usage.jpg | `rebuildup.usage` / `usage token totals by provider/model/…` |

## 観測された注意点（受入時の確認事項）

- 初回に CLI で開いた automations / checkpoints / handoff の 3 pane が
  **空白のまま**になった（プロセスは生存、キー入力なし）。TUI クライアント
  アタッチ前後の pane サイズ確定タイミングに起因する可能性があり、
  クライアント接続後に pane を開き直すと正常描画された。
  herdr core 側の pane ライフサイクル挙動であり、plugin バイナリの
  不具合ではない（同一バイナリが直接 pty / 再オープン pane で正常描画）。
  上流 herdr の既知挙動かどうかは受入時に確認されたい。
- 上記3 pane は本証跡では**開き直し後**の描画を採用している。

## 独立レビューの実施結果（正直な記録）

キャプチャ取得後、コンテキストを持たない独立 subagent による画像レビューを
実施したが、**エージェント環境のモデルが画像入力非対応**のためピクセル判定は
不可能だった（全 14 ファイル読み取り不可を確認）。その後の再レビューでも
同じ制約が確認されたため、ピクセル判定は引き続き人間の受入 step とする。

代替として以下を実施済み:

- README 記載の OCR 文字列と `../rc-0-13-0-tui/*/01-render.txt` の
  テキストフレーム証跡を突合 — 13/14 が一致。
- **`git.jpg` の差異は説明済み**: スクリーンショットセッションの repo が
  `release-0-13-0` ブランチ上にあり未コミット変更を持っていたため、
  TUI は `release-0-13-0 -> origin/release-0-13-0 up to date /
  unstaged 14 / untracked 1` を正しく描画した。テキストフレーム側は
  別時点の `main (no upstream)` 状態であり、**どちらも実 repo 状態の
  正しい描画**である（plugin の描画バグではない）。
- ファイル実在性・寸法（全て 1200×696 JPEG）は確認済み。

### 追補: 全 14 枚の系統的 OCR 突合（2026-12-01 再実施）

全 JPEG を 2400×1392 に拡大して tesseract OCR し、plugin 固有の
ヘッダ/空状態/キーガイド文字列を 1 枚ずつ確認した。結果:

| ファイル | 確認できた描画内容 | 判定 |
| --- | --- | --- |
| artifacts.jpg | `registry empty — n register an artifact` | OK |
| automations.jpg | `no automation tasks — n create · d drivers` + pane コンテキスト行 | OK |
| checkpoints.jpg | `no checkpoints — c capture · w capture by repo · s save group` | OK |
| controls.jpg | `Controls v0.6.0` + `no agents reported — s start an agent on a shell pane` | OK |
| conversations.jpg | `rebuildup.conversations — sessions` + provider:sess 一覧 20 件超 | OK |
| git.jpg | `release-0-13-0 -> origin/release-0-13-0 up to date` + `Changed files`/`Commit history`/ブランチメニュー | OK（実 repo 状態と一致） |
| handoff.jpg | `no handoff records — c create one from a pane` | OK |
| inbox.jpg | pane 一覧 (`w1:p19`…`w1:p1P`) + footer `16 inbox : @ attention : ? help - q quit` | OK |
| machines.jpg | `Machines v0.1.0 — session rc298t` + `no saved machines` | OK |
| mcp.jpg | `contract: herdr-plugins.mcp/v1 (stable)` + surfaces/session/socket/tools 24 | OK |
| projects.jpg | `active projects - session rc298t` + `registry empty — n register - d discover` | OK |
| secrets.jpg | `Secrets v0.2.0 — session rc298t` + config path + `no bindings declared` | OK |
| textgen.jpg | task fields (`thread_title`/`branch_name`/`commit_message`/`paths`/`fields`) | OK |
| usage.jpg | `rebuildup.usage` + totals/quota/cost/divergence メニュー | OK |

全 14 枚で Terminal.app タイトルバー（`herdr session attach rc298t`）、
workspace/pane コンテキスト行、対象 plugin の TUI コンテンツ、
herdr サイドバー（spaces/agents grouped/new menu）が描画されており、
空白・クラッシュ・文字化けは認められない。ピクセル統計でも全枚
non-white 率 ≈99.8%・mean 輝度 47–52 で、黒画面や描画欠落はない。

残るのは人間による最終ピクセル目視のみ（受入ステップ）。

## 通常利用経路の対話受入パス（実施済み記録）

隔離セッション `rc298t`（TUI クライアントアタッチ済み状態）で以下を実施:

| 手順 | 結果 |
| --- | --- |
| `plugin pane open --entrypoint main` ×14 | 全 pane 生成・プロセス生存 |
| `pane send-keys <pane> j` ×14 | 全 TUI がキー入力を受理・生存（クラッシュなし） |
| automations `n` | タスク作成フォームが開くことを detection ソースで確認 |
| automations `esc` | フォームが閉じることを確認 |
| git `?` | ヘルプオーバーレイ表示を確認 |
| `pane close w1:p1A` | 正常 close・`pane_not_found` で消滅確認 |

補足: `pane read --source recent` は alt-screen 描画の TUI では空を返す
（herdr core のスクロールバック仕様）。描画確認には `--source visible`
または `detection` を使うこと。これはプラグイン側の問題ではない。

## 残る受入アクション

- 人間によるピクセルレベルの最終目視（本証跡はその入力資料。
  `git.jpg` の差異は実 repo 状態差として説明済み — 上記追補参照）。
- 上記「観測された注意点」の blank-pane 挙動が上流 herdr の既知仕様か
  の確認（AGENTS.md §8 に基づき upstream Issue 候補として記録）。

### upstream Issue 候補ドラフト（herdrdev/herdr、未投稿）

公開 Issue の投稿は maintainer 判断とし、投稿用テキストをここに記録する。
類似の既存 Issue として herdrdev/herdr#5530（reattach 時の別 client
size で tab が描画されない）があるが、再現条件は異なる。

> **Title**: Panes opened via CLI before TUI client attach render blank until reopened
>
> **Environment**: herdr 0.9.5, macOS, isolated named session
>
> **Steps**:
> 1. Start `herdr --session <name> server` with no TUI client attached.
> 2. `herdr plugin pane open --plugin <p> --entrypoint main` for several
>    panes (observed: automations, checkpoints, handoff).
> 3. Attach a TUI client (`herdr session attach <name>`).
> 4. The pre-opened panes render blank; processes are alive and accept
>    input, but nothing is drawn.
> 5. Closing and re-opening the same pane (after attach) renders
>    correctly with the same binary.
>
> **Expected**: panes opened before client attach draw correctly once a
> client attaches, or attach triggers a repaint.
>
> **Notes**: `pane read --source visible` on the blank panes returns the
> expected frame content, so the pane process rendered — the client
> surface appears not to have been painted. Possibly related to
> #5530 (attach-time size/layout invalidation) but the repro does not
> involve a client size change.
