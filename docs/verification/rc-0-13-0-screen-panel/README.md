# RC 0.13.0 実画面キャプチャ証跡 v3 — panel-centric TUI 版

#298 受入準備の実画面証跡（パネル中心 TUI rollout 後の再取得版）。
`rc-0-13-0-screen/`（v2）は payload `aae6c16` 時点の旧 TUI を撮った
もので、#392 rollout（`tui-surfaces/v1`、#394–#413）により全 14
plugin の TUI surface が再実装されたため、本ディレクトリが現行
候補の正本証跡となる。静止画 14 枚 + タブ切替を含む 14 秒の実画面
動画（`rc298w-screen.mp4`）。

## 対象ビルド

- リリースブランチ `release-0-13-0` HEAD `d66b9c0`
  （PR #426 merge — projects scripts panel TUI、#413）。
- 14 plugin を `plugin link` で隔離セッション `rc298v` に接続
  （link 先 `plugins/*/bin/*` はコミット済み RC payload と同一
  バイナリ。`check-binary_freshness.sh` 14/14 OK を同 HEAD で確認）。
- herdr `0.9.5`、隔離ソケット `/tmp/herdr-rc298v`
  （`scripts/herdr-isolated.sh`、ユーザーの live セッションには
  未接続）。v2 と同じ isolation root を再利用し、fixture state
  （projects/artifacts/automations/checkpoints/handoff/secrets
  binding/conversations index/fixture repo）をそのまま引き継いだ。

## 代表データ

v2 と同一 fixture（`/tmp/rc298v-fixture` + plugin state）。
再投入は不要だった — 永続化された plugin state がそのまま
panel TUI に描画された。

| Plugin | 描画確認（OCR + 独立レビュー） |
| --- | --- |
| inbox | items 9 + context panel（pane 詳細） |
| artifacts | Demo Report artifact 詳細 |
| automations | nightly-review タスク |
| checkpoints | demo checkpoint + pending auto-capture |
| controls | agents 空状態（正直な表示） |
| conversations | claude fixture session（6 events） |
| git | fixture repo status（unstaged 2） |
| handoff | pending portable_context record |
| machines | 空状態（実 SSH machine なし、正直な表示） |
| mcp | diagnostics 30 items |
| projects | Demo Fixture Repo |
| secrets | DEMO_API_KEY binding（demo ref のみ） |
| textgen | tasks 一覧 |
| usage | reports 4（usage/quota/cost/divergence） |

## 取得方法

1. `HERDR_ISO_ROOT=/tmp/herdr-rc298v scripts/herdr-isolated.sh rc298v -- herdr --session rc298v server`
   （server 再起動で旧 pane の process は死んだため、14 pane を
   `plugin pane open --entrypoint main --placement tab` で開き直し。
   plugin state は disk 永続のため fixture は維持された）
2. Terminal.app で `/tmp/rc298v-attach.sh`（isolated env 付き
   `herdr session attach rc298v`）を実行 → window id `12019`
3. 各タブを `herdr tab focus` で切替え、
   `screencapture -x -l12019 <name>.jpg` でウィンドウ単位撮影
   （v2 と同手法 — 他アプリの映り込み不可）。
4. 動画は `screencapture -x -V14 -l12019` で全 15 タブを順に
   focus しながら録画（14 s）。

## 内容検証

- エージェント側 OCR（tesseract）で全 14 枚を確認: fixture データ
  が各 panel TUI に描画、外部アプリ・実ユーザーパスの混入なし。
- **独立視覚レビュー**: 画像入力対応エージェント
  （opencode CLI + `opencode/nemotron-3.5-super-vl-free`、
  2026-12-01 実施、証跡作成者とは別コンテキスト）で全 14 枚を
  個別レビュー → **14/14 PASS**（foreign window なし、private
  data なし、描画不良なし）。動画は 4 フレーム抽出（t=1/5/9/13s）
  を同一レビュアーで検証 → **4/4 CLEAN**。

## 操作証跡（panel TUI）

静止画は初期表示のみ。操作遷移・狭幅 sheet・expanded view・
overlay・mouse parity の実画面相当証跡は各 rollout ticket の
`docs/verification/<plugin>-tui*/`（pyte text-frame capture、
scenario: main/overlay/narrow/mouse 等）にあり、`docs/program/
tui-coverage.json` から参照可能。RC 固定 SHA `d66b9c0` 上の
payload は各 ticket の payload commit と同一バイナリ
（freshness gate で検証済み）のため、これらの証跡は RC 候補の
振る舞いをそのまま代表する。

## 残る受入アクション

- 人間によるピクセルレベルの最終目視（本証跡はその入力資料）。
- `rc-0-13-0-screen/`（旧 TUI の v2 証跡）は履歴として残すが、
  現行候補の画面証跡としては本ディレクトリを参照すること。
