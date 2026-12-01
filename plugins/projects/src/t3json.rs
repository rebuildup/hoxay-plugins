//! Loader for the upstream T3 Code project file (`t3.json` at a
//! repository root) — Rust port of `plugins/projects/src/t3json.ts`.
//!
//! Mirrors the field semantics of upstream
//! `packages/contracts/src/t3ProjectFile.ts`: the plugin reads the
//! subset it needs, ignores unknown keys, and rejects malformed JSON or
//! schema violations with a structured T3JsonError.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

pub const T3_PROJECT_FILE_NAME: &str = "t3.json";
pub const T3_PROJECT_FILE_SCHEMA_URL: &str = "https://t3.codes/schema/t3.json";
pub const T3_PROJECT_FILE_PATH_MAX_LENGTH: usize = 512;
pub const T3_PROJECT_FILE_MAX_SCRIPTS: usize = 50;

pub const PROJECT_SCRIPT_ICONS: &[&str] = &[
    "play", "test", "lint", "configure", "build", "debug",
];
pub const THREAD_ENV_MODES: &[&str] = &["local", "worktree"];
pub const WORKTREE_SUBMODULES: &[&str] = &["recursive", "top-level", "none"];

/// One `scripts[]` entry. `icon`/`runOn*`/`async`/`previewUrl`/
/// `autoOpenPreview` keep the TS Option shape (absent stays absent).
#[derive(Debug, Clone, Default)]
pub struct T3ProjectFileScript {
    pub name: String,
    pub command: String,
    pub icon: Option<String>,
    pub run_on_worktree_create: Option<bool>,
    pub run_on_settle: Option<bool>,
    pub stop_on_settle: Option<bool>,
    pub async_: Option<bool>,
    pub preview_url: Option<String>,
    pub auto_open_preview: Option<bool>,
}

/// Serialize back to the wire object in TS insertion order:
/// name, command, icon, runOnWorktreeCreate, runOnSettle, stopOnSettle,
/// async, previewUrl, autoOpenPreview.
pub fn script_to_json(s: &T3ProjectFileScript) -> Value {
    let mut map = Map::new();
    map.insert("name".into(), Value::from(s.name.clone()));
    map.insert("command".into(), Value::from(s.command.clone()));
    if let Some(icon) = &s.icon {
        map.insert("icon".into(), Value::from(icon.clone()));
    }
    if let Some(v) = s.run_on_worktree_create {
        map.insert("runOnWorktreeCreate".into(), Value::from(v));
    }
    if let Some(v) = s.run_on_settle {
        map.insert("runOnSettle".into(), Value::from(v));
    }
    if let Some(v) = s.stop_on_settle {
        map.insert("stopOnSettle".into(), Value::from(v));
    }
    if let Some(v) = s.async_ {
        map.insert("async".into(), Value::from(v));
    }
    if let Some(v) = &s.preview_url {
        map.insert("previewUrl".into(), Value::from(v.clone()));
    }
    if let Some(v) = s.auto_open_preview {
        map.insert("autoOpenPreview".into(), Value::from(v));
    }
    Value::Object(map)
}

#[derive(Debug, Clone, Default)]
pub struct T3ProjectFile {
    pub schema: Option<String>,
    pub icon_path: Option<String>,
    pub default_thread_env_mode: Option<String>,
    pub worktree_submodules: Option<String>,
    pub worktree_sparse_patterns_path: Option<String>,
    pub scripts: Vec<T3ProjectFileScript>,
    /// True when the file declared a `scripts` key (even empty).
    pub has_scripts_key: bool,
}

#[derive(Debug, Clone)]
pub struct T3JsonError {
    pub reason: &'static str, // "invalid_json" | "invalid_schema"
    pub file: String,
    pub message: String,
}

impl T3JsonError {
    pub fn invalid_json(file: &Path) -> Self {
        T3JsonError {
            reason: "invalid_json",
            file: file.to_string_lossy().into_owned(),
            message: format!("{}: invalid JSON", file.to_string_lossy()),
        }
    }
    pub fn invalid_schema(file: &Path, where_: &str, message: &str) -> Self {
        T3JsonError {
            reason: "invalid_schema",
            file: file.to_string_lossy().into_owned(),
            message: format!("{}: {}: {}", file.to_string_lossy(), where_, message),
        }
    }
}

impl std::fmt::Display for T3JsonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for T3JsonError {}

