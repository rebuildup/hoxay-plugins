#!/usr/bin/env bash
# Windows counterpart of check-binary-freshness.sh (#469 / ADR-0037):
# every committed `plugins/*/bin/<name>.exe` payload must report a
# `build.git_sha` that is (a) a real commit and (b) an ancestor of HEAD
# with no source drift since. Runs under git-bash on windows-latest;
# the .exe payloads execute natively so `capability` returns the same
# provenance JSON as the POSIX launchers.
set -euo pipefail
cd "$(dirname "$0")/.."

fail=0
for exe in plugins/*/bin/*.exe; do
  [ -f "$exe" ] || continue
  plugin_dir=$(basename "$(dirname "$(dirname "$exe")")")
  name=$(basename "$exe" .exe)

  payload_json=$("$exe" capability 2>/dev/null) || {
    echo "FAIL $name: .exe capability failed"; fail=1; continue; }
  sha=$(printf '%s' "$payload_json" | tr -d '\r' | sed -n 's/.*"git_sha": *"\([0-9a-fA-F]*\)".*/\1/p' | head -1)
  if [ -z "$sha" ] || [ "$sha" = "unknown" ]; then
    echo "FAIL $name: no build.git_sha provenance"; fail=1; continue
  fi
  if ! git cat-file -e "$sha^{commit}" 2>/dev/null; then
    echo "FAIL $name: git_sha $sha not in repository"; fail=1; continue
  fi
  if ! git merge-base --is-ancestor "$sha" HEAD; then
    echo "FAIL $name: git_sha $sha is not an ancestor of HEAD"; fail=1; continue
  fi
  # Binary-relevant sources only: same pathspec set as
  # check-binary-freshness.sh — bin/ payloads, the manifest itself,
  # docs, and vestigial package.json stubs do not affect binary
  # content.
  drift=$(git diff --name-only "$sha" HEAD -- \
    "plugins/$plugin_dir/" "crates/" "Cargo.toml" "Cargo.lock" "rust-toolchain.toml" \
    ":(exclude)plugins/$plugin_dir/bin/**" \
    ":(exclude)plugins/$plugin_dir/herdr-plugin.toml" \
    ":(exclude)plugins/$plugin_dir/README.md" \
    ":(exclude)plugins/$plugin_dir/package.json" || true)
  if [ -n "$drift" ]; then
    echo "FAIL $name: source drift since binary build ($sha):"; echo "$drift" | sed 's/^/    /'
    fail=1; continue
  fi
  echo "OK   $name (built from $sha)"
done
exit $fail
