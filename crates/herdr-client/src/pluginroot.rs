//! Shared sibling-plugin root + entrypoint resolution — Rust port of
//! `packages/herdr-client/src/pluginroot.ts` (ADR-0035, #337).
//!
//! Every cross-plugin consumer resolves a sibling plugin the same way:
//!   1. the sibling `plugins/<name>` directory,
//!   2. `herdr plugin list --json` discovery.
//!
//! and picks the CLI entrypoint the same way:
//!   1. `bin/<name>` when it is runnable on this host — magic bytes must
//!      match the host OS (ELF/Mach-O/PE) or be a self-dispatching
//!      launcher script, so a committed macOS arm64 Mach-O is never
//!      spawned on Linux (ENOEXEC),
//!   2. `src/cli.ts` (legacy Bun entrypoint),
//!   3. cargo `target/{debug,release}/<name>` — repo checkouts only,
//!      host-built, for platforms without a prebuilt `bin/`.
//!
//! Env-pinning policy for the spawned child (which HERDR_* vars are
//! stripped, which dirs are pinned) stays with each caller — only the
//! filesystem/discovery primitives live here.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::Value;

use crate::dirs::env_nonempty;

/// `rebuildup.<name>` → sibling directory/binary name `<name>`.
pub fn plugin_dir_name(plugin_id: &str) -> String {
    match plugin_id.find('.') {
        Some(dot) => plugin_id[dot + 1..].to_string(),
        None => plugin_id.to_string(),
    }
}

/// Does `dir` look like a plugin root for `plugin_id`?
///
/// Entrypoint signal: `bin/<name>` or `src/cli.ts` must exist as a file.
/// Manifest: when `herdr-plugin.toml` exists it must contain
/// `id = "<pluginId>"`. With `require_manifest` the manifest is
/// mandatory; otherwise a missing manifest is tolerated and the CLI
/// entrypoint alone is enough signal.
pub fn is_plugin_root(dir: &Path, plugin_id: &str, require_manifest: bool) -> bool {
    let name = plugin_dir_name(plugin_id);
    let bin = dir.join("bin").join(&name);
    let cli_ts = dir.join("src").join("cli.ts");
    let has_entry = bin.is_file() || cli_ts.is_file();
    if !has_entry {
        return false;
    }
    let toml_path = dir.join("herdr-plugin.toml");
    if !toml_path.is_file() {
        return !require_manifest;
    }
    std::fs::read_to_string(&toml_path)
        .map(|text| text.contains(&format!("id = \"{plugin_id}\"")))
        .unwrap_or(false)
}

/// Run a short-lived child with a hard timeout; returns stdout on exit 0.
fn run_with_timeout(command: &mut Command, timeout_ms: u64) -> Option<String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let (tx, rx) = std::sync::mpsc::channel();
    let mut stdout = child.stdout.take()?;
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
    let out = loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(buf) => break Some(buf),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }?;
    let status = child.wait().ok()?;
    if !status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out).to_string())
}

