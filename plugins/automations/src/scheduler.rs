//! OS scheduler adapters for `automations schedule install|uninstall|
//! status` (#145, ADR-0022 §3) — Rust port of `src/scheduler.ts`.
//!
//! ONE scheduler entry per plugin invokes `automations tick` — never
//! per-task entries. The plugin holds no clock; the OS supplies it.
//!
//! - macOS: launchd agent, `StartInterval` 60 s.
//! - Linux: systemd --user timer, `OnUnitActiveSec=1min`,
//!   `Persistent=true` (catch-up after downtime).
//! - Windows: schtasks `/sc minute /mo 1`.
//!
//! The entry command is `[<exe>, "tick", "--socket", <abs socket path>]`
//! — resolved at install time so the entry hits the same
//! session-namespaced registry the CLI targets.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::json;

use crate::model::{AutomationsError, Result};
use crate::state::state_file_path;

pub const TICK_ENTRY_LABEL: &str = "rebuildup.automations.tick";
pub const TICK_INTERVAL_SECONDS: i64 = 60;

#[derive(Debug, Clone)]
pub struct TickCommand {
    /// Absolute executable (the plugin binary at install time).
    pub exe: String,
    /// Absolute socket path the tick targets.
    pub socket_path: String,
}

/// `[exe, "tick", "--socket", socketPath]` — the TS `tickArgv` drops the
/// bun/cli prefix; here the binary IS the entrypoint.
pub fn tick_argv(cmd: &TickCommand) -> Vec<String> {
    vec![
        "tick".to_string(),
        "--socket".to_string(),
        cmd.socket_path.clone(),
    ]
}

// --- Injectable seams ---------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CommandResult {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub type CommandRunner = fn(file: &str, args: &[String]) -> CommandResult;

pub struct SchedulerDeps {
    pub run: CommandRunner,
    pub home_dir: String,
    /// Plugin state dir — scheduler logs land here (never source tree).
    pub state_dir: String,
    pub platform: String,
}

fn path_exists(p: &Path) -> bool {
    fs::metadata(p).is_ok()
}

/// Real execFile equivalent: spawn, capture stdout/stderr, never panic.
pub fn real_command_runner(file: &str, args: &[String]) -> CommandResult {
    match Command::new(file).args(args).output() {
        Ok(out) => CommandResult {
            code: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        },
        Err(e) => CommandResult {
            code: 1,
            stdout: String::new(),
            stderr: e.to_string(),
        },
    }
}

// --- Adapter contract ---------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleStatus {
    Installed,
    Missing,
    Stale,
    Error,
}

impl ScheduleStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ScheduleStatus::Installed => "installed",
            ScheduleStatus::Missing => "missing",
            ScheduleStatus::Stale => "stale",
            ScheduleStatus::Error => "error",
        }
    }
}

#[derive(Debug)]
pub struct AdapterResult {
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug)]
pub struct StatusResult {
    pub state: ScheduleStatus,
    pub detail: String,
}

pub struct SchedulerAdapter {
    pub platform: String,
    kind: AdapterKind,
    deps: SchedulerDeps,
}

enum AdapterKind {
    Launchd,
    Systemd,
    Schtasks,
    Unsupported,
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn uid() -> u32 {
    #[cfg(unix)]
    unsafe {
        return libc::getuid();
    }
    #[cfg(not(unix))]
    501
}

impl SchedulerAdapter {
    // --- macOS launchd ---------------------------------------------------------

    fn launchd_paths(&self) -> (PathBuf, PathBuf) {
        let agents_dir = Path::new(&self.deps.home_dir)
            .join("Library")
            .join("LaunchAgents");
        let plist = agents_dir.join(format!("{}.plist", TICK_ENTRY_LABEL));
        (agents_dir, plist)
    }

