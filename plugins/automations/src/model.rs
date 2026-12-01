//! Task/run model for rebuildup.automations — contract
//! `herdr-plugins.automations/v1` (STABLE, Issues #144–#147).
//!
//! Pure functions only: schedule schema validation, deterministic
//! occurrence computation, missed-run derivation, and record/view
//! shaping. No I/O, no clock — every function takes `now` explicitly so
//! contract tests run on a fake clock (ADR-0022: the plugin holds no
//! time; reads resolve missed occurrences deterministically).
//!
//! Rust port of `src/model.ts`; semantics mirror the TS implementation
//! exactly, including the Intl-based timezone math (chrono-tz).

use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, TimeZone, Timelike, Weekday};
use chrono_tz::Tz;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::str::FromStr;
use std::sync::OnceLock;

pub const CONTRACT: &str = "herdr-plugins.automations/v1";
pub const PLUGIN_ID: &str = "rebuildup.automations";
pub const STATE_SCHEMA_VERSION: u64 = 1;

/// Upstream parity: T3 `MIN_SCHEDULED_TASK_INTERVAL_MS`.
pub const MIN_INTERVAL_MS: i64 = 60_000;

/// Occurrences younger than this are "in flight", not `missed`.
pub const MISSED_GRACE_MS: i64 = 60_000;

/// Cap on missed occurrences reported/materialized per task per read.
pub const MAX_MISSED_REPORTED: usize = 200;

/// Bound on occurrence instants materialized for missed derivation.
const MISSED_SCAN_LIMIT: usize = 5_000;

/// Cap on how far back fixed_time enumeration scans for owed occurrences.
const MAX_FIXED_TIME_DAYS_BACK: i64 = 3660;

/// Cap on undrained hook marks per session registry (#146).
pub const MAX_PENDING_EVENTS: usize = 500;

pub const MISFIRE_POLICIES: [&str; 2] = ["skip", "run_once"];

pub const RUN_STATUSES: [&str; 7] = [
    "scheduled",
    "running",
    "success",
    "failed",
    "skipped",
    "cancelled",
    "missed",
];

pub const RUN_TRIGGERS: [&str; 4] = ["schedule", "manual", "event", "webhook"];

/// herdr `[[events]]` hook event names an `event` schedule may subscribe to.
pub const HOOK_EVENT_NAMES: [&str; 22] = [
    "workspace.created",
    "workspace.updated",
    "workspace.closed",
    "workspace.renamed",
    "workspace.moved",
    "workspace.reordered",
    "workspace.focused",
    "worktree.created",
    "worktree.opened",
    "worktree.removed",
    "tab.created",
    "tab.closed",
    "tab.renamed",
    "tab.moved",
    "tab.focused",
    "pane.created",
    "pane.closed",
    "pane.focused",
    "pane.moved",
    "pane.exited",
    "pane.agent_detected",
    "pane.agent_status_changed",
];

/// herdr `AgentStatus` values usable in `event.filter.agent_status`.
pub const AGENT_STATUSES: [&str; 5] = ["idle", "working", "blocked", "done", "unknown"];

/// Optional `event` schedule filter — every set field must match.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct EventScheduleFilter {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_status: Option<String>,
}

/// A validated schedule. `webhook` is permanently unsupported in v1
/// (ADR-0026) and rejected at parse time.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Schedule {
    Interval { every_ms: i64 },
    FixedTime {
        time_of_day: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        weekdays: Option<Vec<i64>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        time_zone: Option<String>,
    },
    Once { run_at: String },
    Event {
        on: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        filter: Option<EventScheduleFilter>,
        #[serde(skip_serializing_if = "Option::is_none")]
        debounce_ms: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cooldown_ms: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_fires: Option<i64>,
    },
}

/// A validated destination (ADR-0023 §1).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Destination {
    Pane { pane_id: String },
    Launch {
        surface: LaunchSurface,
        agent: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        launch_args: Option<Vec<String>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        via: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        handoff_record_id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum LaunchSurface {
    Workspace { workspace_id: String },
    NewWorkspace { new_workspace: bool },
    Tab { tab_id: String },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TaskRecord {
    pub contract: String,
    pub task_id: String,
    pub name: String,
    pub prompt: String,
    pub schedule: Schedule,
    pub enabled: bool,
    pub misfire: String,
    pub destination: Destination,
    pub created_by: String,
    pub created_at: String,
    pub updated_at: String,
    pub enabled_at: String,
    pub disabled_at: Option<String>,
    pub schedule_anchor_at: String,
    pub last_run_at: Option<String>,
    pub run_count: i64,
}

impl TaskRecord {
    pub fn schedule_is_interval(&self) -> bool {
        matches!(self.schedule, Schedule::Interval { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_status_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunRecord {
    pub contract: String,
    pub run_id: String,
    pub task_id: String,
    pub trigger: String,
    pub scheduled_for: Option<String>,
    pub status: String,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub destination_snapshot: Option<Value>,
    /// Observed values only — never fabricated (AGENTS §4). Stored
    /// verbatim like the TS `Record` cast; known keys are
    /// `summary`/`agent_status`/`agent_status_at`.
    pub result: Option<Value>,
    pub error: Option<RunError>,
}

/// A lazily-derived missed occurrence merged into `runs` output.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DerivedMissedRun {
    pub contract: String,
    pub run_id: Option<String>,
    pub task_id: String,
    pub trigger: String,
    pub scheduled_for: String,
    pub status: String,
    pub derived: bool,
    pub created_at: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub destination_snapshot: Option<Value>,
    pub result: Option<Value>,
    pub error: RunError,
}

/// Stored pending-event mark recorded by the `[[events]]` hook (#146).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PendingEventMark {
    pub event: String,
    pub received_at: String,
    pub data: Value,
}

/// Persisted driver record (#145).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DriverRecord {
    pub contract: String,
    pub driver_id: String,
    pub kind: String,
    pub status: String,
    pub detail: String,
    pub pid: Option<i64>,
    pub platform: Option<String>,
    pub entry: Option<String>,
    pub installed_at: Option<String>,
    pub updated_at: String,
}

/// Driver coverage states reported on task views.
pub const DRIVER_STATES: [&str; 5] = [
    "os-scheduler",
    "watch",
    "none",
    "install_failed",
    "stale",
];

#[derive(Debug)]
pub struct AutomationsError {
    pub code: String,
    pub message: String,
    pub task_id: Option<String>,
}

impl AutomationsError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            task_id: None,
        }
    }
    pub fn with_task(code: &str, message: impl Into<String>, task_id: &str) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            task_id: Some(task_id.to_string()),
        }
    }
}

