# RC 0.13.0 実画面キャプチャ証跡（v2 — 差し替え版）

#298 受入準備の実画面証跡。**v1（rc298t セッション取得分）は全 14 枚に
After Effects のウィンドウ/ダイアログと実ユーザーの会話セッション
情報が映り込んでいたため差し戻し・全枚撮り直した**（経緯と情報露出の
評価は `../rc-0-13-0-verification.md` の "Screen evidence v2" 節）。

こちらは macOS Terminal.app にアタッチした herdr TUI の**実ピクセル**。
静止画 14 枚に加え、タブ切替を含む **13 秒の実画面動画**
（`rc298v-screen.mp4`、タブを順に focus しながら
`screencapture -V13 -l<windowid>` で**ウィンドウ単位**録画）
を収録。

## 対象ビルド

- リリースブランチ `release-0-13-0`、payload ビルド元コミット `aae6c16`
  （#378 修正込み）。14 plugin を `plugin link` で隔離セッションに接続
  （link 先の `bin/*` はコミット済み RC payload と同一バイナリ）。
- herdr `0.9.5`、隔離セッション `rc298v`
  （`scripts/herdr-isolated.sh`、ユーザーの live セッションには未接続）。

## 代表データの投入（fixture）

プライバシー配慮のため、実ユーザーデータを映さない fixture を使用:

| Plugin | 投入データ |
| --- | --- |
| inbox | 自然状態（plugin pane 14 + agent pane の一覧がそのまま出る） |
| conversations / usage | fixture repo で実際に `claude` エージェントを起動し
  2 turn の transcript を生成 → `conversations refresh` で索引
  （`claude:2aa75a78… ok`、6 events）。実ユーザーの transcript は不使用 |
| git / checkpoints | `/tmp/rc298v-fixture/repo`（2 commit + 未コミット変更 +
  未追跡ファイル）。checkpoints は "demo checkpoint" を作成済み |
| projects | 同 repo を `projects register`（"Demo Fixture Repo"） |
| artifacts | `demo-artifact.txt` を register（"Demo Report"） |
| automations | "nightly-review" タスク作成（interval schedule） |
| handoff | w1:p1 から portable_context handoff を作成 |
| secrets | fixture binding `DEMO_API_KEY`（ref `infisical:dev:/demo/app:API_KEY`、
  domain は example.com）— 実 secret は一切不使用 |
| controls | fixture pane の claude agent（status done）がそのまま表示 |
| machines | 実 SSH machine が無いため空状態（正直な表示として採用） |
| mcp / textgen | データ不要の contract/フォーム画面 |

## 取得方法（通常利用経路）

1. `scripts/herdr-isolated.sh rc298v -- herdr --session rc298v server`
2. `herdr plugin link plugins/<name>` ×14
3. `herdr plugin pane open --plugin rebuildup.<name> --entrypoint main`
   ×14（manifest `[[panes]]` の通常 entrypoint、`--cwd`/`--env` で
   fixture を指定）
4. Terminal.app で `/tmp/rc298v-attach.sh`（isolated env 付き
   `herdr session attach rc298v`）を実行
5. 各タブを `herdr tab focus` で切替え、**`screencapture -l<windowid>`**
   （window id 指定のウィンドウ単位キャプチャ）で撮影。
   動画は同じ window id 指定で `screencapture -V13 -l<windowid>`。
   v1 は矩形/全体キャプチャで前面の After Effects ウィンドウが
   重なって写り込んだ。v2 はウィンドウ単位のため他アプリ非含有
   （動画初版も全体録画で AE が写り込んだためウィンドウ単位に修正）。

## 内容検証

- エージェント側 OCR（tesseract）で全 14 枚の描画文字列を確認:
  After Effects・`.aep`・実ユーザーパス等の混入なし。fixture データ
  （Demo Fixture Repo / claude session / nightly-review / demo
  checkpoint / Demo Report / DEMO_API_KEY）が各 TUI に描画されている。
- **独立視覚レビュー**: 画像入力対応エージェント
  （opencode CLI + `nemotron-3.5-super-vl-free`、2026-12-01 実施、
  レビュアーは本証跡の作成者とは別コンテキスト）による全 14 枚の
  目視レビューを実施。
  - 初回レビューで herdr TUI の welcome モーダル（continue ボタン付き
    オーバーレイ）が複数画面に残っていること、および動画の初版が
    画面全体録画で After Effects ウィンドウが背景に写り込んでいる
    ことが判明 → モーダル解除後に全 14 枚を再撮影し、動画は
    `-l<windowid>` のウィンドウ単位録画に切替えて再収録
    （動画はフレーム抽出 3 点を同一レビュアーで検証: CLEAN）。
  - 再レビュー結果: **14/14 ALL_PASS**。外部アプリの映り込みなし、
    fixture データのみ、描画不良・モーダル残存なし、ファイル名と
    描画プラグインの対応も一致（machines は想定どおり空状態）。

## 通常利用経路の対話受入パス（実施済み記録）

隔離セッション `rc298t`（v1 証跡取得時のセッション、TUI クライアント
アタッチ済み状態）で以下を実施。画面証跡自体は v2（rc298v）だが、
対話受入の動作確認は rc298t で実施済み:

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

## 観測された注意点

- v1 で観測した「TUI クライアントのアタッチ前に CLI で開いた pane が
  空白描画になる」挙動は v2 では再現せず（アタッチ後に pane を開いた
  ため）。引き続き upstream Issue 候補として記録（下記ドラフト）。

### upstream Issue 候補ドラフト（herdrdev/herdr、未投稿）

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
> herdrdev/herdr#5530 (attach-time size/layout invalidation) but the
> repro does not involve a client size change.

## 残る受入アクション

- 人間によるピクセルレベルの最終目視（本証跡はその入力資料）。
- 上記 upstream Issue ドラフトの投稿判断（maintainer）。