    fn launchd_plist(&self, cmd: &TickCommand) -> String {
        let args: Vec<String> = std::iter::once(cmd.exe.clone())
            .chain(tick_argv(cmd))
            .map(|a| format!("    <string>{}</string>", xml_escape(&a)))
            .collect();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key><string>{}</string>\n  <key>ProgramArguments</key>\n  <array>\n{}\n  </array>\n  <key>StartInterval</key><integer>{}</integer>\n  <key>RunAtLoad</key><false/>\n  <key>StandardOutPath</key><string>{}</string>\n  <key>StandardErrorPath</key><string>{}</string>\n</dict>\n</plist>\n",
            TICK_ENTRY_LABEL,
            args.join("\n"),
            TICK_INTERVAL_SECONDS,
            xml_escape(&Path::new(&self.deps.state_dir).join("tick.out.log").to_string_lossy()),
            xml_escape(&Path::new(&self.deps.state_dir).join("tick.err.log").to_string_lossy()),
        )
    }

    fn launchd_domain(&self) -> String {
        format!("gui/{}", uid())
    }

    fn launchd_loaded(&self) -> bool {
        let domain = self.launchd_domain();
        let target = format!("{}/{}", domain, TICK_ENTRY_LABEL);
        let res = (self.deps.run)("launchctl", &["print".into(), target]);
        res.code == 0
    }

    fn install_launchd(&self, cmd: &TickCommand) -> Result<AdapterResult> {
        let (agents_dir, plist_path) = self.launchd_paths();
        fs::create_dir_all(&agents_dir).map_err(|e| {
            AutomationsError::new("error", format!("scheduler install failed: {}", e))
        })?;
        fs::create_dir_all(&self.deps.state_dir).map_err(|e| {
            AutomationsError::new("error", format!("scheduler install failed: {}", e))
        })?;
        fs::write(&plist_path, self.launchd_plist(cmd)).map_err(|e| {
            AutomationsError::new("error", format!("scheduler install failed: {}", e))
        })?;
        let domain = self.launchd_domain();
        let plist = plist_path.to_string_lossy().into_owned();
        // Modern bootstrap first; `launchctl load` is the legacy fallback.
        let mut res = (self.deps.run)(
            "launchctl",
            &["bootstrap".into(), domain.clone(), plist.clone()],
        );
        if res.code != 0 {
            res = (self.deps.run)("launchctl", &["load".into(), "-w".into(), plist]);
        }
        if res.code != 0 {
            let detail = if !res.stderr.is_empty() { &res.stderr } else { &res.stdout };
            return Ok(AdapterResult {
                ok: false,
                detail: format!(
                    "launchctl failed (code {}): {}",
                    res.code,
                    detail.trim().chars().take(300).collect::<String>()
                ),
            });
        }
        Ok(AdapterResult {
            ok: true,
            detail: format!(
                "launchd agent '{}' installed ({})",
                TICK_ENTRY_LABEL,
                plist_path.to_string_lossy()
            ),
        })
    }

    fn uninstall_launchd(&self) -> Result<AdapterResult> {
        let (_agents_dir, plist_path) = self.launchd_paths();
        let domain = self.launchd_domain();
        let target = format!("{}/{}", domain, TICK_ENTRY_LABEL);
        let _ = (self.deps.run)("launchctl", &["bootout".into(), target]);
        let _ = (self.deps.run)(
            "launchctl",
            &["unload".into(), "-w".into(), plist_path.to_string_lossy().into_owned()],
        );
        let _ = fs::remove_file(&plist_path);
        Ok(AdapterResult {
            ok: true,
            detail: format!("launchd agent '{}' removed", TICK_ENTRY_LABEL),
        })
    }

    fn status_launchd(&self) -> Result<StatusResult> {
        let (_agents_dir, plist_path) = self.launchd_paths();
        let plist_exists = path_exists(&plist_path);
        let is_loaded = self.launchd_loaded();
        if is_loaded {
            return Ok(StatusResult {
                state: ScheduleStatus::Installed,
                detail: format!("launchd agent '{}' loaded", TICK_ENTRY_LABEL),
            });
        }
        if plist_exists {
            return Ok(StatusResult {
                state: ScheduleStatus::Stale,
                detail: format!(
                    "plist exists at {} but the agent is not loaded",
                    plist_path.to_string_lossy()
                ),
            });
        }
        Ok(StatusResult {
            state: ScheduleStatus::Missing,
            detail: "no launchd entry installed".to_string(),
        })
    }

