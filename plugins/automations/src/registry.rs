//! Registry operations for rebuildup.automations (#144–#146): task
//! CRUD, pause/resume, manual run records, run history with lazy
//! missed-run derivation, missed materialization, fire/tick/event
//! preparation, run finalization, and driver records.
//!
//! All functions take `now_ms` explicitly — the CLI supplies the wall
//! clock, tests supply a fake clock. Persistence and locking live in
//! state.rs (`update_state`); callers invoke these inside the mutation
//! callback so every write is serialized. Rust port of `src/registry.ts`.

use std::collections::HashSet;

use serde_json::Value;
use uuid::Uuid;

use crate::events::mark_matches_schedule;
use crate::model::{
    assert_once_in_future, derive_missed, is_occurrence_instant, iso,
    parse_destination, parse_ms, parse_schedule, resolve_driver_state, tick_plan, view_task,
    AutomationsError, DerivedMissedRun, DriverRecord, PendingEventMark, Result,
    RunError, RunRecord, Schedule, TaskRecord, MISSED_GRACE_MS, MAX_PENDING_EVENTS,
};
use crate::state::SessionRegistry;

pub const CONTRACT: &str = crate::model::CONTRACT;

const DEFAULT_RUN_LIMIT: usize = 100;
const MAX_RUN_LIMIT: usize = 1000;

#[derive(Debug, Default)]
pub struct CreateTaskInput {
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub schedule: Option<Value>,
    pub destination: Option<Value>,
    pub misfire: Option<String>,
    pub enabled: Option<bool>,
    pub created_by: Option<String>,
}

#[derive(Debug, Default)]
pub struct UpdateTaskInput {
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub schedule: Option<Value>,
    pub destination: Option<Value>,
    pub misfire: Option<String>,
}

fn task_not_found(task_id: &str) -> AutomationsError {
    AutomationsError::with_task("task_not_found", format!("unknown task_id '{}'", task_id), task_id)
}

pub fn get_task<'a>(registry: &'a SessionRegistry, task_id: &str) -> Result<&'a TaskRecord> {
    registry.tasks.get(task_id).ok_or_else(|| task_not_found(task_id))
}

/// Runs belonging to one task (stored records only), insertion order.
pub fn task_runs<'a>(registry: &'a SessionRegistry, task_id: &str) -> Vec<&'a RunRecord> {
    registry
        .runs
        .values()
        .filter(|run| run.task_id == task_id)
        .collect()
}

/// Idempotency key per contract §Idempotency: `task_id + scheduled_for`.
pub fn occurrence_key(task_id: &str, scheduled_for: &str) -> String {
    format!("{} {}", task_id, scheduled_for)
}

/// First stored run matching the idempotency key, if any.
pub fn find_run_by_occurrence<'a>(
    registry: &'a SessionRegistry,
    task_id: &str,
    scheduled_for: &str,
) -> Option<&'a RunRecord> {
    registry
        .runs
        .values()
        .find(|run| run.task_id == task_id && run.scheduled_for.as_deref() == Some(scheduled_for))
}

/// ALL stored runs matching the idempotency key.
pub fn find_runs_by_occurrence<'a>(
    registry: &'a SessionRegistry,
    task_id: &str,
    scheduled_for: &str,
) -> Vec<&'a RunRecord> {
    registry
        .runs
        .values()
        .filter(|run| run.task_id == task_id && run.scheduled_for.as_deref() == Some(scheduled_for))
        .collect()
}

/// Statuses that make a `task_id + scheduled_for` fire a no-op.
pub const BLOCKING_RUN_STATUSES: [&str; 4] = ["scheduled", "running", "success", "failed"];

fn existing_blocking_run<'a>(
    registry: &'a SessionRegistry,
    task_id: &str,
    scheduled_for: &str,
) -> Option<&'a RunRecord> {
    find_runs_by_occurrence(registry, task_id, scheduled_for)
        .into_iter()
        .find(|run| BLOCKING_RUN_STATUSES.contains(&run.status.as_str()))
}

pub struct RunOptions {
    pub trigger: String,
    pub scheduled_for: Option<String>,
    pub now_ms: i64,
    pub status: Option<String>,
    pub error: Option<RunError>,
}