impl std::fmt::Display for AutomationsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for AutomationsError {}

pub type Result<T> = std::result::Result<T, AutomationsError>;

// ---------------------------------------------------------------------------
// Time helpers (JS Date parity)
// ---------------------------------------------------------------------------

/// ISO-8601 with milliseconds and `Z`, matching JS `Date.toISOString()`.
pub fn iso(ms: i64) -> String {
    match DateTime::from_timestamp_millis(ms) {
        Some(dt) => dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        None => "1970-01-01T00:00:00.000Z".to_string(),
    }
}

/// Lenient ISO-8601 parse (`Date.parse` parity for the formats the plugin
/// itself writes plus common variants). Naive date-times are assumed UTC —
/// the plugin only ever stores offset-bearing instants.
pub fn parse_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp_millis());
    }
    // `+0900` / `+09:00` without the `T` separator variants.
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f%:z", "%Y-%m-%dT%H:%M:%S%.f%z"] {
        if let Ok(dt) = DateTime::parse_from_str(s, fmt) {
            return Some(dt.timestamp_millis());
        }
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(naive.and_utc().timestamp_millis());
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(date.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp_millis());
    }
    None
}

/// /(Z|[+-]\d{2}:?\d{2})$/ — trailing Z or ±hh:mm / ±hhmm offset.
fn has_utc_offset(s: &str) -> bool {
    let b = s.as_bytes();
    let n = b.len();
    if n == 0 {
        return false;
    }
    if b[n - 1] == b'Z' {
        return true;
    }
    for len in [6usize, 5] {
        if n < len {
            continue;
        }
        let t = &b[n - len..];
        if t[0] != b'+' && t[0] != b'-' {
            continue;
        }
        let digits: Vec<u8> = t[1..]
            .iter()
            .copied()
            .filter(|c| *c != b':')
            .collect();
        if digits.len() == 4 && digits.iter().all(|c| c.is_ascii_digit()) {
            // The char before the offset must not be a digit either —
            // the offset directly follows the time component.
            return true;
        }
    }
    false
}

fn utc_ms(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
    NaiveDate::from_ymd_opt(y, mo, d)
        .and_then(|date| date.and_hms_opt(h, mi, 0))
        .map(|dt| dt.and_utc().timestamp_millis())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Validation helpers
// ---------------------------------------------------------------------------

fn is_record(value: &Value) -> bool {
    value.is_object()
}

fn req_string_field<'a>(obj: &'a Map<String, Value>, field: &str) -> Result<&'a str> {
    match obj.get(field).and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => Ok(s),
        _ => Err(AutomationsError::new(
            "invalid_schedule",
            format!("schedule.{} must be a non-empty string", field),
        )),
    }
}


fn valid_time_of_day(s: &str) -> bool {
    // Manual check mirroring /^([01]\d|2[0-3]):[0-5]\d$/.
    let b = s.as_bytes();
    b.len() == 5
        && b[2] == b':'
        && b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[3].is_ascii_digit()
        && b[4].is_ascii_digit()
        && {
            let h = (b[0] - b'0') as i32 * 10 + (b[1] - b'0') as i32;
            let m = (b[3] - b'0') as i32 * 10 + (b[4] - b'0') as i32;
            (0..=23).contains(&h) && (0..=59).contains(&m) && !(h == 24)
        }
        && ((b[0] == b'0' || b[0] == b'1' || b[0] == b'2') && (b[0] != b'2' || b[1] <= b'3'))
}

fn valid_time_zone(name: &str) -> bool {
    Tz::from_str(name).is_ok()
}

fn host_time_zone() -> Tz {
    static HOST_TZ: OnceLock<Tz> = OnceLock::new();
    *HOST_TZ.get_or_init(|| {
        iana_time_zone::get_timezone()
            .ok()
            .and_then(|name| Tz::from_str(&name).ok())
            .unwrap_or(Tz::UTC)
    })
}

fn schedule_zone(schedule: &Schedule) -> Tz {
    match schedule {
        Schedule::FixedTime { time_zone, .. } => time_zone
            .as_deref()
            .and_then(|z| Tz::from_str(z).ok())
            .unwrap_or_else(host_time_zone),
        _ => Tz::UTC,
    }
}

fn parse_time_of_day(tod: &str) -> (u32, u32) {
    let mut it = tod.split(':');
    let h = it.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let m = it.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    (h, m)
}