    // --- Linux systemd --user ---------------------------------------------------

    fn systemd_paths(&self) -> (PathBuf, PathBuf, PathBuf) {
        let unit_dir = Path::new(&self.deps.home_dir)
            .join(".config")
            .join("systemd")
            .join("user");
        let service = unit_dir.join(format!("{}.service", TICK_ENTRY_LABEL));
        let timer = unit_dir.join(format!("{}.timer", TICK_ENTRY_LABEL));
        (unit_dir, service, timer)
    }

    fn systemd_units(&self, cmd: &TickCommand) -> (String, String) {
        let exec = std::iter::once(cmd.exe.clone())
            .chain(tick_argv(cmd))
            .map(|a| shell_quote(&a))
            .collect::<Vec<_>>()
            .join(" ");
        let service = format!(
            "[Unit]\nDescription=hoxay-plugins automations tick (rebuildup.automations)\n\n[Service]\nType=oneshot\nExecStart={}\n",
            exec
        );
        let timer = format!(
            "[Unit]\nDescription=hoxay-plugins automations tick timer\n\n[Timer]\nOnBootSec=1min\nOnUnitActiveSec=1min\nPersistent=true\nUnit={}.service\n\n[Install]\nWantedBy=timers.target\n",
            TICK_ENTRY_LABEL
        );
        (service, timer)
    }

    fn systemd_query(&self, verb: &str) -> String {
        let timer_name = format!("{}.timer", TICK_ENTRY_LABEL);
        let res = (self.deps.run)(
            "systemctl",
            &["--user".into(), verb.into(), timer_name],
        );
        let out = if !res.stdout.trim().is_empty() {
            res.stdout
        } else {
            res.stderr
        };
        out.trim().to_string()
    }

    fn install_systemd(&self, cmd: &TickCommand) -> Result<AdapterResult> {
        let (unit_dir, service_path, timer_path) = self.systemd_paths();
        let (service, timer) = self.systemd_units(cmd);
        fs::create_dir_all(&unit_dir).map_err(|e| {
            AutomationsError::new("error", format!("scheduler install failed: {}", e))
        })?;
        fs::write(&service_path, service).map_err(|e| {
            AutomationsError::new("error", format!("scheduler install failed: {}", e))
        })?;
        fs::write(&timer_path, timer).map_err(|e| {
            AutomationsError::new("error", format!("scheduler install failed: {}", e))
        })?;
        let res = (self.deps.run)("systemctl", &["--user".into(), "daemon-reload".into()]);
        if res.code != 0 {
            return Ok(AdapterResult {
                ok: false,
                detail: format!(
                    "systemctl daemon-reload failed: {}",
                    res.stderr.trim().chars().take(300).collect::<String>()
                ),
            });
        }
        let timer_name = format!("{}.timer", TICK_ENTRY_LABEL);
        let res = (self.deps.run)(
            "systemctl",
            &[
                "--user".into(),
                "enable".into(),
                "--now".into(),
                timer_name,
            ],
        );
        if res.code != 0 {
            return Ok(AdapterResult {
                ok: false,
                detail: format!(
                    "systemctl enable failed: {}",
                    res.stderr.trim().chars().take(300).collect::<String>()
                ),
            });
        }
        Ok(AdapterResult {
            ok: true,
            detail: format!("systemd --user timer '{}' installed", TICK_ENTRY_LABEL),
        })
    }

    fn uninstall_systemd(&self) -> Result<AdapterResult> {
        let (_unit_dir, service_path, timer_path) = self.systemd_paths();
        let timer_name = format!("{}.timer", TICK_ENTRY_LABEL);
        let _ = (self.deps.run)(
            "systemctl",
            &["--user".into(), "disable".into(), "--now".into(), timer_name],
        );
        let _ = (self.deps.run)("systemctl", &["--user".into(), "daemon-reload".into()]);
        let _ = fs::remove_file(&service_path);
        let _ = fs::remove_file(&timer_path);
        Ok(AdapterResult {
            ok: true,
            detail: format!("systemd --user timer '{}' removed", TICK_ENTRY_LABEL),
        })
    }