fn is_plain_object(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

fn opt_trimmed_string(
    obj: &Map<String, Value>,
    key: &str,
    file: &Path,
    where_: &str,
    max_length: Option<usize>,
) -> Result<Option<String>, T3JsonError> {
    let value = match obj.get(key) {
        None => return Ok(None),
        Some(v) => v,
    };
    let s = match value.as_str() {
        Some(s) => s,
        None => {
            return Err(T3JsonError::invalid_schema(
                file,
                &format!("{where_}.{key}"),
                "must be a string",
            ))
        }
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(T3JsonError::invalid_schema(
            file,
            &format!("{where_}.{key}"),
            "must be a non-empty string",
        ));
    }
    if let Some(max) = max_length {
        if trimmed.chars().count() > max {
            return Err(T3JsonError::invalid_schema(
                file,
                &format!("{where_}.{key}"),
                &format!("must be at most {max} characters"),
            ));
        }
    }
    Ok(Some(trimmed.to_string()))
}

fn opt_boolean(
    obj: &Map<String, Value>,
    key: &str,
    file: &Path,
    where_: &str,
) -> Result<Option<bool>, T3JsonError> {
    let value = match obj.get(key) {
        None => return Ok(None),
        Some(v) => v,
    };
    match value.as_bool() {
        Some(b) => Ok(Some(b)),
        None => Err(T3JsonError::invalid_schema(
            file,
            &format!("{where_}.{key}"),
            "must be a boolean",
        )),
    }
}

fn opt_enum(
    obj: &Map<String, Value>,
    key: &str,
    allowed: &[&str],
    file: &Path,
    where_: &str,
) -> Result<Option<String>, T3JsonError> {
    let value = match obj.get(key) {
        None => return Ok(None),
        Some(v) => v,
    };
    match value.as_str() {
        Some(s) if allowed.contains(&s) => Ok(Some(s.to_string())),
        _ => Err(T3JsonError::invalid_schema(
            file,
            &format!("{where_}.{key}"),
            &format!("must be one of: {}", allowed.join(", ")),
        )),
    }
}

/// Validate one script object into the upstream `T3ProjectFileScript`
/// shape. Unknown keys are ignored. Shared by the file loader and the
/// settings/config script-list parser (which additionally allows `id`).
pub fn parse_t3_script_entry(
    value: &Value,
    file: &Path,
    where_: &str,
) -> Result<T3ProjectFileScript, T3JsonError> {
    let obj = match is_plain_object(value) {
        Some(o) => o,
        None => {
            return Err(T3JsonError::invalid_schema(
                file,
                where_,
                "must be an object",
            ))
        }
    };
    let name = opt_trimmed_string(obj, "name", file, where_, None)?;
    let command = opt_trimmed_string(obj, "command", file, where_, None)?;
    let name = match name {
        Some(n) => n,
        None => {
            return Err(T3JsonError::invalid_schema(
                file,
                &format!("{where_}.name"),
                "is required",
            ))
        }
    };
    let command = match command {
        Some(c) => c,
        None => {
            return Err(T3JsonError::invalid_schema(
                file,
                &format!("{where_}.command"),
                "is required",
            ))
        }
    };
    let mut script = T3ProjectFileScript {
        name,
        command,
        ..Default::default()
    };
    script.icon = opt_enum(obj, "icon", PROJECT_SCRIPT_ICONS, file, where_)?;
    script.run_on_worktree_create = opt_boolean(obj, "runOnWorktreeCreate", file, where_)?;
    script.run_on_settle = opt_boolean(obj, "runOnSettle", file, where_)?;
    script.stop_on_settle = opt_boolean(obj, "stopOnSettle", file, where_)?;
    script.async_ = opt_boolean(obj, "async", file, where_)?;
    script.auto_open_preview = opt_boolean(obj, "autoOpenPreview", file, where_)?;
    script.preview_url = opt_trimmed_string(obj, "previewUrl", file, where_, None)?;
    Ok(script)
}

/// Parse an already-decoded JSON value into a T3ProjectFile.
pub fn parse_t3_project_file(value: &Value, file: &Path) -> Result<T3ProjectFile, T3JsonError> {
    let obj = match is_plain_object(value) {
        Some(o) => o,
        None => {
            return Err(T3JsonError::invalid_schema(
                file,
                "(root)",
                "must be a JSON object",
            ))
        }
    };
    let mut result = T3ProjectFile {
        schema: opt_trimmed_string(obj, "$schema", file, "(root)", None)?,
        icon_path: opt_trimmed_string(
            obj,
            "iconPath",
            file,
            "(root)",
            Some(T3_PROJECT_FILE_PATH_MAX_LENGTH),
        )?,
        default_thread_env_mode: opt_enum(
            obj,
            "defaultThreadEnvMode",
            THREAD_ENV_MODES,
            file,
            "(root)",
        )?,
        worktree_submodules: opt_enum(
            obj,
            "worktreeSubmodules",
            WORKTREE_SUBMODULES,
            file,
            "(root)",
        )?,
        worktree_sparse_patterns_path: opt_trimmed_string(
            obj,
            "worktreeSparsePatternsPath",
            file,
            "(root)",
            Some(T3_PROJECT_FILE_PATH_MAX_LENGTH),
        )?,
        ..Default::default()
    };

    if let Some(raw_scripts) = obj.get("scripts") {
        result.has_scripts_key = true;
        let arr = match raw_scripts.as_array() {
            Some(a) => a,
            None => {
                return Err(T3JsonError::invalid_schema(
                    file,
                    "scripts",
                    "must be an array",
                ))
            }
        };
        if arr.len() > T3_PROJECT_FILE_MAX_SCRIPTS {
            return Err(T3JsonError::invalid_schema(
                file,
                "scripts",
                &format!(
                    "must contain at most {} entries",
                    T3_PROJECT_FILE_MAX_SCRIPTS
                ),
            ));
        }
        for (i, entry) in arr.iter().enumerate() {
            result
                .scripts
                .push(parse_t3_script_entry(entry, file, &format!("scripts[{i}]"))?);
        }
    }
    Ok(result)
}

/// Read and parse `<root>/t3.json`. Returns None when the file does not
/// exist; throws T3JsonError for malformed JSON or schema violations and
/// io errors otherwise.
pub fn load_t3_project_file(root: &str) -> Result<Option<T3ProjectFile>, T3JsonError> {
    let file: PathBuf = Path::new(root).join(T3_PROJECT_FILE_NAME);
    let raw = match fs::read_to_string(&file) {
        Ok(r) => r,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(T3JsonError {
                reason: "io",
                file: file.to_string_lossy().into_owned(),
                message: err.to_string(),
            })
        }
    };
    let decoded: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return Err(T3JsonError::invalid_json(&file)),
    };
    parse_t3_project_file(&decoded, &file).map(Some)
}