/// Schema-validate a schedule from raw JSON (`unknown` in TS).
pub fn parse_schedule(raw: &Value) -> Result<Schedule> {
    let obj = raw
        .as_object()
        .ok_or_else(|| AutomationsError::new("invalid_schedule", "schedule must be an object"))?;
    let ty = obj
        .get("type")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AutomationsError::new("invalid_schedule", "schedule.type is required"))?;
    if ty == "webhook" {
        return Err(AutomationsError::new(
            "unsupported_schedule",
            format!(
                "schedule type '{}' is unsupported in v1 (webhook is an upstream gap, ADR-0026) and cannot be created or updated",
                ty
            ),
        ));
    }
    match ty {
        "interval" => {
            let every = obj.get("every_ms").and_then(|v| v.as_f64());
            match every {
                Some(e) if e.is_finite() && e >= MIN_INTERVAL_MS as f64 => {
                    Ok(Schedule::Interval {
                        every_ms: e.floor() as i64,
                    })
                }
                _ => Err(AutomationsError::new(
                    "invalid_schedule",
                    format!("interval.every_ms must be a number >= {}", MIN_INTERVAL_MS),
                )),
            }
        }
        "fixed_time" => {
            let time_of_day = req_string_field(obj, "time_of_day")?.to_string();
            if !valid_time_of_day(&time_of_day) {
                return Err(AutomationsError::new(
                    "invalid_schedule",
                    "fixed_time.time_of_day must be HH:MM (24h)",
                ));
            }
            let mut weekdays: Option<Vec<i64>> = None;
            if let Some(w) = obj.get("weekdays") {
                let arr = w.as_array().ok_or_else(|| {
                    AutomationsError::new(
                        "invalid_schedule",
                        "fixed_time.weekdays must be a non-empty array of integers 0(Sunday)..6(Saturday)",
                    )
                })?;
                if arr.is_empty()
                    || arr.iter().any(|d| {
                        !d.as_f64()
                            .map(|f| f.fract() == 0.0 && (0.0..=6.0).contains(&f))
                            .unwrap_or(false)
                    })
                {
                    return Err(AutomationsError::new(
                        "invalid_schedule",
                        "fixed_time.weekdays must be a non-empty array of integers 0(Sunday)..6(Saturday)",
                    ));
                }
                let set: BTreeSet<i64> = arr
                    .iter()
                    .filter_map(|d| d.as_f64().map(|f| f as i64))
                    .collect();
                weekdays = Some(set.into_iter().collect());
            }
            let mut time_zone: Option<String> = None;
            if obj.contains_key("time_zone") {
                let tz = req_string_field(obj, "time_zone")?;
                if !valid_time_zone(tz) {
                    return Err(AutomationsError::new(
                        "invalid_schedule",
                        format!(
                            "fixed_time.time_zone '{}' is not a valid IANA time zone name",
                            tz
                        ),
                    ));
                }
                time_zone = Some(tz.to_string());
            }
            Ok(Schedule::FixedTime {
                time_of_day,
                weekdays,
                time_zone,
            })
        }
        "once" => {
            let run_at = req_string_field(obj, "run_at")?;
            let Some(ms) = parse_ms(run_at) else {
                return Err(AutomationsError::new(
                    "invalid_schedule",
                    "once.run_at must be an ISO 8601 timestamp",
                ));
            };
            // Offset (or Z) is mandatory — a bare local datetime is
            // ambiguous. Mirrors /(Z|[+-]\d{2}:?\d{2})$/.
            if !has_utc_offset(run_at) {
                return Err(AutomationsError::new(
                    "invalid_schedule",
                    "once.run_at must include an explicit UTC offset",
                ));
            }
            Ok(Schedule::Once {
                run_at: iso(ms),
            })
        }
        "event" => {
            let on = req_string_field(obj, "on")?.to_string();
            if !HOOK_EVENT_NAMES.contains(&on.as_str()) {
                return Err(AutomationsError::new(
                    "invalid_schedule",
                    format!(
                        "event.on '{}' is not a herdr plugin-hook event — supported: {}",
                        on,
                        HOOK_EVENT_NAMES.join(", ")
                    ),
                ));
            }
            let mut filter: Option<EventScheduleFilter> = None;
            if let Some(f) = obj.get("filter") {
                let fobj = f.as_object().ok_or_else(|| {
                    AutomationsError::new("invalid_schedule", "event.filter must be an object")
                })?;
                let mut out = EventScheduleFilter::default();
                for key in ["pane_id", "tab_id", "workspace_id", "agent"] {
                    if let Some(v) = fobj.get(key) {
                        let s = v.as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
                            AutomationsError::new(
                                "invalid_schedule",
                                format!("event.filter.{} must be a non-empty string", key),
                            )
                        })?;
                        match key {
                            "pane_id" => out.pane_id = Some(s.to_string()),
                            "tab_id" => out.tab_id = Some(s.to_string()),
                            "workspace_id" => out.workspace_id = Some(s.to_string()),
                            _ => out.agent = Some(s.to_string()),
                        }
                    }
                }
                if let Some(v) = fobj.get("agent_status") {
                    let s = v.as_str().ok_or_else(|| {
                        AutomationsError::new(
                            "invalid_schedule",
                            format!(
                                "event.filter.agent_status must be one of {}",
                                AGENT_STATUSES.join("|")
                            ),
                        )
                    })?;
                    if !AGENT_STATUSES.contains(&s) {
                        return Err(AutomationsError::new(
                            "invalid_schedule",
                            format!(
                                "event.filter.agent_status must be one of {}",
                                AGENT_STATUSES.join("|")
                            ),
                        ));
                    }
                    out.agent_status = Some(s.to_string());
                }
                filter = Some(out);
            }
            let mut debounce_ms = None;
            let mut cooldown_ms = None;
            for (key, slot) in [
                ("debounce_ms", &mut debounce_ms),
                ("cooldown_ms", &mut cooldown_ms),
            ] {
                if let Some(v) = obj.get(key) {
                    // JS Number.isInteger parity: integral floats count.
                    let n = v.as_f64().and_then(|f| {
                        if f.fract() == 0.0 && f >= 0.0 && f <= f64::from(i32::MAX) {
                            Some(f as i64)
                        } else {
                            None
                        }
                    });
                    match n {
                        Some(n) => *slot = Some(n),
                        None => {
                            return Err(AutomationsError::new(
                                "invalid_schedule",
                                format!("event.{} must be an integer 0..2147483647", key),
                            ))
                        }
                    }
                }
            }
            let mut max_fires = None;
            if let Some(v) = obj.get("max_fires") {
                match v.as_f64().and_then(|f| {
                    if f.fract() == 0.0 && (1.0..=1_000_000.0).contains(&f) {
                        Some(f as i64)
                    } else {
                        None
                    }
                }) {
                    Some(n) => max_fires = Some(n),
                    None => {
                        return Err(AutomationsError::new(
                            "invalid_schedule",
                            "event.max_fires must be an integer 1..1000000",
                        ))
                    }
                }
            }
            Ok(Schedule::Event {
                on,
                filter,
                debounce_ms,
                cooldown_ms,
                max_fires,
            })
        }
        other => Err(AutomationsError::new(
            "invalid_schedule",
            format!(
                "unknown schedule type '{}' — v1 accepts interval|fixed_time|once|event",
                other
            ),
        )),
    }
}