/// Create a run record and bump task bookkeeping (`last_run_at`,
/// `run_count`). Used by `run-now`, `fire`, and `tick`.
fn create_run_record(
    registry: &mut SessionRegistry,
    task_id: &str,
    options: RunOptions,
) -> Result<RunRecord> {
    let now = iso(options.now_ms);
    let status = options.status.unwrap_or_else(|| "scheduled".to_string());
    let run = {
        let task = registry.tasks.get(task_id).ok_or_else(|| task_not_found(task_id))?;
        let destination_snapshot = serde_json::to_value(&task.destination).ok();
        RunRecord {
            contract: CONTRACT.to_string(),
            run_id: format!("run_{}", Uuid::new_v4()),
            task_id: task_id.to_string(),
            trigger: options.trigger.clone(),
            scheduled_for: options.scheduled_for.clone(),
            status: status.clone(),
            created_at: now.clone(),
            started_at: if status == "scheduled" {
                None
            } else {
                Some(now.clone())
            },
            finished_at: if matches!(
                status.as_str(),
                "success" | "failed" | "skipped" | "missed" | "cancelled"
            ) {
                Some(now.clone())
            } else {
                None
            },
            destination_snapshot,
            result: None,
            error: options.error.clone(),
        }
    };
    registry.runs.insert(run.run_id.clone(), run.clone());
    if let Some(task) = registry.tasks.get_mut(task_id) {
        task.last_run_at = Some(now.clone());
        task.run_count += 1;
        task.updated_at = now;
    }
    Ok(run)
}

/// Advance the interval grid anchor to a fired occurrence.
pub fn advance_interval_anchor(registry: &mut SessionRegistry, task_id: &str, fired_ms: i64) {
    let fired_iso = iso(fired_ms);
    if let Some(task) = registry.tasks.get_mut(task_id) {
        if task.schedule_is_interval() && fired_iso > task.schedule_anchor_at {
            task.schedule_anchor_at = fired_iso;
        }
    }
}

fn require_non_empty(value: Option<&str>, field: &str) -> Result<String> {
    match value {
        Some(s) if !s.trim().is_empty() => Ok(s.to_string()),
        _ => Err(AutomationsError::new(
            "invalid_task",
            format!("{} must be a non-empty string", field),
        )),
    }
}

pub fn create_task(
    registry: &mut SessionRegistry,
    input: CreateTaskInput,
    now_ms: i64,
) -> Result<TaskRecord> {
    let schedule = parse_schedule(input.schedule.as_ref().unwrap_or(&Value::Null))?;
    assert_once_in_future(&schedule, now_ms)?;
    let destination = parse_destination(input.destination.as_ref().unwrap_or(&Value::Null))?;
    let enabled = input.enabled.unwrap_or(true);
    let now = iso(now_ms);
    let task = TaskRecord {
        contract: CONTRACT.to_string(),
        task_id: format!("task_{}", Uuid::new_v4()),
        name: require_non_empty(input.name.as_deref(), "name")?,
        prompt: require_non_empty(input.prompt.as_deref(), "prompt")?,
        schedule,
        enabled,
        misfire: input.misfire.unwrap_or_else(|| "skip".to_string()),
        destination,
        created_by: input.created_by.unwrap_or_else(|| "cli".to_string()),
        created_at: now.clone(),
        updated_at: now.clone(),
        enabled_at: now.clone(),
        disabled_at: if enabled { None } else { Some(now.clone()) },
        schedule_anchor_at: now,
        last_run_at: None,
        run_count: 0,
    };
    registry.tasks.insert(task.task_id.clone(), task.clone());
    Ok(task)
}

pub struct ListTasksOptions {
    pub enabled: Option<bool>,
    pub now_ms: i64,
}

pub fn list_task_views(registry: &SessionRegistry, options: &ListTasksOptions) -> Vec<Value> {
    let runs: Vec<RunRecord> = registry.runs.values().cloned().collect();
    let drivers: Vec<DriverRecord> = registry.drivers.values().cloned().collect();
    let (dstate, ddetail) = resolve_driver_state(&drivers);
    let driver = Some((dstate, ddetail));
    let mut tasks: Vec<&TaskRecord> = registry
        .tasks
        .values()
        .filter(|t| options.enabled.map(|e| t.enabled == e).unwrap_or(true))
        .collect();
    tasks.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    tasks
        .iter()
        .map(|t| view_task(t, &runs, options.now_ms, driver.clone()))
        .collect()
}

pub fn task_view(registry: &SessionRegistry, task_id: &str, now_ms: i64) -> Result<Value> {
    let task = get_task(registry, task_id)?;
    let runs: Vec<RunRecord> = registry.runs.values().cloned().collect();
    let drivers: Vec<DriverRecord> = registry.drivers.values().cloned().collect();
    let (dstate, ddetail) = resolve_driver_state(&drivers);
    Ok(view_task(task, &runs, now_ms, Some((dstate, ddetail))))
}

