# ADR-0037: Native binary layout — per-target payloads + launcher, build provenance, freshness gate

## Status

Accepted (resolves the open items of ADR-0035 for #315/#316)

## Context

ADR-0035 chose "one plugin dir = one or more prebuilt binaries committed
under `plugins/<name>/bin/`" with a committed launcher dispatched on
`uname`, but left undecided: the concrete payload naming, which
targets ship, how source↔binary identity is guaranteed (#316), and the
repo-size budget. Wave-2 completion (#330–#333) made all 14 plugins
native macOS-arm64-only binaries; `platforms=["macos"]` was the honest
scope.

Facts established during #315/#316 design:

- The manifest cannot express per-arch argv; `platforms` is OS-granular.
- Every install is a full repo clone, so committed bytes are the only
  distribution channel that needs no network/toolchain at install time
  (ADR-0035 decision stands; release-asset fetch stays rejected).
- `env!("CARGO_MANIFEST_DIR")` fallbacks embedded the build machine's
  absolute path into shipped binaries — a reproducibility blocker and
  an information leak. Replaced by `dev_plugin_root()` ancestor search
  (`crates/herdr-client/src/pluginroot.rs`).
- Rust release builds in this workspace are byte-reproducible for a
  fixed toolchain+source (verified: rebuild → identical sha256), but
  byte-identity across machines/commits is NOT required for the
  freshness guarantee — provenance + source-drift detection is
  sufficient and robust.

## Decision

1. **Layout**: `plugins/<name>/bin/<name>` is a committed POSIX `sh`
   launcher (identical across plugins). It maps
   `uname -s`/`uname -m` to a payload `bin/<name>-<target>` and `exec`s
   it; unknown platforms/missing payloads exit 127 with an honest
   message. Payloads committed so far:
   `aarch64-apple-darwin` (verified), `x86_64-unknown-linux-gnu`
   (verified on WSL2). `x86_64-apple-darwin`,
   `aarch64-unknown-linux-gnu`, and Windows (`<name>.exe` — see below)
   are added only when built AND verified.
2. **Windows**: manifest argv stays `./bin/<name>`; the Windows payload
   is committed as `bin/<name>.exe` (x86_64-pc-windows-msvc).
   **Correction (#373, verified on device-windows / herdr 0.9.5)**: the
   original assumption that CreateProcess appends `.exe` is WRONG —
   the extensionless `bin/<name>` sh launcher exists in the checkout
   and shadows the search, so every manifest command fails with
   `os error 193` before `.exe` resolution is ever attempted. The fix
   is a per-plugin `[[build]]` entry scoped `platforms=["windows"]`
   that runs `cmd /c copy /y bin\<name>.exe bin\<name>` at install
   time, replacing the launcher with the real Win32 binary inside the
   managed checkout (unix installs are untouched — the build item is
   platform-filtered). `plugin link` never runs build commands, so
   linked checkouts on Windows need the copy performed manually.
   A Windows ARM64 payload would require a compiled launcher
   (deferred; no demand evidence).
3. **Provenance (#316)**: every plugin has an identical `build.rs`
   emitting `PLUGIN_GIT_SHA` (CI `GITHUB_SHA` → `git rev-parse HEAD` →
   `"unknown"`) and `PLUGIN_RUSTC_VERSION`; the `capability` envelope
   gains `"build": {"git_sha", "rustc"}` via
   `hoxay_herdr_client::plugin_build_info!()` (macro expands in the
   caller's crate so `env!` binds correctly). `rust-toolchain.toml`
   pins `1.100.1`.
4. **Freshness gate (#316)**: CI job `binary-freshness` runs each
   committed launcher's `capability`, reads `build.git_sha`, and fails
   when (a) the sha is not an ancestor of HEAD, or (b) `git diff
   <sha>..HEAD -- <plugin src + shared crates>` is non-empty — i.e.
   source changed after the binary was built. Binary commits are
   therefore always a *child* commit of the source commit they encode;
   binaries are rebuilt and committed in a follow-up commit, never
   amended into their own source commit (self-referential sha is
   impossible by construction).
5. **Honest platforms**: `platforms` lists only OSes whose payload is
   committed AND install-path-verified on real hardware (WSL2 for
   linux; device-windows for windows — install + pane/action
   invocation verified per #373). Arch gaps inside a declared OS are
   covered by the launcher's explicit 127, documented here.

## Consequences

- Repo size grows ~2 MB per plugin per target (current payloads
  1.0–4.4 MB); linux x86_64 adds ~30 MB total. macOS x86_64, linux
  aarch64, and Windows payloads are demand-driven, not speculative.
- `bin/<name>` changed from ELF/Mach-O to `sh` — herdr spawns argv
  directly, so the launcher MUST stay a valid `sh` script on unix;
  Windows uses the `.exe` mechanism above.
- The freshness gate makes "src changed, binary stale" a CI failure;
  it does not require bit-reproducible builds across machines.
- `cargo build` in a git-less/vendor context embeds `git_sha:
  "unknown"` — the freshness gate fails honestly there rather than
  silently passing.
- #298 (fixed RC) owns the comprehensive per-OS install/TUI/rollback
  verification; this ADR claims only what was verified per target.