/// `once` schedules must point at the future at write time.
pub fn assert_once_in_future(schedule: &Schedule, now_ms: i64) -> Result<()> {
    if let Schedule::Once { run_at } = schedule {
        if let Some(ms) = parse_ms(run_at) {
            if ms <= now_ms {
                return Err(AutomationsError::new(
                    "invalid_schedule",
                    format!("once.run_at {} is not in the future", run_at),
                ));
            }
        }
    }
    Ok(())
}

/// Schema-validate a destination (ADR-0023 §1). Structural only —
/// liveness is a fire-time concern, never a registry-write concern.
pub fn parse_destination(raw: &Value) -> Result<Destination> {
    let obj = raw
        .as_object()
        .ok_or_else(|| AutomationsError::new("invalid_task", "destination must be an object"))?;
    match obj.get("kind").and_then(|v| v.as_str()) {
        Some("pane") => {
            let pane_id = obj
                .get("pane_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    AutomationsError::new(
                        "invalid_task",
                        "destination.pane_id must be a non-empty string",
                    )
                })?;
            Ok(Destination::Pane {
                pane_id: pane_id.to_string(),
            })
        }
        Some("launch") => {
            let agent = obj
                .get("agent")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    AutomationsError::new("invalid_task", "destination.agent must be a non-empty string")
                })?;
            let surface_raw = obj.get("surface");
            let surface = match surface_raw.and_then(|v| v.as_object()) {
                Some(s) if s.get("workspace_id").and_then(|v| v.as_str()).is_some() => {
                    LaunchSurface::Workspace {
                        workspace_id: s
                            .get("workspace_id")
                            .and_then(|v| v.as_str())
                            .unwrap()
                            .to_string(),
                    }
                }
                Some(s) if s.get("new_workspace") == Some(&Value::Bool(true)) => {
                    LaunchSurface::NewWorkspace { new_workspace: true }
                }
                Some(s) if s.get("tab_id").and_then(|v| v.as_str()).is_some() => {
                    LaunchSurface::Tab {
                        tab_id: s
                            .get("tab_id")
                            .and_then(|v| v.as_str())
                            .unwrap()
                            .to_string(),
                    }
                }
                _ => {
                    return Err(AutomationsError::new(
                        "invalid_task",
                        "destination.surface must be {workspace_id} | {new_workspace:true} | {tab_id}",
                    ))
                }
            };
            let launch_args = match obj.get("launch_args") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let arr = v.as_array().ok_or_else(|| {
                        AutomationsError::new(
                            "invalid_task",
                            "destination.launch_args must be an array of strings",
                        )
                    })?;
                    if arr.iter().any(|a| !a.is_string()) {
                        return Err(AutomationsError::new(
                            "invalid_task",
                            "destination.launch_args must be an array of strings",
                        ));
                    }
                    Some(arr.iter().filter_map(|a| a.as_str().map(String::from)).collect())
                }
            };
            let via = match obj.get("via") {
                None | Some(Value::Null) => None,
                Some(v) => match v.as_str() {
                    Some("direct") | Some("handoff-execute") => Some(v.as_str().unwrap().to_string()),
                    _ => {
                        return Err(AutomationsError::new(
                            "invalid_task",
                            "destination.via must be 'direct' or reserved 'handoff-execute'",
                        ))
                    }
                },
            };
            let handoff_record_id = match obj.get("handoff_record_id") {
                None | Some(Value::Null) => None,
                Some(v) => match v.as_str().filter(|s| !s.is_empty()) {
                    Some(s) => Some(s.to_string()),
                    None => {
                        return Err(AutomationsError::new(
                            "invalid_task",
                            "destination.handoff_record_id must be a non-empty string",
                        ))
                    }
                },
            };
            Ok(Destination::Launch {
                surface,
                agent: agent.to_string(),
                launch_args,
                via,
                handoff_record_id,
            })
        }
        _ => Err(AutomationsError::new(
            "invalid_task",
            "destination.kind must be 'pane' or 'launch'",
        )),
    }
}

// ---------------------------------------------------------------------------
// Stored-record parsing (state load — strict; corrupt state is an error)
// ---------------------------------------------------------------------------

fn as_string(v: &Value, field: &str) -> Result<String> {
    v.as_str()
        .map(String::from)
        .ok_or_else(|| AutomationsError::new("state_corrupt", format!("stored {} is not a string", field)))
}

fn as_nullable_string(v: Option<&Value>, field: &str) -> Result<Option<String>> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(v) => as_string(v, field).map(Some),
    }
}

fn corrupt(msg: impl Into<String>) -> AutomationsError {
    AutomationsError::new("state_corrupt", msg)
}

pub fn parse_stored_schedule(raw: &Value) -> Result<Schedule> {
    parse_schedule(raw).map_err(|e| corrupt(format!("stored schedule invalid: {}", e.message)))
}

pub fn parse_stored_destination(raw: &Value) -> Result<Destination> {
    parse_destination(raw).map_err(|e| corrupt(format!("stored destination invalid: {}", e.message)))
}