pub fn update_task(
    registry: &mut SessionRegistry,
    task_id: &str,
    input: UpdateTaskInput,
    now_ms: i64,
) -> Result<TaskRecord> {
    let now = iso(now_ms);
    // Pre-validate everything before mutating (TS mutates the stored
    // record in place; a mid-update throw leaves partial state there
    // too, but our callers run inside update_state which discards on
    // error — keep the same visible semantics by validating first).
    let parsed_name = match &input.name {
        Some(n) => Some(require_non_empty(Some(n.as_str()), "name")?),
        None => None,
    };
    let parsed_prompt = match &input.prompt {
        Some(p) => Some(require_non_empty(Some(p.as_str()), "prompt")?),
        None => None,
    };
    let parsed_schedule = match &input.schedule {
        Some(s) => {
            let sch = parse_schedule(s)?;
            assert_once_in_future(&sch, now_ms)?;
            Some(sch)
        }
        None => None,
    };
    let parsed_destination = match &input.destination {
        Some(d) => Some(parse_destination(d)?),
        None => None,
    };
    let parsed_misfire = match &input.misfire {
        Some(m) => {
            if m != "skip" && m != "run_once" {
                return Err(AutomationsError::new(
                    "invalid_task",
                    "misfire must be 'skip' or 'run_once'",
                ));
            }
            Some(m.clone())
        }
        None => None,
    };
    let task = registry.tasks.get_mut(task_id).ok_or_else(|| task_not_found(task_id))?;
    let mut schedule_changed = false;
    if let Some(n) = parsed_name {
        task.name = n;
    }
    if let Some(p) = parsed_prompt {
        task.prompt = p;
    }
    if let Some(s) = parsed_schedule {
        task.schedule = s;
        schedule_changed = true;
    }
    if let Some(d) = parsed_destination {
        task.destination = d;
    }
    if let Some(m) = parsed_misfire {
        task.misfire = m;
    }
    if schedule_changed {
        task.schedule_anchor_at = now.clone();
    }
    task.updated_at = now;
    Ok(task.clone())
}

pub fn set_task_enabled(
    registry: &mut SessionRegistry,
    task_id: &str,
    enabled: bool,
    now_ms: i64,
) -> Result<TaskRecord> {
    let now = iso(now_ms);
    {
        let task = registry.tasks.get_mut(task_id).ok_or_else(|| task_not_found(task_id))?;
        if task.enabled == enabled {
            task.updated_at = now;
            return Ok(task.clone());
        }
    }
    if !enabled {
        // Pause flushes THIS task's owed missed occurrences BEFORE the
        // owed window closes at disabled_at.
        materialize_missed(registry, Some(task_id), now_ms, None)?;
    }
    let task = registry.tasks.get_mut(task_id).unwrap();
    task.enabled = enabled;
    task.updated_at = now.clone();
    if enabled {
        task.enabled_at = now;
        task.disabled_at = None;
    } else {
        task.disabled_at = Some(now);
    }
    Ok(task.clone())
}

/// Delete a task and all of its run records.
pub fn delete_task(
    registry: &mut SessionRegistry,
    task_id: &str,
) -> Result<(String, usize)> {
    get_task(registry, task_id)?;
    let mut runs_removed = 0usize;
    let ids: Vec<String> = registry
        .runs
        .iter()
        .filter(|(_, r)| r.task_id == task_id)
        .map(|(id, _)| id.clone())
        .collect();
    for id in ids {
        registry.runs.shift_remove(&id);
        runs_removed += 1;
    }
    registry.tasks.shift_remove(task_id);
    Ok((task_id.to_string(), runs_removed))
}

/// `run-now`: record an explicit manual run (`trigger:"manual"`,
/// `scheduled_for:null`, status `scheduled`).
pub fn run_now(registry: &mut SessionRegistry, task_id: &str, now_ms: i64) -> Result<RunRecord> {
    get_task(registry, task_id)?;
    create_run_record(
        registry,
        task_id,
        RunOptions {
            trigger: "manual".to_string(),
            scheduled_for: None,
            now_ms,
            status: Some("scheduled".to_string()),
            error: None,
        },
    )
}

pub struct ListRunsOptions<'a> {
    pub task_id: Option<&'a str>,
    pub status: Option<&'a str>,
    /// Include lazily-derived missed occurrences (default true).
    pub include_missed: bool,
    pub limit: Option<usize>,
    pub now_ms: i64,
}

