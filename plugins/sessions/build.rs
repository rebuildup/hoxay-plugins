use std::process::Command;

/// Emits build provenance for the `capability` envelope (#316):
/// `PLUGIN_GIT_SHA` (CI `GITHUB_SHA` → `git rev-parse HEAD` →
/// "unknown") and `PLUGIN_RUSTC_VERSION`. Rebuilds when HEAD moves so
/// the embedded SHA never goes stale.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let sha = std::env::var("GITHUB_SHA")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| git(&["rev-parse", "HEAD"]))
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=PLUGIN_GIT_SHA={sha}");
    // Watch the resolved ref (worktrees keep refs in the common dir) so
    // a new commit re-runs this script and refreshes PLUGIN_GIT_SHA.
    if let Some(head) = git(&["rev-parse", "--git-path", "HEAD"]) {
        println!("cargo:rerun-if-changed={head}");
    }
    if let Some(branch) = git(&["symbolic-ref", "--short", "-q", "HEAD"]) {
        if let Some(reference) = git(&["rev-parse", "--git-path", &format!("refs/heads/{branch}")])
        {
            println!("cargo:rerun-if-changed={reference}");
        }
    }
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let version = Command::new(rustc)
        .arg("--version")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=PLUGIN_RUSTC_VERSION={version}");
}

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}