pub fn parse_stored_task(raw: &Value) -> Result<TaskRecord> {
    let obj = raw
        .as_object()
        .ok_or_else(|| corrupt("stored task is not an object"))?;
    let enabled = obj.get("enabled").and_then(|v| v.as_bool()).ok_or_else(|| {
        corrupt("stored task.enabled is not a boolean")
    })?;
    let misfire = obj.get("misfire").and_then(|v| v.as_str()).unwrap_or("");
    if misfire != "skip" && misfire != "run_once" {
        return Err(corrupt("stored task.misfire invalid"));
    }
    let run_count = obj.get("run_count").and_then(|v| v.as_f64());
    match run_count {
        Some(n) if n.fract() == 0.0 && n >= 0.0 => {}
        _ => return Err(corrupt("stored task.run_count invalid")),
    }
    let disabled_at = obj.get("disabled_at");
    if let Some(v) = disabled_at {
        if !v.is_null() && !v.is_string() {
            return Err(corrupt("stored task.disabled_at invalid"));
        }
    }
    Ok(TaskRecord {
        contract: CONTRACT.to_string(),
        task_id: as_string(obj.get("task_id").unwrap_or(&Value::Null), "task.task_id")?,
        name: as_string(obj.get("name").unwrap_or(&Value::Null), "task.name")?,
        prompt: as_string(obj.get("prompt").unwrap_or(&Value::Null), "task.prompt")?,
        schedule: parse_stored_schedule(obj.get("schedule").unwrap_or(&Value::Null))?,
        enabled,
        misfire: misfire.to_string(),
        destination: parse_stored_destination(obj.get("destination").unwrap_or(&Value::Null))?,
        created_by: as_string(obj.get("created_by").unwrap_or(&Value::Null), "task.created_by")?,
        created_at: as_string(obj.get("created_at").unwrap_or(&Value::Null), "task.created_at")?,
        updated_at: as_string(obj.get("updated_at").unwrap_or(&Value::Null), "task.updated_at")?,
        enabled_at: as_string(obj.get("enabled_at").unwrap_or(&Value::Null), "task.enabled_at")?,
        disabled_at: match disabled_at {
            Some(Value::String(s)) => Some(s.clone()),
            _ => None,
        },
        schedule_anchor_at: as_string(
            obj.get("schedule_anchor_at").unwrap_or(&Value::Null),
            "task.schedule_anchor_at",
        )?,
        last_run_at: as_nullable_string(obj.get("last_run_at"), "task.last_run_at")?,
        run_count: run_count.unwrap_or(0.0) as i64,
    })
}

fn parse_run_result(v: &Value) -> Result<Option<Value>> {
    if v.is_null() {
        return Ok(None);
    }
    if !v.is_object() {
        return Err(corrupt("stored run.result invalid"));
    }
    Ok(Some(v.clone()))
}

fn parse_run_error(v: &Value) -> Result<Option<RunError>> {
    if v.is_null() {
        return Ok(None);
    }
    let obj = v.as_object().ok_or_else(|| corrupt("stored run.error invalid"))?;
    Ok(Some(RunError {
        code: obj.get("code").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        message: obj
            .get("message")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
    }))
}

pub fn parse_stored_run(raw: &Value) -> Result<RunRecord> {
    let obj = raw
        .as_object()
        .ok_or_else(|| corrupt("stored run is not an object"))?;
    let status = obj.get("status").and_then(|v| v.as_str()).unwrap_or("");
    if !RUN_STATUSES.contains(&status) {
        return Err(corrupt("stored run.status invalid"));
    }
    let trigger = obj.get("trigger").and_then(|v| v.as_str()).unwrap_or("");
    if !RUN_TRIGGERS.contains(&trigger) {
        return Err(corrupt("stored run.trigger invalid"));
    }
    let scheduled_for = obj.get("scheduled_for");
    if let Some(v) = scheduled_for {
        if !v.is_null() && !v.is_string() {
            return Err(corrupt("stored run.scheduled_for invalid"));
        }
    }
    Ok(RunRecord {
        contract: CONTRACT.to_string(),
        run_id: as_string(obj.get("run_id").unwrap_or(&Value::Null), "run.run_id")?,
        task_id: as_string(obj.get("task_id").unwrap_or(&Value::Null), "run.task_id")?,
        trigger: trigger.to_string(),
        scheduled_for: match scheduled_for {
            Some(Value::String(s)) => Some(s.clone()),
            _ => None,
        },
        status: status.to_string(),
        created_at: as_string(obj.get("created_at").unwrap_or(&Value::Null), "run.created_at")?,
        started_at: as_nullable_string(obj.get("started_at"), "run.started_at")?,
        finished_at: as_nullable_string(obj.get("finished_at"), "run.finished_at")?,
        destination_snapshot: match obj.get("destination_snapshot") {
            Some(v) if v.is_object() => Some(v.clone()),
            _ => None,
        },
        result: parse_run_result(obj.get("result").unwrap_or(&Value::Null))?,
        error: parse_run_error(obj.get("error").unwrap_or(&Value::Null))?,
    })
}

pub fn parse_stored_pending_event(raw: &Value) -> Result<PendingEventMark> {
    let obj = raw
        .as_object()
        .ok_or_else(|| corrupt("stored pending event is not an object"))?;
    let event = as_string(obj.get("event").unwrap_or(&Value::Null), "pending_event.event")?;
    if !HOOK_EVENT_NAMES.contains(&event.as_str()) {
        return Err(corrupt(format!(
            "stored pending event '{}' is not a hook event",
            event
        )));
    }
    let received_at = as_string(
        obj.get("received_at").unwrap_or(&Value::Null),
        "pending_event.received_at",
    )?;
    if parse_ms(&received_at).is_none() {
        return Err(corrupt("stored pending event.received_at is not a timestamp"));
    }
    let data = obj.get("data").unwrap_or(&Value::Null);
    if !data.is_object() {
        return Err(corrupt("stored pending event.data is not an object"));
    }
    Ok(PendingEventMark {
        event,
        received_at,
        data: data.clone(),
    })
}

pub fn parse_stored_driver(raw: &Value) -> Result<DriverRecord> {
    let obj = raw
        .as_object()
        .ok_or_else(|| corrupt("stored driver is not an object"))?;
    let kind = obj.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    if kind != "watch" && kind != "os-scheduler" {
        return Err(corrupt("stored driver.kind invalid"));
    }
    let pid = obj.get("pid");
    if let Some(v) = pid {
        let ok = v.is_null()
            || v.as_f64()
                .map(|f| f.fract() == 0.0)
                .unwrap_or(false);
        if !ok {
            return Err(corrupt("stored driver.pid invalid"));
        }
    }
    let nullable = |key: &str, field: &str| -> Result<Option<String>> {
        match obj.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_str()
                .map(|s| Some(s.to_string()))
                .ok_or_else(|| corrupt(format!("stored driver.{} invalid", field))),
        }
    };
    Ok(DriverRecord {
        contract: CONTRACT.to_string(),
        driver_id: as_string(obj.get("driver_id").unwrap_or(&Value::Null), "driver.driver_id")?,
        kind: kind.to_string(),
        status: as_string(obj.get("status").unwrap_or(&Value::Null), "driver.status")?,
        detail: as_string(obj.get("detail").unwrap_or(&Value::Null), "driver.detail")?,
        pid: pid.and_then(|v| v.as_f64()).map(|f| f as i64),
        platform: nullable("platform", "platform")?,
        entry: nullable("entry", "entry")?,
        installed_at: nullable("installed_at", "installed_at")?,
        updated_at: as_string(obj.get("updated_at").unwrap_or(&Value::Null), "driver.updated_at")?,
    })
}