/// A run-history entry: stored record or lazily-derived missed.
pub enum RunView {
    Stored(RunRecord),
    Derived(DerivedMissedRun),
}

impl RunView {
    pub fn effective_ms(&self) -> i64 {
        match self {
            RunView::Stored(r) => r
                .scheduled_for
                .as_deref()
                .or(Some(r.created_at.as_str()))
                .and_then(parse_ms)
                .unwrap_or(i64::MIN),
            RunView::Derived(d) => parse_ms(&d.scheduled_for).unwrap_or(i64::MIN),
        }
    }
    pub fn to_json(&self) -> Value {
        match self {
            RunView::Stored(r) => serde_json::to_value(r).unwrap_or(Value::Null),
            RunView::Derived(d) => serde_json::to_value(d).unwrap_or(Value::Null),
        }
    }
}

/// Run history, newest first by effective instant.
pub fn list_runs(registry: &SessionRegistry, options: &ListRunsOptions) -> Vec<RunView> {
    let limit = options
        .limit
        .unwrap_or(DEFAULT_RUN_LIMIT)
        .clamp(1, MAX_RUN_LIMIT);
    let all_runs: Vec<RunRecord> = registry.runs.values().cloned().collect();
    let mut views: Vec<RunView> = all_runs
        .iter()
        .filter(|run| options.task_id.map(|t| run.task_id == t).unwrap_or(true))
        .filter(|run| {
            options
                .status
                .map(|s| run.status == s)
                .unwrap_or(true)
        })
        .cloned()
        .map(RunView::Stored)
        .collect();
    if options.include_missed {
        let task_ids: Vec<String> = match options.task_id {
            Some(t) => vec![t.to_string()],
            None => registry.tasks.keys().cloned().collect(),
        };
        for task_id in task_ids {
            let Some(task) = registry.tasks.get(&task_id) else {
                continue;
            };
            if let Some(s) = options.status {
                if s != "missed" {
                    continue;
                }
            }
            let derived = derive_missed(task, &all_runs, options.now_ms, crate::model::MAX_MISSED_REPORTED);
            for m in derived.missed {
                views.push(RunView::Derived(m));
            }
        }
    }
    views.sort_by(|a, b| b.effective_ms().cmp(&a.effective_ms()));
    views.truncate(limit);
    views
}

/// `reconcile`: materialize derived missed occurrences into real
/// `missed` run records (idempotent). Returns the number written.
pub fn materialize_missed(
    registry: &mut SessionRegistry,
    task_id: Option<&str>,
    now_ms: i64,
    except: Option<&HashSet<String>>,
) -> Result<usize> {
    let now = iso(now_ms);
    let stored: Vec<RunRecord> = registry.runs.values().cloned().collect();
    let mut written = 0usize;
    let task_ids: Vec<String> = match task_id {
        Some(t) => vec![t.to_string()],
        None => registry.tasks.keys().cloned().collect(),
    };
    for tid in task_ids {
        let Some(task) = registry.tasks.get(&tid).cloned() else {
            if task_id.is_some() {
                return Err(task_not_found(&tid));
            }
            continue;
        };
        let derived = derive_missed(&task, &stored, now_ms, usize::MAX);
        for entry in derived.missed {
            if let Some(ex) = except {
                if ex.contains(&entry.scheduled_for) {
                    continue;
                }
            }
            if find_run_by_occurrence(registry, &tid, &entry.scheduled_for).is_some() {
                continue;
            }
            let run = RunRecord {
                contract: CONTRACT.to_string(),
                run_id: format!("run_{}", Uuid::new_v4()),
                task_id: tid.clone(),
                trigger: "schedule".to_string(),
                scheduled_for: Some(entry.scheduled_for.clone()),
                status: "missed".to_string(),
                created_at: now.clone(),
                started_at: None,
                finished_at: Some(now.clone()),
                destination_snapshot: serde_json::to_value(&task.destination).ok(),
                result: None,
                error: Some(entry.error.clone()),
            };
            registry.runs.insert(run.run_id.clone(), run);
            written += 1;
        }
    }
    Ok(written)
}

// ---------------------------------------------------------------------------
// Fire / tick run execution (#145)
// ---------------------------------------------------------------------------

pub struct FirePrep {
    pub action: &'static str, // "execute" | "existing"
    pub run: RunRecord,
    pub late: bool,
}

