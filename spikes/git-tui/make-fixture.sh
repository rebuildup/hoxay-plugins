#!/usr/bin/env bash
# Deterministic scratch repo for spikes/git-tui/drive.py evidence runs
# (#597). Produces the multi-hunk working-tree state the round-2 review
# requires: a staged modification, an unstaged file whose diff has TWO
# hunks mixing additions and deletions (aligned +/- fields), and an
# untracked file — plus two commits for history/compare surfaces.
#
# Usage: spikes/git-tui/make-fixture.sh [dest-dir]
#   dest defaults to /tmp/git-tui-repo (drive.py's GIT_TUI_REPO default).
set -euo pipefail

DEST="${1:-/tmp/git-tui-repo}"
rm -rf "$DEST"
mkdir -p "$DEST/src"
cd "$DEST"
git init -q -b main
git config user.email "t@example.com"
git config user.name "t"

# Commit 1: minimal seed.
printf 'fn a() {}\n' > src/main.rs
git add -A && git commit -qm "init"

# Commit 2: expand all three files.
cat > src/main.rs <<'EOF'
fn alpha() -> i32 {
    let base = 10;
    base * 2
}

fn beta(name: &str) -> String {
    format!("hello {name}")
}

fn gamma(items: &[i32]) -> i32 {
    items.iter().sum()
}

fn delta(flag: bool) -> &'static str {
    if flag {
        "on"
    } else {
        "off"
    }
}

fn epsilon() -> Vec<i32> {
    vec![1, 2, 3, 4, 5]
}

fn zeta() -> i32 {
    42
}

fn eta() -> bool {
    true
}
EOF
cat > src/lib.rs <<'EOF'
pub fn util_add(a: i32, b: i32) -> i32 {
    a + b
}

pub fn util_mul(a: i32, b: i32) -> i32 {
    a * b
}
EOF
cat > src/extra.rs <<'EOF'
fn b() {}
EOF
git add -A && git commit -qm "expand fixture files"

# Working tree: staged lib.rs tweak, unstaged MULTI-HUNK main.rs diff
# (hunk 1 reworks alpha, hunk 2 flips zeta/eta — adds and deletes in
# both), untracked scratch file.
cat > src/lib.rs <<'EOF'
pub fn util_add(a: i32, b: i32) -> i32 {
    a + b + 1
}

pub fn util_mul(a: i32, b: i32) -> i32 {
    a * b - 1
}
EOF
git add src/lib.rs
cat > src/main.rs <<'EOF'
fn alpha() -> i32 {
    let base = 16;
    let bonus = 4;
    base * 2 + bonus
}

fn beta(name: &str) -> String {
    format!("hello {name}")
}

fn gamma(items: &[i32]) -> i32 {
    items.iter().sum()
}

fn delta(flag: bool) -> &'static str {
    if flag {
        "on"
    } else {
        "off"
    }
}

fn epsilon() -> Vec<i32> {
    vec![1, 2, 3, 4, 5]
}

fn zeta() -> i32 {
    43
}

fn eta() -> bool {
    false
}
EOF
printf 'scratch notes\n' > src/scratch.txt

echo "fixture ready: $DEST"
git -C "$DEST" status --short