// ---------------------------------------------------------------------------
// Schedule occurrence math (deterministic; `now` injected)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct ZonedParts {
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    weekday: i64,
}

fn zoned_parts(ms: i64, tz: Tz) -> ZonedParts {
    let naive = DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.naive_utc())
        .unwrap_or_else(|| DateTime::from_timestamp(0, 0).map(|d| d.naive_utc()).unwrap_or_default());
    let local = tz.from_utc_datetime(&naive);
    ZonedParts {
        year: local.year(),
        month: local.month(),
        day: local.day(),
        hour: local.hour(),
        minute: local.minute(),
        weekday: local.weekday().num_days_from_sunday() as i64,
    }
}

/// Milliseconds the zone's wall clock is ahead of UTC at instant `ms`.
fn zone_offset_ms(ms: i64, tz: Tz) -> i64 {
    let p = zoned_parts(ms, tz);
    let as_utc = utc_ms(p.year, p.month, p.day, p.hour, p.minute);
    // Second precision is enough: offsets are whole minutes.
    as_utc - ms.div_euclid(60_000) * 60_000
}

/// Convert a wall-clock time in `tz` to a UTC epoch-ms instant.
/// Two-pass offset resolution handles DST transitions; ambiguous times
/// resolve to the first occurrence (documented, deterministic).
pub fn zoned_local_to_utc(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    tz: Tz,
) -> i64 {
    let guess = utc_ms(year, month, day, hour, minute);
    let utc1 = guess - zone_offset_ms(guess, tz);
    guess - zone_offset_ms(utc1, tz)
}

/// Owed-occurrence window: `[enabled_at, horizon]` where horizon is
/// `min(now, disabled_at)`.
pub fn owed_window_ms(task: &TaskRecord, now_ms: i64) -> (i64, i64) {
    let start_ms = parse_ms(&task.enabled_at).unwrap_or(i64::MIN);
    let disabled_ms = task.disabled_at.as_deref().and_then(parse_ms);
    let end_ms = match disabled_ms {
        None => now_ms,
        Some(d) => now_ms.min(d),
    };
    (start_ms, end_ms)
}

struct PastInstants {
    instants: Vec<i64>,
    total: i64,
    truncated: bool,
}

fn collect_past_instants(task: &TaskRecord, start_ms: i64, end_ms: i64, limit: usize) -> PastInstants {
    match &task.schedule {
        Schedule::Interval { every_ms } => {
            let every = *every_ms;
            let anchor = parse_ms(&task.schedule_anchor_at).unwrap_or(0);
            let mut k = ((start_ms - anchor) as f64 / every as f64).ceil() as i64;
            if k < 1 {
                k = 1;
            }
            while anchor + k * every < start_ms {
                k += 1;
            }
            let last_k = (end_ms - anchor).div_euclid(every);
            let total = (last_k - k + 1).max(0);
            let truncated = total > limit as i64;
            let take = if truncated { limit as i64 } else { total };
            let k_start = last_k - take + 1;
            let mut instants = Vec::with_capacity(take.max(0) as usize);
            for i in k_start..=last_k {
                instants.push(anchor + i * every);
            }
            PastInstants {
                instants,
                total,
                truncated,
            }
        }
        Schedule::Once { run_at } => {
            let at = parse_ms(run_at).unwrap_or(i64::MIN);
            if at < start_ms || at > end_ms {
                return PastInstants {
                    instants: vec![],
                    total: 0,
                    truncated: false,
                };
            }
            PastInstants {
                instants: vec![at],
                total: 1,
                truncated: false,
            }
        }
        Schedule::FixedTime {
            time_of_day,
            weekdays,
            ..
        } => {
            let tz = schedule_zone(&task.schedule);
            let (hour, minute) = parse_time_of_day(time_of_day);
            let start_parts = zoned_parts(start_ms, tz);
            let end_parts = zoned_parts(end_ms, tz);
            let start_day = utc_ms(start_parts.year, start_parts.month, start_parts.day, 0, 0);
            let end_day = utc_ms(end_parts.year, end_parts.month, end_parts.day, 0, 0);
            let day_count = (end_day - start_day).div_euclid(86_400_000);
            let capped_days = day_count.min(MAX_FIXED_TIME_DAYS_BACK);
            let mut found: Vec<i64> = Vec::new();
            for d in (0..=capped_days).rev() {
                let day_ms = end_day - d * 86_400_000;
                let day = DateTime::from_timestamp_millis(day_ms)
                    .map(|dt| dt.date_naive())
                    .unwrap_or_else(|| NaiveDate::from_ymd_opt(1970, 1, 1).unwrap());
                let instant = zoned_local_to_utc(
                    day.year(),
                    day.month(),
                    day.day(),
                    hour,
                    minute,
                    tz,
                );
                if instant < start_ms || instant > end_ms {
                    continue;
                }
                if let Some(wd) = weekdays {
                    let wd_now = zoned_parts(instant, tz).weekday;
                    if !wd.contains(&wd_now) {
                        continue;
                    }
                }
                found.push(instant);
            }
            found.sort_unstable();
            let truncated = found.len() > limit;
            let instants = if truncated {
                found[found.len() - limit..].to_vec()
            } else {
                found.clone()
            };
            PastInstants {
                instants,
                total: found.len() as i64,
                truncated,
            }
        }
        Schedule::Event { .. } => PastInstants {
            instants: vec![],
            total: 0,
            truncated: false,
        },
    }
}