/// `fire <task-id> --scheduled-for <ts>` preparation — runs inside
/// `update_state`.
pub fn prepare_fire(
    registry: &mut SessionRegistry,
    task_id: &str,
    scheduled_for_iso: &str,
    now_ms: i64,
) -> Result<FirePrep> {
    get_task(registry, task_id)?;
    let Some(ms) = parse_ms(scheduled_for_iso) else {
        return Err(AutomationsError::with_task(
            "invalid_occurrence",
            format!(
                "--scheduled-for '{}' is not a valid ISO 8601 timestamp",
                scheduled_for_iso
            ),
            task_id,
        ));
    };
    let scheduled_for = iso(ms);
    // Idempotency BEFORE schedule re-validation.
    if let Some(blocking) = existing_blocking_run(registry, task_id, &scheduled_for) {
        return Ok(FirePrep {
            action: "existing",
            run: blocking.clone(),
            late: false,
        });
    }
    for run in find_runs_by_occurrence(registry, task_id, &scheduled_for) {
        if run.status == "skipped" {
            return Ok(FirePrep {
                action: "existing",
                run: run.clone(),
                late: false,
            });
        }
    }

    let task = registry.tasks.get(task_id).unwrap().clone();
    if !is_occurrence_instant(&task, ms) {
        return Err(AutomationsError::with_task(
            "invalid_occurrence",
            format!(
                "instant {} is not an occurrence of task '{}'s schedule",
                iso(ms),
                task_id
            ),
            task_id,
        ));
    }
    if ms > now_ms {
        return Err(AutomationsError::with_task(
            "invalid_occurrence",
            format!(
                "occurrence {} is in the future — nothing to fire yet",
                iso(ms)
            ),
            task_id,
        ));
    }
    let enabled_ms = parse_ms(&task.enabled_at).unwrap_or(i64::MIN);
    let disabled_ms = task.disabled_at.as_deref().and_then(parse_ms);
    if ms < enabled_ms || disabled_ms.map(|d| ms > d).unwrap_or(false) {
        return Err(AutomationsError::with_task(
            "invalid_occurrence",
            format!(
                "occurrence {} is outside the task's enabled window",
                iso(ms)
            ),
            task_id,
        ));
    }
    let late = now_ms - ms > MISSED_GRACE_MS;
    if late && task.misfire == "skip" {
        let run = create_run_record(
            registry,
            task_id,
            RunOptions {
                trigger: "schedule".to_string(),
                scheduled_for: Some(scheduled_for.clone()),
                now_ms,
                status: Some("skipped".to_string()),
                error: Some(RunError {
                    code: "misfire_skip".to_string(),
                    message: format!(
                        "occurrence {} fired {}s late; misfire policy 'skip' declines late runs",
                        scheduled_for,
                        ((now_ms - ms) as f64 / 1000.0).round() as i64
                    ),
                }),
            },
        )?;
        return Ok(FirePrep {
            action: "existing",
            run,
            late,
        });
    }

    // Anchor invariant: materialize unresolved past-grace occurrences
    // FIRST, excepting the key about to fire.
    let mut except = HashSet::new();
    except.insert(scheduled_for.clone());
    materialize_missed(registry, Some(task_id), now_ms, Some(&except))?;
    let run = match create_occurrence_run(registry, task_id, ms, now_ms)? {
        Some(r) => r,
        None => {
            if let Some(again) = existing_blocking_run(registry, task_id, &scheduled_for) {
                return Ok(FirePrep {
                    action: "existing",
                    run: again.clone(),
                    late,
                });
            }
            return Err(AutomationsError::with_task(
                "error",
                "failed to create run record",
                task_id,
            ));
        }
    };
    Ok(FirePrep {
        action: "execute",
        run,
        late,
    })
}

/// Create a `running` scheduled run for a computed occurrence.
/// Idempotent: `None` when a blocking run already exists.
pub fn create_occurrence_run(
    registry: &mut SessionRegistry,
    task_id: &str,
    occurrence_ms: i64,
    now_ms: i64,
) -> Result<Option<RunRecord>> {
    let scheduled_for = iso(occurrence_ms);
    if existing_blocking_run(registry, task_id, &scheduled_for).is_some() {
        return Ok(None);
    }
    let run = create_run_record(
        registry,
        task_id,
        RunOptions {
            trigger: "schedule".to_string(),
            scheduled_for: Some(scheduled_for),
            now_ms,
            status: Some("running".to_string()),
            error: None,
        },
    )?;
    advance_interval_anchor(registry, task_id, occurrence_ms);
    Ok(Some(run))
}

