# RC 0.13.0 受入ガイド（maintainer 向け）

#298 Final gate のユーザー受入手順。agent 側の検証・記録は
`rc-0-13-0-verification.md` に完備。本書は **人間が通常利用経路で
RC を触って受入判定する**ための最短手順である。

## 対象ビルド

- ブランチ `release-0-13-0`（payload build provenance `aae6c16`。
  ブランチ HEAD は docs/証跡の差分のみでバイナリに影響しない）
- 配布 payload: 14 plugin × 3 OS、
  `scripts/check-binary-freshness.sh` 14/14 OK
- herdr `0.9.5` で検証

## インストール（通常利用経路）

`release-0-13-0 → main` マージ前は `--ref` でピンする:

```bash
for p in inbox conversations usage controls handoff textgen mcp \
         machines secrets git projects checkpoints automations artifacts; do
  herdr plugin install "rebuildup/hoxay-plugins/plugins/$p" \
    --ref release-0-13-0
done
```

main マージ後は `--ref` なしの通常 install で同一内容が入る。
更新は `herdr plugin update`、個別解除は `herdr plugin uninstall`。

## 受入チェックリスト

1. **全 14 TUI の実画面確認** — herdr TUI で各 plugin の pane を開き、
   `docs/research/rc-0-13-0-screen/` の JPEG 14 枚と見比べる。
   特に `git.jpg`（ブランチ/変更ファイル表示）は前回レビューで
   唯一テキストフレームと差異があった 1 枚。実 repo 状態を
   正しく描画しているか目視で確認されたい。
2. **主要操作** — inbox の settle/snooze/restore、conversations の
   検索、usage の集計表示、git の status/diff が実データで動くこと。
   （agent 側では隔離セッション `rc298t` で pane open → send-keys →
   フォーム/ヘルプ → close を全 14 pane で実施済み。手順は
   `rc-0-13-0-screen/README.md` の対話受入パス表。）
3. **既知の観測事項**（不具合ではないが認識しておくこと）:
   - TUI クライアントのアタッチ前に CLI で開いた pane が一時的に
     空白描画になる herdr core の挙動を観測（再オープンで復旧）。
     upstream herdrdev/herdr の Issue 候補として記録済み。
   - git-forge 画面下端に ` Git Forge` の stray fragment が残る
     cosmetic artifact（wave1-rc-gate 記録済み）。
   - `plugin link`（開発用リンク）は Windows で `[[build]]` を
     実行しない。linked checkout の Windows 利用時は
     `bin/<name>.exe` を `bin/<name>` へ手動コピー（manifest と
     ADR-0037 に記載）。
4. **性能の体感** — CLI 応答・TUI のキー反応が従来（TS 版）より
   体感で遅くないこと。定量値は verification doc の perf 表
   （CLI p95・key→render p95≤16ms 予算 14/14 PASS）。

## rollback

問題があれば `herdr plugin uninstall <name>` で RC を外し、
`--ref <前版>` で再 install する。herdr は複数 install 世代を
共存保持するため旧版への復帰は検証済み
（verification doc「Lifecycle」節）。

## 判定の記録先

受入結果は #298 のコメント、または maintainer 判断として
#286 に記録する。`release-0-13-0 → main`（PR #304）の merge は
本受入後に別途明示承認が必要（operating model）。