/// Occurrence instants (epoch ms, ascending) in the owed window up to
/// `nowMs - MISSED_GRACE_MS`, capped at `limit` — the MOST RECENT
/// `limit` occurrences.
fn owed_past_occurrences(
    task: &TaskRecord,
    now_ms: i64,
    limit: usize,
) -> PastInstants {
    let grace_cutoff = now_ms - MISSED_GRACE_MS;
    let (start_ms, end_ms) = owed_window_ms(task, now_ms);
    let effective_end = end_ms.min(grace_cutoff);
    if effective_end < start_ms {
        return PastInstants {
            instants: vec![],
            total: 0,
            truncated: false,
        };
    }
    collect_past_instants(task, start_ms, effective_end, limit)
}

/// Instants (epoch ms) that already have a run record.
pub fn resolved_occurrence_keys<'a>(
    runs: impl Iterator<Item = &'a RunRecord>,
    task_id: &str,
) -> HashSet<String> {
    let mut keys = HashSet::new();
    for run in runs {
        if run.task_id == task_id {
            if let Some(sf) = &run.scheduled_for {
                keys.insert(sf.clone());
            }
        }
    }
    keys
}

/// Derived missed occurrences for a task at `now_ms`.
pub struct DerivedMissed {
    pub missed: Vec<DerivedMissedRun>,
    pub unresolved_total: i64,
    pub truncated: bool,
}

pub fn derive_missed(
    task: &TaskRecord,
    runs: &[RunRecord],
    now_ms: i64,
    limit: usize,
) -> DerivedMissed {
    let scan = owed_past_occurrences(task, now_ms, MISSED_SCAN_LIMIT);
    let resolved = resolved_occurrence_keys(runs.iter(), &task.task_id);
    let mut unresolved: Vec<i64> = Vec::new();
    for ms in &scan.instants {
        if !resolved.contains(&iso(*ms)) {
            unresolved.push(*ms);
        }
    }
    let (start_ms, end_ms) = owed_window_ms(task, now_ms);
    let horizon = end_ms.min(now_ms - MISSED_GRACE_MS);
    let mut resolved_owed: i64 = 0;
    for run in runs {
        if run.task_id != task.task_id {
            continue;
        }
        if let Some(sf) = &run.scheduled_for {
            if let Some(ms) = parse_ms(sf) {
                if ms >= start_ms && ms <= horizon {
                    resolved_owed += 1;
                }
            }
        }
    }
    let unresolved_total = (scan.total - resolved_owed).max(0);
    let take_from = unresolved.len().saturating_sub(limit);
    let missed: Vec<DerivedMissedRun> = unresolved[take_from..]
        .iter()
        .map(|ms| DerivedMissedRun {
            contract: CONTRACT.to_string(),
            run_id: None,
            task_id: task.task_id.clone(),
            trigger: "schedule".to_string(),
            scheduled_for: iso(*ms),
            status: "missed".to_string(),
            derived: true,
            created_at: None,
            started_at: None,
            finished_at: None,
            destination_snapshot: None,
            result: None,
            error: RunError {
                code: "missed".to_string(),
                message: "scheduled occurrence passed with no run record (driver absent or herdr unreachable); never reported as executed".to_string(),
            },
        })
        .collect();
    let truncated = unresolved_total > missed.len() as i64 || scan.truncated;
    DerivedMissed {
        missed,
        unresolved_total,
        truncated,
    }
}

/// Next future occurrence (epoch ms) strictly after `after_ms`, or null.
pub fn next_occurrence_after(task: &TaskRecord, after_ms: i64) -> Option<i64> {
    match &task.schedule {
        Schedule::Interval { every_ms } => {
            let every = *every_ms;
            let anchor = parse_ms(&task.schedule_anchor_at).unwrap_or(0);
            let k = ((after_ms - anchor) as f64 / every as f64).floor() as i64 + 1;
            let k = k.max(1);
            Some(anchor + k * every)
        }
        Schedule::Once { run_at } => {
            let at = parse_ms(run_at)?;
            if at <= after_ms {
                return None;
            }
            if at < parse_ms(&task.enabled_at).unwrap_or(i64::MIN) {
                return None;
            }
            Some(at)
        }
        Schedule::FixedTime {
            time_of_day,
            weekdays,
            ..
        } => {
            let tz = schedule_zone(&task.schedule);
            let (hour, minute) = parse_time_of_day(time_of_day);
            let after_parts = zoned_parts(after_ms, tz);
            let start_day = utc_ms(after_parts.year, after_parts.month, after_parts.day, 0, 0);
            let enabled_ms = parse_ms(&task.enabled_at).unwrap_or(i64::MIN);
            for d in 0..=8 {
                let day_ms = start_day + d * 86_400_000;
                let day = DateTime::from_timestamp_millis(day_ms)
                    .map(|dt| dt.date_naive())
                    .unwrap_or_else(|| NaiveDate::from_ymd_opt(1970, 1, 1).unwrap());
                let instant = zoned_local_to_utc(
                    day.year(),
                    day.month(),
                    day.day(),
                    hour,
                    minute,
                    tz,
                );
                if instant <= after_ms {
                    continue;
                }
                if instant < enabled_ms {
                    continue;
                }
                if let Some(wd) = weekdays {
                    let wd_now = zoned_parts(instant, tz).weekday;
                    if !wd.contains(&wd_now) {
                        continue;
                    }
                }
                return Some(instant);
            }
            None
        }
        Schedule::Event { .. } => None,
    }
}

/// `fire <task-id> --scheduled-for <ts>` validation (#145).
pub fn is_occurrence_instant(task: &TaskRecord, ms: i64) -> bool {
    match &task.schedule {
        Schedule::Interval { every_ms } => {
            let anchor = parse_ms(&task.schedule_anchor_at).unwrap_or(0);
            let every = *every_ms;
            ms > anchor && (ms - anchor) % every == 0
        }
        Schedule::Once { run_at } => ms == parse_ms(run_at).unwrap_or(i64::MIN),
        Schedule::FixedTime {
            time_of_day,
            weekdays,
            ..
        } => {
            let tz = schedule_zone(&task.schedule);
            let (hour, minute) = parse_time_of_day(time_of_day);
            let parts = zoned_parts(ms, tz);
            if parts.hour != hour || parts.minute != minute {
                return false;
            }
            if let Some(wd) = weekdays {
                if !wd.contains(&parts.weekday) {
                    return false;
                }
            }
            zoned_local_to_utc(parts.year, parts.month, parts.day, hour, minute, tz) == ms
        }
        Schedule::Event { .. } => false,
    }
}