pub struct TickPrep {
    /// Run records created `running` — the caller delivers each.
    pub pending: Vec<RunRecord>,
    /// Occurrences materialized as `missed` this tick.
    pub missed_materialized: usize,
    /// Tasks scanned.
    pub tasks_scanned: usize,
}

/// `tick` preparation — runs inside `update_state`.
pub fn prepare_tick(registry: &mut SessionRegistry, now_ms: i64) -> Result<TickPrep> {
    let runs: Vec<RunRecord> = registry.runs.values().cloned().collect();
    let mut prep = TickPrep {
        pending: vec![],
        missed_materialized: 0,
        tasks_scanned: 0,
    };
    let task_ids: Vec<String> = registry.tasks.keys().cloned().collect();
    for tid in task_ids {
        let Some(task) = registry.tasks.get(&tid).cloned() else {
            continue;
        };
        if !task.enabled {
            continue;
        }
        prep.tasks_scanned += 1;
        let plan = tick_plan(&task, runs.iter(), now_ms);
        if plan.late.is_empty() && plan.fire_now.is_empty() {
            continue;
        }
        let catch_up = if task.misfire == "run_once" && !plan.late.is_empty() {
            Some(*plan.late.last().unwrap())
        } else {
            None
        };
        let mut except = HashSet::new();
        if let Some(c) = catch_up {
            except.insert(iso(c));
        }
        prep.missed_materialized += materialize_missed(
            registry,
            Some(&tid),
            now_ms,
            if catch_up.is_some() { Some(&except) } else { None },
        )?;
        if let Some(c) = catch_up {
            if let Some(run) = create_occurrence_run(registry, &tid, c, now_ms)? {
                prep.pending.push(run);
            }
        }
        for ms in plan.fire_now {
            if let Some(run) = create_occurrence_run(registry, &tid, ms, now_ms)? {
                prep.pending.push(run);
            }
        }
    }
    Ok(prep)
}

/// Transition a `scheduled` run to `running`.
pub fn start_run(registry: &mut SessionRegistry, run_id: &str, now_ms: i64) -> Result<RunRecord> {
    let run = registry
        .runs
        .get_mut(run_id)
        .ok_or_else(|| AutomationsError::new("error", format!("unknown run_id '{}'", run_id)))?;
    if run.status == "scheduled" {
        run.status = "running".to_string();
        run.started_at = Some(iso(now_ms));
    }
    Ok(run.clone())
}

pub struct RunFinal {
    pub status: String,
    pub finished_at_ms: i64,
    /// `None` leaves the stored result untouched; `Some(Value::Null)`
    /// clears it (TS `undefined` vs `null` distinction).
    pub result: Option<Value>,
    /// Same semantics for `error`.
    pub error: Option<Option<RunError>>,
    pub destination_snapshot: Option<Value>,
}

/// Finalize a `running` run after delivery.
pub fn finalize_run(
    registry: &mut SessionRegistry,
    run_id: &str,
    final_: RunFinal,
) -> Result<RunRecord> {
    let task_id;
    {
        let run = registry
            .runs
            .get_mut(run_id)
            .ok_or_else(|| AutomationsError::new("error", format!("unknown run_id '{}'", run_id)))?;
        if run.status != "running" && run.status != "scheduled" {
            return Ok(run.clone());
        }
        let now = iso(final_.finished_at_ms);
        run.status = final_.status.clone();
        run.finished_at = Some(now.clone());
        if let Some(result) = &final_.result {
            run.result = if result.is_null() {
                None
            } else {
                Some(result.clone())
            };
        }
        if let Some(error) = &final_.error {
            run.error = error.clone();
        }
        if let Some(snap) = &final_.destination_snapshot {
            if !snap.is_null() {
                run.destination_snapshot = Some(snap.clone());
            }
        }
        task_id = run.task_id.clone();
    }
    if let Some(task) = registry.tasks.get_mut(&task_id) {
        task.updated_at = iso(final_.finished_at_ms);
    }
    Ok(registry.runs.get(run_id).unwrap().clone())
}

// ---------------------------------------------------------------------------
// Event-hook marks and event-trigger drain (#146)
// ---------------------------------------------------------------------------

/// Append hook-received event marks, capped at `MAX_PENDING_EVENTS`.
pub fn record_pending_events(registry: &mut SessionRegistry, marks: Vec<PendingEventMark>) {
    for mark in marks {
        registry.pending_events.push(mark);
        if registry.pending_events.len() > MAX_PENDING_EVENTS {
            registry.pending_events.remove(0);
            registry.pending_events_dropped += 1;
        }
    }
}

