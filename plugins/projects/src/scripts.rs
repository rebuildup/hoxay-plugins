//! Project script definition resolution for rebuildup.projects (#50) —
//! Rust port of `plugins/projects/src/scripts.ts`.
//!
//! Resolution priority (highest wins, mirrors upstream
//! `resolveProjectScripts` where applicable):
//!   1. `override`    — per-project settings key `defaultProjectScripts`
//!   2. `env-default` — plugin config `defaultScripts`
//!   3. `t3.json`     — `scripts[]` at the repo root
//!   4. `builtin`     — built-in defaults (intentionally empty)
//!
//! The first *active* layer supplies the list wholesale. List entries
//! are definition objects (validated like `T3ProjectFileScript`, plus an
//! optional `id`) or bare strings naming a script defined in a
//! lower-priority layer.

use std::collections::HashSet;
use std::path::Path;

use serde_json::{Map, Value};

use crate::t3json::{parse_t3_script_entry, T3ProjectFileScript};

pub type ScriptSource = &'static str; // "override" | "env-default" | "t3.json" | "builtin"

/// A script definition as accepted from override/env/t3.json layers.
#[derive(Debug, Clone)]
pub struct ScriptDefinition {
    pub inner: T3ProjectFileScript,
    pub id: Option<String>,
}

/// One entry in a script list: a definition object or a name reference.
#[derive(Debug, Clone)]
pub enum ScriptListEntry {
    Name(String),
    Def(ScriptDefinition),
}

/// Fully resolved script emitted by `scripts list`.
#[derive(Debug, Clone)]
pub struct ResolvedScript {
    pub id: String,
    pub name: String,
    pub command: String,
    pub icon: String,
    pub run_on_worktree_create: bool,
    pub run_on_settle: Option<bool>,
    pub stop_on_settle: Option<bool>,
    pub async_: Option<bool>,
    pub preview_url: Option<String>,
    pub auto_open_preview: Option<bool>,
    pub source: ScriptSource,
}

/// Serialize to the wire object in the TS `ResolvedScript` literal order.
pub fn resolved_script_json(s: &ResolvedScript) -> Value {
    let mut map = Map::new();
    map.insert("id".into(), Value::from(s.id.clone()));
    map.insert("name".into(), Value::from(s.name.clone()));
    map.insert("command".into(), Value::from(s.command.clone()));
    map.insert("icon".into(), Value::from(s.icon.clone()));
    map.insert(
        "runOnWorktreeCreate".into(),
        Value::from(s.run_on_worktree_create),
    );
    match &s.run_on_settle {
        Some(v) => map.insert("runOnSettle".into(), Value::from(*v)),
        None => map.insert("runOnSettle".into(), Value::Null),
    };
    match &s.stop_on_settle {
        Some(v) => map.insert("stopOnSettle".into(), Value::from(*v)),
        None => map.insert("stopOnSettle".into(), Value::Null),
    };
    match &s.async_ {
        Some(v) => map.insert("async".into(), Value::from(*v)),
        None => map.insert("async".into(), Value::Null),
    };
    match &s.preview_url {
        Some(v) => map.insert("previewUrl".into(), Value::from(v.clone())),
        None => map.insert("previewUrl".into(), Value::Null),
    };
    match &s.auto_open_preview {
        Some(v) => map.insert("autoOpenPreview".into(), Value::from(*v)),
        None => map.insert("autoOpenPreview".into(), Value::Null),
    };
    map.insert("source".into(), Value::from(s.source));
    Value::Object(map)
}

#[derive(Debug, Clone)]
pub struct ScriptError {
    pub reason: &'static str, // "invalid_script_list" | "unknown_script"
    pub layer: String,
    pub message: String,
}

impl std::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for ScriptError {}

fn script_list_invalid(layer: &str, message: &str) -> ScriptError {
    ScriptError {
        reason: "invalid_script_list",
        layer: layer.to_string(),
        message: format!("{layer}: {message}"),
    }
}