pub struct TickPlan {
    /// Unresolved occurrence instants still inside the driver-jitter grace.
    pub fire_now: Vec<i64>,
    /// Unresolved occurrence instants at/past the grace boundary.
    pub late: Vec<i64>,
}

/// Due-occurrence scan for `tick`/`watch` (#145).
pub fn tick_plan<'a>(
    task: &TaskRecord,
    runs: impl Iterator<Item = &'a RunRecord>,
    now_ms: i64,
) -> TickPlan {
    let mut plan = TickPlan {
        fire_now: vec![],
        late: vec![],
    };
    if !task.enabled {
        return plan;
    }
    let (start_ms, end_ms) = owed_window_ms(task, now_ms);
    if end_ms < start_ms {
        return plan;
    }
    let instants = collect_past_instants(task, start_ms, end_ms, MISSED_SCAN_LIMIT);
    let resolved = resolved_occurrence_keys(runs, &task.task_id);
    let late_cutoff = now_ms - MISSED_GRACE_MS;
    for ms in instants.instants {
        if resolved.contains(&iso(ms)) {
            continue;
        }
        if ms <= late_cutoff {
            plan.late.push(ms);
        } else {
            plan.fire_now.push(ms);
        }
    }
    plan
}

fn pid_alive(pid: i64) -> bool {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as libc::pid_t, 0) == 0
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Derive the honest `driver.state` for task views from persisted records.
pub fn resolve_driver_state(drivers: &[DriverRecord]) -> (String, String) {
    resolve_driver_state_with(drivers, pid_alive)
}

pub fn resolve_driver_state_with(
    drivers: &[DriverRecord],
    alive: impl Fn(i64) -> bool,
) -> (String, String) {
    let mut watch_live: Option<&DriverRecord> = None;
    let mut watch_dead: Option<&DriverRecord> = None;
    let mut os_installed: Option<&DriverRecord> = None;
    let mut os_error: Option<&DriverRecord> = None;
    let mut os_stale: Option<&DriverRecord> = None;
    for driver in drivers {
        if driver.kind == "watch" {
            if driver.status == "active"
                && driver.pid.is_some()
                && alive(driver.pid.unwrap_or(0))
            {
                watch_live = Some(driver);
            } else {
                watch_dead = Some(driver);
            }
        } else if driver.kind == "os-scheduler" {
            if driver.status == "installed" {
                os_installed = Some(driver);
            } else if driver.status == "error" {
                os_error = Some(driver);
            } else {
                os_stale = Some(driver);
            }
        }
    }
    if let Some(w) = watch_live {
        return (
            "watch".to_string(),
            format!("opt-in watch process live (pid {})", w.pid.unwrap_or(0)),
        );
    }
    if let Some(o) = os_installed {
        return (
            "os-scheduler".to_string(),
            if !o.detail.is_empty() {
                o.detail.clone()
            } else {
                format!(
                    "OS scheduler entry '{}' installed",
                    o.entry.as_deref().unwrap_or("?")
                )
            },
        );
    }
    if let Some(o) = os_error {
        return ("install_failed".to_string(), o.detail.clone());
    }
    if let Some(w) = watch_dead {
        return (
            "stale".to_string(),
            format!(
                "watch record exists but pid {} is not running",
                w.pid.map(|p| p.to_string()).unwrap_or_else(|| "?".to_string())
            ),
        );
    }
    if let Some(o) = os_stale {
        return ("stale".to_string(), o.detail.clone());
    }
    (
        "none".to_string(),
        "no firing driver reporting — occurrences resolve as missed until `schedule install` or `watch` runs".to_string(),
    )
}

/// Read-side task view: stored record plus derived fields.
pub fn view_task(
    task: &TaskRecord,
    runs: &[RunRecord],
    now_ms: i64,
    driver: Option<(String, String)>,
) -> Value {
    let derived = derive_missed(task, runs, now_ms, MAX_MISSED_REPORTED);
    let next = if task.enabled {
        next_occurrence_after(task, now_ms)
    } else {
        None
    };
    let mut v = serde_json::to_value(task).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert(
            "next_run_at".to_string(),
            next.map(|n| json!(iso(n))).unwrap_or(Value::Null),
        );
        let (state, detail) = driver.unwrap_or_else(|| {
            (
                "none".to_string(),
                "no firing driver reporting".to_string(),
            )
        });
        obj.insert(
            "driver".to_string(),
            json!({ "state": state, "detail": detail }),
        );
        obj.insert("missed_total".to_string(), json!(derived.unresolved_total));
        obj.insert("missed_truncated".to_string(), json!(derived.truncated));
    }
    v
}

// Re-exported convenience for parity with the TS surface.
pub use crate::events::mark_matches_schedule;

/// weekday membership helper used by fixed_time scans.
pub fn weekday_of(ms: i64, tz: Tz) -> i64 {
    zoned_parts(ms, tz).weekday
}

/// Exposed for tests: zone offset in ms at instant.
pub fn zone_offset_ms_pub(ms: i64, tz: Tz) -> i64 {
    zone_offset_ms(ms, tz)
}

/// Exposed for tests.
pub fn is_record_value(v: &Value) -> bool {
    is_record(v)
}

/// HashMap alias kept for API parity with TS `Record`.
pub type StringMap = HashMap<String, Value>;

/// Serialize a `Value` object built from parts.
pub fn obj(entries: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    for (k, v) in entries {
        m.insert(k.to_string(), v);
    }
    Value::Object(m)
}

/// Weekday name → index (Sun=0) parity helper.
pub fn weekday_index(name: &str) -> Option<i64> {
    match name {
        "Sun" => Some(0),
        "Mon" => Some(1),
        "Tue" => Some(2),
        "Wed" => Some(3),
        "Thu" => Some(4),
        "Fri" => Some(5),
        "Sat" => Some(6),
        _ => None,
    }
}

/// chrono Weekday → JS-style index.
pub fn chrono_weekday_index(w: Weekday) -> i64 {
    w.num_days_from_sunday() as i64
}
