# RC 0.13.0 全 manifest 台帳

#298 受入条件「全 manifest 台帳」に対応する一覧。対象は release
candidate `release-0-13-0` HEAD `36f0ed1`（payload ビルド元 `aae6c16`、
#378 修正込み）。全 14 plugin で `scripts/check-binary_freshness.sh`
が `built from aae6c16…` を報告（2026-11-30 再確認、14/14 OK）。

凡例: platforms は全 plugin 共通 `linux, macos, windows`。
ペイロードは各 `plugins/<name>/bin/` に `<name>`（ローカルランチャ）、
`<name>-aarch64-apple-darwin`、`<name>-x86_64-unknown-linux-gnu`、
`<name>.exe` の 4 形式を同梱。

| Plugin | Version | Pane entrypoints | Payload freshness |
| --- | --- | --- | --- |
| artifacts | 0.2.0 | `main` | aae6c16 OK |
| automations | 0.8.0 | `main` | aae6c16 OK |
| checkpoints | 0.4.0 | `main` | aae6c16 OK |
| controls | 0.6.0 | `main` | aae6c16 OK |
| conversations | 0.7.0 | `main` | aae6c16 OK |
| git | 0.7.0 | `main`, `forge` | aae6c16 OK |
| handoff | 0.7.0 | `main` | aae6c16 OK |
| inbox | 0.8.0 | `main` | aae6c16 OK |
| machines | 0.1.0 | `main` | aae6c16 OK |
| mcp | 0.7.0 | `main` | aae6c16 OK |
| projects | 0.4.0 | `main`, `scripts` | aae6c16 OK |
| secrets | 0.2.0 | `main` | aae6c16 OK |
| textgen | 0.8.0 | `main` | aae6c16 OK |
| usage | 0.6.0 | `main` | aae6c16 OK |

## 補足

- entrypoint 以外の CLI サブコマンド（`tui` 以外の action/invoke 系）は
  各 manifest の `command`/`actions` 定義と `docs/contracts/` が正本。
  本台帳は配布単位（plugin × OS × entrypoint）の網羅を保証する。
- Windows は `<name>.exe` payload を `plugin install` が OS 判定で選択
  （ADR-0037）。WSL2/Linux は `-x86_64-unknown-linux-gnu`、macOS arm64 は
  `-aarch64-apple-darwin`。
- manifest スキーマ検証は `tests/repo/manifests.test.ts`（`validate:fast`
  の一部、319 tests PASS @ `36f0ed1` CI）。