/// Built-in script defaults. Upstream ships none; kept empty deliberately.
pub const BUILTIN_SCRIPTS: &[ScriptDefinition] = &[];

///
/// Normalize a raw layer value into script entries. Accepts a JSON array
/// directly or a string containing a JSON array (settings values are
/// stored verbatim as strings). Throws ScriptError on anything else.
pub fn parse_script_entries(raw: &Value, layer: &str) -> Result<Vec<ScriptListEntry>, ScriptError> {
    let mut value = raw.clone();
    if let Some(s) = value.as_str() {
        value = match serde_json::from_str(s) {
            Ok(v) => v,
            Err(_) => {
                return Err(script_list_invalid(layer, "is not valid JSON"));
            }
        };
    }
    let arr = match value.as_array() {
        Some(a) => a,
        None => {
            return Err(script_list_invalid(
                layer,
                "must be a JSON array of script names or definitions",
            ));
        }
    };
    let mut out = Vec::with_capacity(arr.len());
    for (i, entry) in arr.iter().enumerate() {
        let where_ = format!("{layer}[{i}]");
        if let Some(s) = entry.as_str() {
            let name = s.trim();
            if name.is_empty() {
                return Err(script_list_invalid(layer, &format!("{where_} must be non-empty")));
            }
            out.push(ScriptListEntry::Name(name.to_string()));
            continue;
        }
        if !entry.is_object() {
            return Err(script_list_invalid(
                layer,
                &format!("{where_} must be a string or an object"),
            ));
        }
        // t3.json schema validation; `id` is plugin-side metadata.
        // The TS error path strips the `${layer}: ` prefix from the
        // T3JsonError message before wrapping — reproduce that.
        let mut def_inner = match parse_t3_script_entry(entry, Path::new(layer), &where_) {
            Ok(d) => d,
            Err(e) => {
                // e.message is "{file}: {where}: {msg}" where file == layer
                // and where == where_ — strip the "{layer}: " prefix.
                let stripped = e.message.strip_prefix(&format!("{layer}: ")).unwrap_or(&e.message);
                return Err(script_list_invalid(layer, stripped));
            }
        };
        let _ = &mut def_inner;
        let mut def = ScriptDefinition {
            inner: def_inner,
            id: None,
        };
        if let Some(id_val) = entry.get("id") {
            match id_val.as_str() {
                Some(s) if !s.trim().is_empty() => def.id = Some(s.trim().to_string()),
                _ => {
                    return Err(script_list_invalid(
                        layer,
                        &format!("{where_}.id must be a non-empty string"),
                    ));
                }
            }
        }
        out.push(ScriptListEntry::Def(def));
    }
    Ok(out)
}

struct ScriptPool {
    source: ScriptSource,
    /// Present (possibly empty) means this layer is active.
    entries: Option<Vec<ScriptListEntry>>,
}

fn slugify(name: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = true; // trims leading dashes
    for ch in name.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "script".to_string()
    } else {
        slug
    }
}

fn to_resolved(
    def: &ScriptDefinition,
    source: ScriptSource,
    used_ids: &mut HashSet<String>,
) -> ResolvedScript {
    let base = def.id.clone().unwrap_or_else(|| slugify(&def.inner.name));
    let mut id = base.clone();
    let mut n = 2;
    while used_ids.contains(&id) {
        id = format!("{base}-{n}");
        n += 1;
    }
    used_ids.insert(id.clone());
    ResolvedScript {
        id,
        name: def.inner.name.clone(),
        command: def.inner.command.clone(),
        icon: def
            .inner
            .icon
            .clone()
            .unwrap_or_else(|| "play".to_string()),
        run_on_worktree_create: def.inner.run_on_worktree_create.unwrap_or(false),
        run_on_settle: def.inner.run_on_settle,
        stop_on_settle: def.inner.stop_on_settle,
        async_: def.inner.async_,
        preview_url: def.inner.preview_url.clone(),
        auto_open_preview: def.inner.auto_open_preview,
        source,
    }
}