/// `herdr plugin list --json` → plugin_root for the plugin id.
pub fn discover_via_herdr(plugin_id: &str) -> Option<String> {
    let herdr_bin = env_nonempty("HERDR_BIN_PATH").unwrap_or_else(|| "herdr".to_string());
    let stdout = run_with_timeout(
        Command::new(&herdr_bin).args(["plugin", "list", "--json"]),
        15_000,
    )?;
    let parsed: Value = serde_json::from_str(&stdout).ok()?;
    let list = parsed
        .as_array()
        .cloned()
        .or_else(|| parsed.get("plugins").and_then(|v| v.as_array()).cloned())?;
    for entry in list {
        let id = entry
            .get("plugin_id")
            .or_else(|| entry.get("id"))
            .and_then(|v| v.as_str());
        let root = entry
            .get("plugin_root")
            .or_else(|| entry.get("root"))
            .and_then(|v| v.as_str());
        if id == Some(plugin_id) {
            if let Some(root) = root {
                if !root.is_empty() {
                    return Some(root.to_string());
                }
            }
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeFormat {
    Elf,
    Macho,
    Pe,
    Other,
}

/// Classify a file's executable format from its magic bytes.
pub fn native_format(file: &Path) -> NativeFormat {
    let mut buf = [0u8; 4];
    let n = match File::open(file).and_then(|mut f| f.read(&mut buf)) {
        Ok(n) => n,
        Err(_) => return NativeFormat::Other,
    };
    if n < 4 {
        return NativeFormat::Other;
    }
    // ELF (Linux/BSD): 7f 45 4c 46
    if buf[0] == 0x7f && buf[1] == 0x45 && buf[2] == 0x4c && buf[3] == 0x46 {
        return NativeFormat::Elf;
    }
    let be = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let le = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    // Mach-O 32/64 both endiannesses + fat binaries.
    if be == 0xfeedface
        || be == 0xfeedfacf
        || be == 0xcafebabe
        || be == 0xcafebabf
        || le == 0xfeedface
        || le == 0xfeedfacf
        || le == 0xbebafeca
    {
        return NativeFormat::Macho;
    }
    // PE/COFF (Windows): 'MZ'.
    if buf[0] == 0x4d && buf[1] == 0x5a {
        return NativeFormat::Pe;
    }
    NativeFormat::Other
}

/// A committed `bin/<name>` is only usable when its format matches the
/// host OS — the repo ships per-verified-platform binaries (ADR-0035),
/// so e.g. a macOS arm64 Mach-O must not be spawned on Linux (ENOEXEC).
/// Scripts/launchers (`Other`, e.g. the ADR-0035 uname-dispatch shim)
/// dispatch themselves and stay runnable.
pub fn is_runnable_native(file: &Path) -> bool {
    if !file.is_file() {
        return false;
    }
    match native_format(file) {
        NativeFormat::Other => true,
        #[cfg(target_os = "macos")]
        NativeFormat::Macho => true,
        #[cfg(target_os = "macos")]
        _ => false,
        #[cfg(target_os = "windows")]
        NativeFormat::Pe => true,
        #[cfg(target_os = "windows")]
        _ => false,
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        NativeFormat::Elf => true,
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        _ => false,
    }
}

/// Entrypoint selection for a resolved plugin root:
///   1. `bin/<name>` when it is a native binary for this platform (or a
///      self-dispatching launcher script),
///   2. `src/cli.ts` (legacy Bun entrypoint),
///   3. cargo `target/{debug,release}/<name>` — repo-checkouts only,
///      host-built, used on platforms where no prebuilt binary exists
///      yet (e.g. Linux CI consuming a macOS-only `bin/`).
///
/// The final fallback returns the `src/cli.ts` path even when absent so
/// callers keep their existing "spawn and let it fail" semantics.
pub fn plugin_cli_path(root: &Path, plugin_id: &str) -> PathBuf {
    let name = plugin_dir_name(plugin_id);
    let bin = root.join("bin").join(&name);
    if is_runnable_native(&bin) {
        return bin;
    }
    let ts_cli = root.join("src").join("cli.ts");
    if ts_cli.is_file() {
        return ts_cli;
    }
    // <plugin>/../.. is the repo root for in-repo checkouts.
    let target_root = root
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("target"))
        .unwrap_or_else(|| PathBuf::from("target"));
    for profile in ["debug", "release"] {
        let candidate = target_root.join(profile).join(&name);
        if is_runnable_native(&candidate) {
            return candidate;
        }
    }
    ts_cli
}

/// Dev-build fallback for `own_plugin_root`: locate
/// `plugins/<plugin_dir_name>` by walking ancestors of the current
/// executable. Covers cargo `target/{debug,release}[/deps]` layouts
/// without embedding an absolute build-machine path in the binary
/// (required for cross-machine reproducible builds, #316).
pub fn dev_plugin_root(plugin_dir_name: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    for ancestor in exe.ancestors() {
        let candidate = ancestor.join("plugins").join(plugin_dir_name);
        if candidate.join("herdr-plugin.toml").is_file() {
            return Some(candidate);
        }
    }
    None
}

/// This plugin's own root: `HERDR_PLUGIN_ROOT` wins, otherwise the
/// parent of the `bin/` dir the executable lives in; cargo-built exes
/// fall back to an ancestor search for `plugins/<plugin_dir_name>`
/// (dev checkouts). Callers pass their plugin's directory name — never
/// `env!("CARGO_MANIFEST_DIR")`, which would embed the build machine's
/// absolute path into shipped binaries.
pub fn own_plugin_root(plugin_dir_name: &str) -> PathBuf {
    if let Some(env_root) = env_nonempty("HERDR_PLUGIN_ROOT") {
        return PathBuf::from(env_root);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            if bin_dir.file_name().is_some_and(|n| n == "bin") {
                if let Some(root) = bin_dir.parent() {
                    return root.to_path_buf();
                }
            }
        }
        if let Some(root) = dev_plugin_root(plugin_dir_name) {
            return root;
        }
    }
    PathBuf::from(".")
}
