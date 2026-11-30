#!/usr/bin/env bash
# Binary freshness gate (#316 / ADR-0037): every committed plugin
# launcher must report a `build.git_sha` that is (a) a real commit and
# (b) an ancestor of HEAD with no source drift since — i.e. the binary
# was built from the current sources. Run from the repo root.
set -euo pipefail
cd "$(dirname "$0")/.."

fail=0
for launcher in plugins/*/bin/*; do
  [ -f "$launcher" ] || continue
  # Skip payload files (they contain '-' target suffixes); the
  # launcher is the file whose name equals its plugin dir name.
  plugin_dir=$(basename "$(dirname "$(dirname "$launcher")")")
  name=$(basename "$launcher")
  [ "$name" = "$plugin_dir" ] || continue
  [ -x "$launcher" ] || { echo "SKIP $name (not executable)"; continue; }

  payload_json=$("$launcher" capability 2>/dev/null) || {
    echo "FAIL $name: launcher capability failed"; fail=1; continue; }
  sha=$(printf '%s' "$payload_json" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("build",{}).get("git_sha",""))' 2>/dev/null || true)
  if [ -z "$sha" ] || [ "$sha" = "unknown" ]; then
    echo "FAIL $name: no build.git_sha provenance"; fail=1; continue
  fi
  if ! git cat-file -e "$sha^{commit}" 2>/dev/null; then
    echo "FAIL $name: git_sha $sha not in repository"; fail=1; continue
  fi
  if ! git merge-base --is-ancestor "$sha" HEAD; then
    echo "FAIL $name: git_sha $sha is not an ancestor of HEAD"; fail=1; continue
  fi
  # Binary-relevant sources only: plugin src/build.rs/Cargo.toml,
  # shared crates, workspace manifests, toolchain pin. bin/ payloads,
  # the manifest itself, docs, and vestigial package.json stubs do not
  # affect binary content.
  drift=$(git diff --name-only "$sha" HEAD -- \
    "plugins/$name/" "crates/" "Cargo.toml" "Cargo.lock" "rust-toolchain.toml" \
    ":(exclude)plugins/$name/bin/**" \
    ":(exclude)plugins/$name/herdr-plugin.toml" \
    ":(exclude)plugins/$name/README.md" \
    ":(exclude)plugins/$name/package.json" || true)
  if [ -n "$drift" ]; then
    echo "FAIL $name: source drift since binary build ($sha):"; echo "$drift" | sed 's/^/    /'
    fail=1; continue
  fi
  echo "OK   $name (built from $sha)"
done
exit $fail