    fn status_systemd(&self) -> Result<StatusResult> {
        let (_unit_dir, service_path, timer_path) = self.systemd_paths();
        let files_exist = path_exists(&timer_path) && path_exists(&service_path);
        if !files_exist {
            let enabled = self.systemd_query("is-enabled");
            if enabled == "enabled" || enabled == "enabled-runtime" {
                return Ok(StatusResult {
                    state: ScheduleStatus::Stale,
                    detail: "systemd reports the timer enabled but unit files are missing"
                        .to_string(),
                });
            }
            return Ok(StatusResult {
                state: ScheduleStatus::Missing,
                detail: "no systemd user timer installed".to_string(),
            });
        }
        let enabled = self.systemd_query("is-enabled");
        let active = self.systemd_query("is-active");
        if enabled == "enabled" && active == "active" {
            return Ok(StatusResult {
                state: ScheduleStatus::Installed,
                detail: "systemd --user timer active".to_string(),
            });
        }
        Ok(StatusResult {
            state: ScheduleStatus::Stale,
            detail: format!(
                "unit files present but timer is-enabled='{}' is-active='{}'",
                enabled, active
            ),
        })
    }

    // --- Windows schtasks ---------------------------------------------------------

    fn schtasks_quoted(&self, cmd: &TickCommand) -> String {
        std::iter::once(cmd.exe.clone())
            .chain(tick_argv(cmd))
            .map(|a| format!("\"{}\"", a))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn install_schtasks(&self, cmd: &TickCommand) -> Result<AdapterResult> {
        let quoted = self.schtasks_quoted(cmd);
        let task_name = TICK_ENTRY_LABEL.to_string();
        let res = (self.deps.run)(
            "schtasks",
            &[
                "/create".into(),
                "/tn".into(),
                task_name.clone(),
                "/sc".into(),
                "minute".into(),
                "/mo".into(),
                "1".into(),
                "/tr".into(),
                quoted,
                "/f".into(),
            ],
        );
        if res.code != 0 {
            let detail = if !res.stderr.is_empty() { &res.stderr } else { &res.stdout };
            return Ok(AdapterResult {
                ok: false,
                detail: format!(
                    "schtasks /create failed: {}",
                    detail.trim().chars().take(300).collect::<String>()
                ),
            });
        }
        Ok(AdapterResult {
            ok: true,
            detail: format!("schtasks entry '{}' installed", task_name),
        })
    }

    fn uninstall_schtasks(&self) -> Result<AdapterResult> {
        let task_name = TICK_ENTRY_LABEL.to_string();
        let res = (self.deps.run)(
            "schtasks",
            &["/delete".into(), "/tn".into(), task_name.clone(), "/f".into()],
        );
        let combined = format!("{}{}", res.stderr, res.stdout).to_lowercase();
        let not_found = combined.contains("cannot find") || combined.contains("the system cannot find");
        if res.code != 0 && !not_found {
            let detail = if !res.stderr.is_empty() { &res.stderr } else { &res.stdout };
            return Ok(AdapterResult {
                ok: false,
                detail: format!(
                    "schtasks /delete failed: {}",
                    detail.trim().chars().take(300).collect::<String>()
                ),
            });
        }
        Ok(AdapterResult {
            ok: true,
            detail: format!("schtasks entry '{}' removed", task_name),
        })
    }

    fn status_schtasks(&self) -> Result<StatusResult> {
        let task_name = TICK_ENTRY_LABEL.to_string();
        let res = (self.deps.run)(
            "schtasks",
            &["/query".into(), "/tn".into(), task_name.clone()],
        );
        if res.code == 0 {
            return Ok(StatusResult {
                state: ScheduleStatus::Installed,
                detail: format!("schtasks entry '{}' present", task_name),
            });
        }
        Ok(StatusResult {
            state: ScheduleStatus::Missing,
            detail: "no schtasks entry installed".to_string(),
        })
    }

    // --- Dispatch ---------------------------------------------------------------

    pub fn install(&self, cmd: &TickCommand) -> Result<AdapterResult> {
        match self.kind {
            AdapterKind::Launchd => self.install_launchd(cmd),
            AdapterKind::Systemd => self.install_systemd(cmd),
            AdapterKind::Schtasks => self.install_schtasks(cmd),
            AdapterKind::Unsupported => Err(AutomationsError::new(
                "unsupported_platform",
                format!(
                    "no OS scheduler adapter for platform '{}' (supported: darwin/linux/win32)",
                    self.platform
                ),
            )),
        }
    }

    pub fn uninstall(&self) -> Result<AdapterResult> {
        match self.kind {
            AdapterKind::Launchd => self.uninstall_launchd(),
            AdapterKind::Systemd => self.uninstall_systemd(),
            AdapterKind::Schtasks => self.uninstall_schtasks(),
            AdapterKind::Unsupported => Err(AutomationsError::new(
                "unsupported_platform",
                format!(
                    "no OS scheduler adapter for platform '{}'",
                    self.platform
                ),
            )),
        }
    }

    pub fn status(&self) -> Result<StatusResult> {
        match self.kind {
            AdapterKind::Launchd => self.status_launchd(),
            AdapterKind::Systemd => self.status_systemd(),
            AdapterKind::Schtasks => self.status_schtasks(),
            AdapterKind::Unsupported => Ok(StatusResult {
                state: ScheduleStatus::Error,
                detail: format!(
                    "no OS scheduler adapter for platform '{}' — use opt-in `watch` instead",
                    self.platform
                ),
            }),
        }
    }
}

/// Pick the adapter for the host platform. Unsupported platforms get an
/// honest error — `schedule status` still reports `error` detail rather
/// than pretending coverage.
pub fn scheduler_adapter_for(platform: &str) -> SchedulerAdapter {
    let deps = production_scheduler_deps();
    let kind = match platform {
        "darwin" => AdapterKind::Launchd,
        "linux" => AdapterKind::Systemd,
        "win32" => AdapterKind::Schtasks,
        _ => AdapterKind::Unsupported,
    };
    SchedulerAdapter {
        platform: platform.to_string(),
        kind,
        deps: SchedulerDeps {
            run: real_command_runner,
            home_dir: deps.home_dir,
            state_dir: deps.state_dir,
            platform: platform.to_string(),
        },
    }
}

/// Production deps: real exec, real HOME, real fs.
pub fn production_scheduler_deps() -> SchedulerDeps {
    SchedulerDeps {
        run: real_command_runner,
        home_dir: std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_else(|_| ".".to_string()),
        state_dir: state_file_path()
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        platform: std::env::consts::OS.to_string(),
    }
}

/// Serialize a driver record payload for `schedule` command output.
pub fn schedule_payload(
    platform: &str,
    state: &str,
    detail: &str,
) -> serde_json::Value {
    json!({
        "schedule": { "platform": platform, "state": state, "detail": detail }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::Mutex;

    static CALLS: Mutex<Vec<(String, Vec<String>)>> = Mutex::new(Vec::new());
    static LAUNCHCTL_PRINT_CODE: AtomicI32 = AtomicI32::new(0);

    fn fake_run(file: &str, args: &[String]) -> CommandResult {
        CALLS.lock().unwrap().push((file.to_string(), args.to_vec()));
        let code = if file == "launchctl" && args.first().map(String::as_str) == Some("print") {
            LAUNCHCTL_PRINT_CODE.load(Ordering::SeqCst)
        } else {
            0
        };
        CommandResult {
            code,
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    fn adapter(platform: &str, home: &Path) -> SchedulerAdapter {
        let kind = match platform {
            "darwin" => AdapterKind::Launchd,
            "linux" => AdapterKind::Systemd,
            "win32" => AdapterKind::Schtasks,
            _ => AdapterKind::Unsupported,
        };
        SchedulerAdapter {
            platform: platform.to_string(),
            kind,
            deps: SchedulerDeps {
                run: fake_run,
                home_dir: home.to_string_lossy().into_owned(),
                state_dir: home.join("state").to_string_lossy().into_owned(),
                platform: platform.to_string(),
            },
        }
    }

    fn tick_cmd(home: &Path) -> TickCommand {
        TickCommand {
            exe: "/opt/bin/automations".to_string(),
            socket_path: home.join("herdr.sock").to_string_lossy().into_owned(),
        }
    }

    #[test]
    fn scheduler_adapters_fake_runner() {
        // launchd install writes a StartInterval plist and bootstraps.
        let home = tempfile::tempdir().unwrap();
        let ad = adapter("darwin", home.path());
        let res = ad.install(&tick_cmd(home.path())).unwrap();
        assert!(res.ok, "{}", res.detail);
        let plist = home
            .path()
            .join("Library/LaunchAgents")
            .join(format!("{}.plist", TICK_ENTRY_LABEL));
        let xml = fs::read_to_string(&plist).unwrap();
        assert!(xml.contains("<key>StartInterval</key><integer>60</integer>"));
        assert!(xml.contains(TICK_ENTRY_LABEL));
        assert!(xml.contains("tick"));
        assert!(xml.contains("--socket"));
        {
            let calls = CALLS.lock().unwrap();
            assert!(calls
                .iter()
                .any(|(f, a)| f == "launchctl" && a.first().map(String::as_str) == Some("bootstrap")));
        }
        // Fake runner answers `launchctl print` with 0 → installed.
        assert_eq!(ad.status().unwrap().state, ScheduleStatus::Installed);

        // launchd status reports stale when the plist exists but the
        // agent is not loaded.
        LAUNCHCTL_PRINT_CODE.store(1, Ordering::SeqCst);
        let stale_home = tempfile::tempdir().unwrap();
        let agents = stale_home.path().join("Library/LaunchAgents");
        fs::create_dir_all(&agents).unwrap();
        fs::write(agents.join(format!("{}.plist", TICK_ENTRY_LABEL)), "<plist/>").unwrap();
        let stale = adapter("darwin", stale_home.path());
        assert_eq!(stale.status().unwrap().state, ScheduleStatus::Stale);
        LAUNCHCTL_PRINT_CODE.store(0, Ordering::SeqCst);

        // systemd install writes service+timer units and enables the timer.
        let linux_home = tempfile::tempdir().unwrap();
        let linux = adapter("linux", linux_home.path());
        let res = linux.install(&tick_cmd(linux_home.path())).unwrap();
        assert!(res.ok, "{}", res.detail);
        let unit_dir = linux_home.path().join(".config/systemd/user");
        let timer = fs::read_to_string(unit_dir.join(format!("{}.timer", TICK_ENTRY_LABEL))).unwrap();
        assert!(timer.contains("OnUnitActiveSec=1min"));
        assert!(timer.contains("Persistent=true"));
        let service =
            fs::read_to_string(unit_dir.join(format!("{}.service", TICK_ENTRY_LABEL))).unwrap();
        assert!(service.contains("tick"));
        assert!(service.contains("--socket"));
        {
            let calls = CALLS.lock().unwrap();
            assert!(calls.iter().any(|(f, a)| {
                f == "systemctl"
                    && a.iter().any(|x| x == "enable")
                    && a.iter().any(|x| x == "--now")
            }));
        }

        // schtasks install creates a 1-minute entry.
        CALLS.lock().unwrap().clear();
        let win = adapter("win32", Path::new("C:\\Users\\x"));
        let res = win.install(&tick_cmd(Path::new("C:\\Users\\x"))).unwrap();
        assert!(res.ok, "{}", res.detail);
        let calls = CALLS.lock().unwrap();
        let create = calls
            .iter()
            .find(|(f, a)| f == "schtasks" && a.first().map(String::as_str) == Some("/create"));
        let (_, args) = create.expect("schtasks /create recorded");
        assert!(args.iter().any(|x| x == "/sc"));
        assert!(args.iter().any(|x| x == "minute"));
        assert!(args.join(" ").contains("tick"));

        // Unsupported platform reports honestly.
        let other = adapter("freebsd", Path::new("/tmp"));
        assert_eq!(other.status().unwrap().state, ScheduleStatus::Error);
        let err = other.install(&tick_cmd(Path::new("/tmp"))).unwrap_err();
        assert_eq!(err.code, "unsupported_platform");
    }
}
