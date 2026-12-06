//! rebuildup.secrets config — `config.json` under the herdr-provided
//! plugin config dir (`HERDR_PLUGIN_CONFIG_DIR` / pluginDirs resolution).
//!
//! The config holds *declarations only*: the Infisical domain/project and
//! named bindings `{name, env, ref}`. It never holds secret values, tokens,
//! or service credentials (ADR-0027 §2/§3; AGENTS §4).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use hoxay_herdr_client::dirs::plugin_dirs;
use serde_json::{json, Map, Value};

use crate::model::{
    validate_binding, Binding, BindingValidation, SecretsError, CANONICAL_INFISICAL_DOMAIN,
    PLUGIN_ID,
};

#[derive(Debug, Clone)]
pub struct SecretsConfig {
    pub domain: String,
    pub project_id: Option<String>,
    pub token_env: Option<String>,
    pub bindings: Vec<Binding>,
}

#[derive(Debug)]
pub struct InvalidBinding {
    pub name: String,
    pub error: String,
    /// Raw declared env/ref kept for display metadata only — the binding
    /// itself is never usable, so these are presentation hints, not a
    /// usable declaration.
    pub env: Option<String>,
    pub ref_: Option<String>,
}

#[derive(Debug)]
pub struct LoadedConfig {
    pub config: SecretsConfig,
    /// Binding names that failed validation (reported, never fatal alone).
    pub invalid_bindings: Vec<InvalidBinding>,
    pub warnings: Vec<String>,
}

pub fn config_file_path(config_dir: Option<&str>) -> PathBuf {
    let dir = config_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| plugin_dirs(PLUGIN_ID, None, None).config_dir);
    dir.join("config.json")
}

fn empty_config() -> SecretsConfig {
    SecretsConfig {
        domain: CANONICAL_INFISICAL_DOMAIN.to_string(),
        project_id: None,
        token_env: None,
        bindings: Vec::new(),
    }
}

fn is_record(value: &Value) -> bool {
    value.is_object()
}

fn config_error(file: &Path, message: String) -> SecretsError {
    SecretsError::new(
        format!("{} {}", file.display(), message),
        "error",
        Some("config_error"),
    )
}

/// Load and validate config.json. Missing file → empty config (no
/// bindings). Malformed JSON or wrong top-level shape → SecretsError
/// (`config_error`); individual bad bindings are collected as warnings
/// so one typo does not hide the rest.
pub fn load_config(config_dir: Option<&str>) -> Result<LoadedConfig, SecretsError> {
    let file = config_file_path(config_dir);
    let raw = match fs::read_to_string(&file) {
        Ok(raw) => raw,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Ok(LoadedConfig {
                config: empty_config(),
                invalid_bindings: Vec::new(),
                warnings: Vec::new(),
            });
        }
        Err(err) => {
            return Err(SecretsError::new(
                format!("cannot read config {}: {}", file.display(), err),
                "error",
                Some("config_error"),
            ));
        }
    };

    let parsed: Value = serde_json::from_str(&raw).map_err(|err| {
        SecretsError::new(
            format!(
                "config {} is not valid JSON: {}",
                file.display(),
                err
            ),
            "error",
            Some("config_error"),
        )
    })?;
    if !is_record(&parsed) {
        return Err(SecretsError::new(
            format!("config {} must contain a JSON object", file.display()),
            "error",
            Some("config_error"),
        ));
    }

    let mut warnings: Vec<String> = Vec::new();
    let infisical_raw = parsed
        .get("infisical")
        .filter(|v| is_record(v))
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let domain = infisical_raw
        .get("domain")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            warnings.push(
                "infisical.domain unset; using canonical default https://secrets.rebuildup.dev/api"
                    .to_string(),
            );
            CANONICAL_INFISICAL_DOMAIN.to_string()
        });
    if domain == "https://app.infisical.com/api" || domain == "https://app.infisical.com" {
        warnings.push(
            "infisical.domain points at Infisical managed Cloud; the canonical profile is the self-hosted instance (secrets-management skill §5)".to_string(),
        );
    }

    let mut config = empty_config();
    config.domain = domain;
    if let Some(pid) = infisical_raw
        .get("projectId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        config.project_id = Some(pid.to_string());
    }
    if let Some(te) = infisical_raw
        .get("tokenEnv")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        config.token_env = Some(te.to_string());
    }

    let mut invalid_bindings: Vec<InvalidBinding> = Vec::new();
    let bindings_raw = parsed.get("bindings").and_then(Value::as_array);
    if parsed.get("bindings").is_some() && bindings_raw.is_none() {
        warnings.push("config.bindings is not an array; ignored".to_string());
    }
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut seen_env: HashMap<String, String> = HashMap::new();
    if let Some(list) = bindings_raw {
        for raw_binding in list {
            // Declared env/ref survive validation failure so the TUI can
            // still render `ENV → ref` metadata for invalid rows.
            let raw_env = raw_binding
                .get("env")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let raw_ref = raw_binding
                .get("ref")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let invalid = |name: String, error: String| InvalidBinding {
                name,
                error,
                env: raw_env.clone(),
                ref_: raw_ref.clone(),
            };
            match validate_binding(raw_binding) {
                BindingValidation::Err { name, error } => {
                    invalid_bindings.push(invalid(name, error));
                }
                BindingValidation::Ok { binding, .. } => {
                    if !seen_names.insert(binding.name.clone()) {
                        invalid_bindings.push(invalid(
                            binding.name.clone(),
                            "duplicate binding name".to_string(),
                        ));
                        continue;
                    }
                    if let Some(other) = seen_env.get(&binding.env) {
                        invalid_bindings.push(invalid(
                            binding.name.clone(),
                            format!(
                                "env name {} already used by binding {}",
                                binding.env, other
                            ),
                        ));
                        continue;
                    }
                    seen_env.insert(binding.env.clone(), binding.name.clone());
                    config.bindings.push(binding);
                }
            }
        }
    }

    Ok(LoadedConfig {
        config,
        invalid_bindings,
        warnings,
    })
}

/// Write a starter config.json (no bindings, canonical domain). Refuses to
/// overwrite an existing file — bindings are user declarations and must
/// never be silently replaced.
pub fn write_initial_config(config_dir: Option<&str>) -> Result<String, SecretsError> {
    let dir = config_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| plugin_dirs(PLUGIN_ID, None, None).config_dir);
    let file = dir.join("config.json");
    let initial = json!({
        "infisical": { "domain": CANONICAL_INFISICAL_DOMAIN },
        "bindings": [],
    });
    fs::create_dir_all(&dir).map_err(|err| config_error(&file, err.to_string()))?;
    let body = format!("{}\n", serde_json::to_string_pretty(&initial).unwrap_or_default());
    // `wx` semantics: fail if the file already exists.
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file)
    {
        Ok(mut f) => {
            use std::io::Write;
            f.write_all(body.as_bytes())
                .map_err(|err| config_error(&file, err.to_string()))?;
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            return Err(SecretsError::new(
                format!("config already exists: {}", file.display()),
                "error",
                Some("config_error"),
            ));
        }
        Err(err) => return Err(config_error(&file, err.to_string())),
    }
    Ok(file.display().to_string())
}
