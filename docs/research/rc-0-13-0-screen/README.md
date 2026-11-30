# RC 0.13.0 実画面キャプチャ証跡

#298 受入準備の一環として、**実ターミナル上の実画面**を取得した記録。
テキストフレーム証跡 (`../rc-0-13-0-tui/`) に対し、こちらは macOS
Terminal.app にアタッチした herdr TUI の**実ピクセル**である。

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

## 残る受入アクション

- 人間によるピクセルレベルの最終目視（本証跡はその入力資料）。
- 通常利用経路での操作受入（pane open → TUI 操作 → close）は
  本セッションで実施済みの範囲を #298 に記録する。