/// Run-status observation (#146): fold the observed status into the
/// LATEST delivered run targeting that pane.
pub fn observe_run_agent_status(
    registry: &mut SessionRegistry,
    pane_id: &str,
    agent_status: &str,
    now_ms: i64,
) -> Option<RunRecord> {
    let mut best_id: Option<String> = None;
    let mut best_ms = i64::MIN;
    for run in registry.runs.values() {
        if run.status != "running" && run.status != "success" {
            continue;
        }
        let Some(snapshot) = &run.destination_snapshot else {
            continue;
        };
        if snapshot.get("pane_id").and_then(|v| v.as_str()) != Some(pane_id) {
            continue;
        }
        let ms = run
            .finished_at
            .as_deref()
            .or(run.created_at.as_str().into())
            .and_then(parse_ms)
            .unwrap_or(i64::MIN);
        if ms > best_ms {
            best_ms = ms;
            best_id = Some(run.run_id.clone());
        }
    }
    let id = best_id?;
    let run = registry.runs.get_mut(&id)?;
    let mut result = match run.result.take() {
        Some(Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    };
    result.insert(
        "agent_status".to_string(),
        Value::String(agent_status.to_string()),
    );
    result.insert(
        "agent_status_at".to_string(),
        Value::String(iso(now_ms)),
    );
    run.result = Some(Value::Object(result));
    Some(run.clone())
}

pub struct EventTickPrep {
    /// `running` event runs the caller must deliver, then finalize.
    pub pending: Vec<RunRecord>,
    pub consumed: usize,
    pub fired: usize,
    pub suppressed: usize,
    pub deduplicated: usize,
    pub remaining: usize,
}

/// `tick` event drain (#146) — runs inside `update_state`, after
/// `prepare_tick`.
pub fn prepare_event_tick(registry: &mut SessionRegistry, now_ms: i64) -> Result<EventTickPrep> {
    let mut prep = EventTickPrep {
        pending: vec![],
        consumed: 0,
        fired: 0,
        suppressed: 0,
        deduplicated: 0,
        remaining: registry.pending_events.len(),
    };
    if registry.pending_events.is_empty() {
        return Ok(prep);
    }
    // Snapshot marks; consumed indices are removed at the end.
    let marks = registry.pending_events.clone();
    let event_tasks: Vec<TaskRecord> = registry
        .tasks
        .values()
        .filter(|t| t.enabled && matches!(t.schedule, Schedule::Event { .. }))
        .cloned()
        .collect();
    if event_tasks.is_empty() {
        return Ok(prep);
    }

    let mut consumed: HashSet<usize> = HashSet::new();

    // Per task: match marks → debounce into burst anchors → suppression
    // context (cooldown baseline, executed count) snapshotted BEFORE
    // this task's drains, exactly like the TS single-pass loop (which
    // reads `registry.runs` fresh per task — runs added by earlier
    // tasks' drains are visible, runs added by THIS task's later
    // bursts are handled via last_anchor_ms/executed_count updates).
    struct TaskWork {
        task: TaskRecord,
        anchors: Vec<i64>,
        cooldown_ms: i64,
        /// -1 = unlimited (TS `max_fires === undefined`).
        max_fires: i64,
        last_anchor_ms: i64,
        executed_count: i64,
    }
    let mut per_task: Vec<TaskWork> = Vec::new();
    for task in &event_tasks {
        let Schedule::Event {
            on,
            filter,
            debounce_ms,
            cooldown_ms,
            max_fires,
        } = &task.schedule
        else {
            continue;
        };
        let filter_map = crate::events::filter_map(&filter);
        let enabled_ms = parse_ms(&task.enabled_at).unwrap_or(i64::MIN);
        let disabled_ms = task.disabled_at.as_deref().and_then(parse_ms);
        let mut matched: Vec<(usize, i64)> = Vec::new();
        for (index, mark) in marks.iter().enumerate() {
            let ms = parse_ms(&mark.received_at).unwrap_or(i64::MIN);
            if ms < enabled_ms {
                continue;
            }
            if let Some(d) = disabled_ms {
                if ms > d {
                    continue;
                }
            }
            if !mark_matches_schedule(mark, &on, filter_map.as_ref()) {
                continue;
            }
            matched.push((index, ms));
            consumed.insert(index);
        }
        if matched.is_empty() {
            continue;
        }
        matched.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));

        // Debounce: a mark joins the open burst while it arrives within
        // `debounce_ms` of the previous matched mark.
        let debounce = debounce_ms.unwrap_or(0);
        let mut anchors: Vec<i64> = Vec::new();
        let mut previous_ms = i64::MIN;
        for (_, ms) in &matched {
            if anchors.is_empty() || ms - previous_ms > debounce {
                anchors.push(*ms);
            }
            previous_ms = *ms;
        }

        // Cooldown baseline = anchors of EXECUTED event fires.
        let mut last_anchor_ms = i64::MIN;
        let mut executed_count = 0i64;
        for run in registry.runs.values() {
            if run.task_id != task.task_id
                || run.trigger != "event"
                || run.scheduled_for.is_none()
                || !BLOCKING_RUN_STATUSES.contains(&run.status.as_str())
            {
                continue;
            }
            if let Some(ms) = run.scheduled_for.as_deref().and_then(parse_ms) {
                executed_count += 1;
                if ms > last_anchor_ms {
                    last_anchor_ms = ms;
                }
            }
        }
        let cooldown = cooldown_ms.unwrap_or(0);
        per_task.push(TaskWork {
            task: task.clone(),
            anchors,
            cooldown_ms: cooldown,
            max_fires: max_fires.unwrap_or(-1),
            last_anchor_ms,
            executed_count,
        });
    }

    for work in per_task {
        let task_id = work.task.task_id.clone();
        let mut last_anchor_ms = work.last_anchor_ms;
        let mut executed_count = work.executed_count;
        let cooldown_ms = work.cooldown_ms;
        let max_fires = work.max_fires;
        for anchor_ms in &work.anchors {
            let anchor_ms = *anchor_ms;
            let anchor_iso = iso(anchor_ms);
            if !find_runs_by_occurrence(registry, &task_id, &anchor_iso).is_empty() {
                prep.deduplicated += 1;
                continue;
            }
            let mut decline: Option<RunError> = None;
            if cooldown_ms > 0 && last_anchor_ms != i64::MIN {
                if anchor_ms - last_anchor_ms < cooldown_ms {
                    decline = Some(RunError {
                        code: "cooldown".to_string(),
                        message: format!(
                            "event burst {} is {}ms after the last fire; cooldown_ms {} declines it",
                            anchor_iso,
                            anchor_ms - last_anchor_ms,
                            cooldown_ms
                        ),
                    });
                }
            }
            if decline.is_none() && max_fires >= 0 && executed_count >= max_fires {
                decline = Some(RunError {
                    code: "max_fires".to_string(),
                    message: format!(
                        "event task '{}' reached max_fires {}; burst {} declined",
                        task_id, max_fires, anchor_iso
                    ),
                });
            }
            if let Some(err) = decline {
                create_run_record(
                    registry,
                    &task_id,
                    RunOptions {
                        trigger: "event".to_string(),
                        scheduled_for: Some(anchor_iso),
                        now_ms,
                        status: Some("skipped".to_string()),
                        error: Some(err),
                    },
                )?;
                prep.suppressed += 1;
                continue;
            }
            let run = create_run_record(
                registry,
                &task_id,
                RunOptions {
                    trigger: "event".to_string(),
                    scheduled_for: Some(anchor_iso),
                    now_ms,
                    status: Some("running".to_string()),
                    error: None,
                },
            )?;
            prep.pending.push(run);
            prep.fired += 1;
            // Later bursts in THIS drain respect the just-created fire.
            last_anchor_ms = anchor_ms;
            executed_count += 1;
        }
    }

    if !consumed.is_empty() {
        registry.pending_events = registry
            .pending_events
            .iter()
            .enumerate()
            .filter(|(i, _)| !consumed.contains(i))
            .map(|(_, m)| m.clone())
            .collect();
    }
    prep.consumed = consumed.len();
    prep.remaining = registry.pending_events.len();
    Ok(prep)
}

// ---------------------------------------------------------------------------
// Driver records (#145)
// ---------------------------------------------------------------------------

pub fn upsert_driver(registry: &mut SessionRegistry, driver: DriverRecord) {
    registry.drivers.insert(driver.driver_id.clone(), driver);
}

pub fn remove_driver(registry: &mut SessionRegistry, driver_id: &str) -> bool {
    registry.drivers.shift_remove(driver_id).is_some()
}

/// Honest driver coverage for task views.
pub fn registry_driver_state(registry: &SessionRegistry) -> (String, String) {
    let drivers: Vec<DriverRecord> = registry.drivers.values().cloned().collect();
    resolve_driver_state(&drivers)
}