pub struct ScriptLayers<'a> {
    /// Raw `defaultProjectScripts` settings value, None when unset.
    pub override_: Option<&'a Value>,
    /// Raw `defaultScripts` plugin config value, None when unset.
    pub env_default: Option<&'a Value>,
    /// Scripts parsed from the target repo's t3.json.
    pub t3_scripts: Option<&'a [T3ProjectFileScript]>,
    /// Built-in definitions (injectable for tests).
    pub builtin: Option<&'a [ScriptDefinition]>,
}

///
/// Resolve the effective script list for a target. Throws ScriptError
/// (`invalid_script_list` / `unknown_script`) on malformed layers or
/// unresolvable name references.
pub fn resolve_scripts(layers: &ScriptLayers) -> Result<Vec<ResolvedScript>, ScriptError> {
    let mut pools: Vec<ScriptPool> = vec![
        ScriptPool {
            source: "override",
            entries: match layers.override_ {
                None => None,
                Some(raw) => Some(parse_script_entries(
                    raw,
                    "override.defaultProjectScripts",
                )?),
            },
        },
        ScriptPool {
            source: "env-default",
            entries: match layers.env_default {
                None => None,
                Some(raw) => Some(parse_script_entries(raw, "env.defaultScripts")?),
            },
        },
        ScriptPool {
            source: "t3.json",
            entries: match layers.t3_scripts {
                None => None,
                Some(scripts) if scripts.is_empty() => None,
                Some(scripts) => Some(
                    scripts
                        .iter()
                        .map(|s| ScriptListEntry::Def(ScriptDefinition {
                            inner: s.clone(),
                            id: None,
                        }))
                        .collect(),
                ),
            },
        },
        ScriptPool {
            source: "builtin",
            entries: match layers.builtin {
                None => None,
                Some(defs) if defs.is_empty() => None,
                Some(defs) => Some(
                    defs.iter()
                        .map(|d| ScriptListEntry::Def(d.clone()))
                        .collect(),
                ),
            },
        },
    ];

    let selected = match pools.iter().position(|p| p.entries.is_some()) {
        Some(i) => i,
        None => return Ok(vec![]),
    };
    let pool_entries = pools[selected].entries.take().unwrap();

    // Name-reference candidates: definitions from lower-priority layers
    // in order, then definitions inside the selected layer itself.
    let mut candidates: Vec<(String, ScriptDefinition, ScriptSource)> = Vec::new();
    for lower in pools.iter().skip(selected + 1) {
        if let Some(entries) = &lower.entries {
            for entry in entries {
                if let ScriptListEntry::Def(def) = entry {
                    candidates.push((def.inner.name.clone(), def.clone(), lower.source));
                }
            }
        }
    }
    for entry in &pool_entries {
        if let ScriptListEntry::Def(def) = entry {
            candidates.push((def.inner.name.clone(), def.clone(), pools[selected].source));
        }
    }

    let mut used_ids = HashSet::new();
    let mut resolved = Vec::new();
    for entry in &pool_entries {
        match entry {
            ScriptListEntry::Name(name) => {
                let match_ = candidates.iter().find(|(n, _, _)| n == name);
                let (_, def, source) = match match_ {
                    Some(m) => m,
                    None => {
                        return Err(ScriptError {
                            reason: "unknown_script",
                            layer: pools[selected].source.to_string(),
                            message: format!(
                                "{}: no script named \"{name}\" in lower-priority layers",
                                pools[selected].source
                            ),
                        });
                    }
                };
                resolved.push(to_resolved(def, source, &mut used_ids));
            }
            ScriptListEntry::Def(def) => {
                resolved.push(to_resolved(def, pools[selected].source, &mut used_ids));
            }
        }
    }
    Ok(resolved)
}
