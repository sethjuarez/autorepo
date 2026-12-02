//! `reset`: put an isolated demo home back to "base + snapshot" and relaunch the app on it.
//!
//! The first reset captures the home (without its run/log/browser-cache folders) as a pristine
//! base next to it (`<home>.reset-base`). Every reset then rebuilds a staging copy from that
//! base, restores the snapshot into the staging copy, and swaps it into place, so repeated resets
//! give the same result and a failure leaves the previous home intact.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use crate::{
    archive::{Archive, walk_files},
    error::{AppError, codes},
    home,
    materialize::{MaterializeOptions, materialize},
    restore::{Hooks, RestoreOptions, RestoreReport, restore},
    sqlite,
};

/// Top-level home folders that are never part of the base: process state, logs, and caches.
const VOLATILE_DIRS: &[&str] = &["run", "logs", "crash-reports"];
/// Browser profile folders moved from the old home into the new one instead of copied.
const CARRIED_DIRS: &[&str] = &["webview2"];
const BASE_SUFFIX: &str = ".reset-base";

/// Starts the app on a home and returns the ready pid. Tests stub this so no process starts.
pub type Launcher = dyn Fn(&Path, &Path, Duration, &Hooks) -> Result<u32>;

#[derive(Clone)]
pub struct ResetOptions {
    pub snapshot: PathBuf,
    pub home: PathBuf,
    pub app: PathBuf,
    pub ready_timeout: Duration,
    pub close_timeout: Duration,
    pub force_close: bool,
    pub dry_run: bool,
    pub materialize_worktrees: bool,
    /// Replaces the real launch-and-wait step (`None` launches `app`).
    pub launcher: Option<std::sync::Arc<Launcher>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedAction {
    pub action: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetReport {
    pub dry_run: bool,
    pub home: String,
    pub base: String,
    pub actions: Vec<PlannedAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub db_version: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready_ms: Option<u128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_pids: Option<Vec<u32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore: Option<RestoreReport>,
}

/// An app process found by command line.
#[derive(Debug, Clone, Serialize)]
pub struct AppProcess {
    pub pid: u32,
    pub config_dir: Option<String>,
}

pub fn base_path(home: &Path) -> PathBuf {
    let mut text = home.as_os_str().to_owned();
    text.push(BASE_SUFFIX);
    PathBuf::from(text)
}

fn sibling(home: &Path, tag: &str) -> PathBuf {
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let mut text = home.as_os_str().to_owned();
    text.push(format!(".reset-{tag}-{suffix}"));
    PathBuf::from(text)
}

fn plan(actions: &mut Vec<PlannedAction>, action: &str, detail: impl Into<String>) {
    actions.push(PlannedAction {
        action: action.to_owned(),
        detail: detail.into(),
    });
}

fn db_version(db: &Path) -> Result<i64> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("failed to open {}", db.display()))?;
    sqlite::user_version(&conn)
}

pub fn reset(options: &ResetOptions, hooks: &Hooks) -> Result<ResetReport> {
    // Preflight: everything below is read-only.
    (hooks.progress)("preflight", 2, "checking inputs");
    let home_path = home::absolute(&home::expand_tilde(&options.home)?)?;
    home::guard_live_home(&home_path, false)?;
    let app = home::absolute(&home::expand_tilde(&options.app)?)?;
    if !app.is_file() {
        return Err(AppError::precondition(
            codes::NOT_FOUND,
            format!("app executable {} not found", app.display()),
        )
        .into());
    }
    if options.launcher.is_none() && !is_executable(&app) {
        return Err(AppError::precondition(
            codes::NOT_EXECUTABLE,
            format!("{} is not an executable program", app.display()),
        )
        .into());
    }
    let snapshot = Archive::load(&options.snapshot)?;
    let base = base_path(&home_path);
    let base_exists = base.join("data.db").is_file();
    let source_db = if base_exists {
        base.join("data.db")
    } else {
        home_path.join("data.db")
    };
    if !source_db.is_file() {
        return Err(AppError::precondition(
            codes::MISSING_DATA_DB,
            format!(
                "{} has no data.db and there is no base at {}; launch the app once with --config-dir {} and close it first",
                home::display(&home_path),
                home::display(&base),
                home::display(&home_path)
            ),
        )
        .into());
    }
    let target_version = db_version(&source_db)?;
    if target_version != snapshot.manifest.user_version {
        return Err(AppError::precondition(
            codes::SCHEMA_MISMATCH,
            format!(
                "schema mismatch: snapshot was taken at app DB version {} but {} is at {target_version}; use the same Copilot app version that took the snapshot",
                snapshot.manifest.user_version,
                home::display(&source_db)
            ),
        )
        .into());
    }
    let instances = instances_for_home(&home_path)?;
    let owner = home::running_app_pid(&home_path);
    if let Some(pid) = owner
        && !instances.iter().any(|instance| instance.pid == pid)
    {
        return Err(AppError::precondition(
            codes::AMBIGUOUS_INSTANCE,
            format!(
                "pid {pid} owns {} but its command line has no matching --config-dir; refusing to close an instance that cannot be told apart from the main app",
                home::display(&home_path)
            ),
        )
        .into());
    }
    hooks.check()?;

    let mut actions = Vec::new();
    for instance in &instances {
        plan(
            &mut actions,
            "close-app",
            format!(
                "close pid {} (--config-dir {}){}",
                instance.pid,
                home::display(&home_path),
                if options.force_close {
                    ", force after timeout"
                } else {
                    ""
                }
            ),
        );
    }
    if !base_exists {
        plan(
            &mut actions,
            "capture-base",
            format!(
                "copy {} to {} (first reset only)",
                home::display(&home_path),
                home::display(&base)
            ),
        );
    }
    plan(
        &mut actions,
        "stage",
        format!("copy base {} to a staging folder", home::display(&base)),
    );
    plan(
        &mut actions,
        "restore",
        format!(
            "restore snapshot {} ({} sessions) into staging",
            home::display(&snapshot.dir),
            snapshot.manifest.sessions.len()
        ),
    );
    plan(
        &mut actions,
        "swap",
        format!("swap staging into {}", home::display(&home_path)),
    );
    if options.materialize_worktrees {
        plan(&mut actions, "materialize", "check out restored worktrees");
    }
    plan(
        &mut actions,
        "launch",
        format!(
            "{} --config-dir {}",
            home::display(&app),
            home::display(&home_path)
        ),
    );
    plan(
        &mut actions,
        "wait-ready",
        format!(
            "wait up to {}s for run/app-owner.pid and run/ws.port",
            options.ready_timeout.as_secs()
        ),
    );
    let mut report = ResetReport {
        dry_run: options.dry_run,
        home: home::display(&home_path),
        base: home::display(&base),
        actions,
        pid: None,
        version: app_version(&app),
        db_version: target_version,
        ready_ms: None,
        closed_pids: None,
        restore: None,
    };
    if options.dry_run {
        return Ok(report);
    }

    // Close the instance on this home (never any other instance).
    (hooks.progress)("close", 10, "closing the app on this home");
    let closed = close_instances(&home_path, &instances, options, hooks)?;
    report.closed_pids = Some(closed);
    hooks.check()?;

    if !base_exists {
        (hooks.progress)("base", 20, "capturing pristine base");
        let tmp = sibling(&home_path, "base");
        let captured = copy_home(&home_path, &tmp, hooks).and_then(|()| {
            fs::rename(&tmp, &base).with_context(|| format!("failed to create {}", base.display()))
        });
        if let Err(error) = captured {
            let _ = fs::remove_dir_all(&tmp);
            return Err(error);
        }
    }

    let staging = sibling(&home_path, "staging");
    let staged = (|| -> Result<RestoreReport> {
        (hooks.progress)("stage", 35, "building staging copy");
        copy_home(&base, &staging, hooks)?;
        hooks.check()?;
        let progress = |phase: &str, pct: u8, message: &str| {
            (hooks.progress)(phase, 40 + pct / 2, message);
        };
        let restore_hooks = Hooks {
            progress: &progress,
            cancelled: hooks.cancelled,
        };
        restore(
            &RestoreOptions {
                archive: snapshot.dir.clone(),
                copilot_home: staging.clone(),
                final_home: Some(home_path.clone()),
                skip_running_check: true,
                ..RestoreOptions::default()
            },
            &restore_hooks,
        )
    })();
    let restored = match staged {
        Ok(restored) => restored,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
    };
    if let Err(error) = hooks.check() {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }

    // Swap: the commit point. Cancellation after this keeps the new home.
    (hooks.progress)("swap", 92, "swapping staging into place");
    swap(&home_path, &staging)?;
    report.restore = Some(restored);

    if options.materialize_worktrees {
        (hooks.progress)("worktrees", 94, "materializing worktrees");
        materialize(&MaterializeOptions {
            copilot_home: home_path.clone(),
            source_home: Some(PathBuf::from(&snapshot.manifest.source_home)),
            worktree_ids: None,
            allow_live_home: false,
        })?;
    }

    (hooks.progress)("launch", 95, "launching the app");
    let started = Instant::now();
    let pid = match &options.launcher {
        Some(launcher) => launcher(&app, &home_path, options.ready_timeout, hooks)?,
        None => launch_and_wait(&app, &home_path, options.ready_timeout, hooks)?,
    };
    report.pid = Some(pid);
    report.ready_ms = Some(started.elapsed().as_millis());
    (hooks.progress)("ready", 100, "app is ready");
    Ok(report)
}

fn copy_home(from: &Path, to: &Path, hooks: &Hooks) -> Result<()> {
    fs::create_dir_all(to)?;
    let mut count = 0usize;
    walk_files(from, &mut |file| {
        let relative = file.strip_prefix(from)?;
        let top = relative
            .components()
            .next()
            .map(|part| part.as_os_str().to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if VOLATILE_DIRS.contains(&top.as_str()) || CARRIED_DIRS.contains(&top.as_str()) {
            return Ok(());
        }
        count += 1;
        if count.is_multiple_of(500) {
            hooks.check()?;
        }
        let dest = to.join(relative);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(file, &dest).with_context(|| format!("failed to copy {}", file.display()))?;
        Ok(())
    })
}

/// Swap `staging` into `home`, carrying the browser profile over; restores `home` on failure.
fn swap(home_path: &Path, staging: &Path) -> Result<()> {
    for dir in CARRIED_DIRS {
        let from = home_path.join(dir);
        if from.exists() {
            fs::rename(&from, staging.join(dir))
                .with_context(|| format!("failed to move {}", from.display()))?;
        }
    }
    let old = sibling(home_path, "old");
    let moved = fs::rename(home_path, &old);
    if let Err(error) = moved {
        undo_carry(home_path, staging);
        let _ = fs::remove_dir_all(staging);
        return Err(error).with_context(|| {
            format!(
                "failed to move {} aside (is a process still using it?)",
                home_path.display()
            )
        });
    }
    if let Err(error) = fs::rename(staging, home_path) {
        let _ = fs::rename(&old, home_path);
        undo_carry(home_path, staging);
        let _ = fs::remove_dir_all(staging);
        return Err(error).context("failed to move staging into place; previous home restored");
    }
    let _ = fs::remove_dir_all(&old);
    Ok(())
}

fn undo_carry(home_path: &Path, staging: &Path) {
    for dir in CARRIED_DIRS {
        let moved = staging.join(dir);
        if moved.exists() {
            let _ = fs::rename(&moved, home_path.join(dir));
        }
    }
}

/// App processes whose command line names `--config-dir <home>` (helper processes excluded).
pub fn instances_for_home(home_path: &Path) -> Result<Vec<AppProcess>> {
    Ok(app_processes()?
        .into_iter()
        .filter(|process| {
            process
                .config_dir
                .as_deref()
                .is_some_and(|dir| home::same_path(Path::new(dir), home_path))
        })
        .collect())
}

/// Top-level processes that carry a `--config-dir` argument.
pub fn app_processes() -> Result<Vec<AppProcess>> {
    if !cfg!(windows) {
        return Ok(Vec::new());
    }
    let script = "Get-CimInstance Win32_Process -Filter \"CommandLine LIKE '%--config-dir%'\" | \
                  ForEach-Object { \"$($_.ProcessId)`t$($_.CommandLine)\" }";
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .context("failed to list processes")?;
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text
        .lines()
        .filter_map(|line| {
            let (pid, command) = line.split_once('\t')?;
            if command.contains("--type=") || command.contains("Get-CimInstance") {
                return None;
            }
            Some(AppProcess {
                pid: pid.trim().parse().ok()?,
                config_dir: config_dir_arg(command),
            })
        })
        .collect())
}

/// Value of `--config-dir` in a Windows command line (`--config-dir X`, `"X"`, or `=X`).
pub fn config_dir_arg(command: &str) -> Option<String> {
    let start = command.find("--config-dir")? + "--config-dir".len();
    let rest = command[start..].trim_start_matches(['=', ' ', '\t']);
    if let Some(quoted) = rest.strip_prefix('"') {
        return quoted.split('"').next().map(str::to_owned);
    }
    rest.split_whitespace().next().map(str::to_owned)
}

fn process_running(pid: u32) -> bool {
    Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\"")))
}

fn close_instances(
    home_path: &Path,
    instances: &[AppProcess],
    options: &ResetOptions,
    hooks: &Hooks,
) -> Result<Vec<u32>> {
    let mut closed = Vec::new();
    for instance in instances {
        // Re-verify right before acting, in case the pid was reused.
        if !instances_for_home(home_path)?
            .iter()
            .any(|current| current.pid == instance.pid)
        {
            continue;
        }
        let _ = Command::new("taskkill")
            .args(["/PID", &instance.pid.to_string()])
            .output();
        let deadline = Instant::now() + options.close_timeout;
        while process_running(instance.pid) && Instant::now() < deadline {
            hooks.check()?;
            thread::sleep(Duration::from_millis(250));
        }
        if process_running(instance.pid) {
            if !options.force_close {
                return Err(AppError::precondition(
                    codes::APP_RUNNING,
                    format!(
                        "pid {} did not close within {}s; close it or pass --force-close",
                        instance.pid,
                        options.close_timeout.as_secs()
                    ),
                )
                .into());
            }
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &instance.pid.to_string()])
                .output();
            thread::sleep(Duration::from_millis(500));
        }
        closed.push(instance.pid);
    }
    // The owner pid file can outlive the process briefly; wait for the home to be released.
    let deadline = Instant::now() + Duration::from_secs(10);
    while home::running_app_pid(home_path).is_some() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(250));
    }
    home::guard_app_not_running(home_path)?;
    Ok(closed)
}

/// Guards the real launch path: only a PE image (`MZ` header) on Windows, or an
/// executable-bit file elsewhere, is ever started. Windows would otherwise show a
/// modal "Unsupported 16-Bit Application" dialog for arbitrary files.
pub fn is_executable(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::io::Read;
        let is_exe = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
        let mut magic = [0u8; 2];
        is_exe
            && fs::File::open(path)
                .and_then(|mut file| file.read_exact(&mut magic))
                .is_ok()
            && &magic == b"MZ"
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
}

/// Launch `app --config-dir <home>` detached and wait until it is ready.
pub fn launch_and_wait(
    app: &Path,
    home_path: &Path,
    timeout: Duration,
    hooks: &Hooks,
) -> Result<u32> {
    let launched_at = SystemTime::now();
    if !is_executable(app) {
        return Err(AppError::precondition(
            codes::NOT_EXECUTABLE,
            format!("{} is not an executable program", app.display()),
        )
        .into());
    }
    let child = launch(app, home_path)?;
    wait_ready(home_path, launched_at, timeout, child, hooks)
}

fn launch(app: &Path, home_path: &Path) -> Result<std::process::Child> {
    let mut command = Command::new(app);
    command.arg("--config-dir").arg(home_path);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    let _guard = {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        // Detach so the app survives us and never sees our console's Ctrl+Break.
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        // Windows spawns with handle inheritance on, so the app would also inherit our own
        // stdout/stderr pipes and a caller reading them to EOF would hang until the app exits.
        StdHandlesNotInherited::new()
    };
    command
        .spawn()
        .with_context(|| format!("failed to launch {}", app.display()))
}

/// Clears the inherit flag on this process's std handles and restores it on drop.
#[cfg(windows)]
struct StdHandlesNotInherited(Vec<(windows_sys::Win32::Foundation::HANDLE, u32)>);

#[cfg(windows)]
impl StdHandlesNotInherited {
    fn new() -> Self {
        use windows_sys::Win32::{
            Foundation::{
                GetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
                SetHandleInformation,
            },
            System::Console::{
                GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
            },
        };
        let mut cleared = Vec::new();
        for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: plain Win32 calls on handles owned by this process; failures are ignored.
            unsafe {
                let handle = GetStdHandle(id);
                if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                    continue;
                }
                let mut flags = 0;
                if GetHandleInformation(handle, &mut flags) != 0
                    && flags & HANDLE_FLAG_INHERIT != 0
                    && SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) != 0
                {
                    cleared.push((handle, flags & HANDLE_FLAG_INHERIT));
                }
            }
        }
        Self(cleared)
    }
}

#[cfg(windows)]
impl Drop for StdHandlesNotInherited {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        for (handle, flag) in &self.0 {
            // SAFETY: restores the flag cleared in `new` on the same handle.
            unsafe {
                SetHandleInformation(*handle, HANDLE_FLAG_INHERIT, *flag);
            }
        }
    }
}

fn fresh(path: &Path, since: SystemTime) -> bool {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .is_ok_and(|modified| modified >= since - Duration::from_secs(1))
}

/// Ready means the app wrote a fresh `run/app-owner.pid` naming a live process and a fresh
/// `run/ws.port` (its local server is listening), both after launch.
fn wait_ready(
    home_path: &Path,
    since: SystemTime,
    timeout: Duration,
    mut child: std::process::Child,
    hooks: &Hooks,
) -> Result<u32> {
    let run = home_path.join("run");
    let deadline = Instant::now() + timeout;
    loop {
        hooks.check()?;
        if fresh(&run.join("app-owner.pid"), since)
            && fresh(&run.join("ws.port"), since)
            && let Some(pid) = home::running_app_pid(home_path)
        {
            return Ok(pid);
        }
        if let Ok(Some(status)) = child.try_wait()
            && !status.success()
            && home::running_app_pid(home_path).is_none()
        {
            return Err(AppError::runtime(
                codes::APP_EXITED,
                format!("the app exited with {status} before it was ready"),
            )
            .into());
        }
        if Instant::now() >= deadline {
            return Err(AppError::runtime(
                codes::READY_TIMEOUT,
                format!(
                    "the app did not become ready within {}s (no fresh run/app-owner.pid and run/ws.port in {})",
                    timeout.as_secs(),
                    home::display(home_path)
                ),
            )
            .into());
        }
        thread::sleep(Duration::from_millis(250));
    }
}

fn app_version(app: &Path) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let script = format!(
        "(Get-Item -LiteralPath '{}').VersionInfo.ProductVersion",
        home::display(app).replace('\'', "''")
    );
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .ok()?;
    let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!version.is_empty()).then_some(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_programs_count_as_executable() {
        let temp = std::env::temp_dir().join(format!("autorepo-fake-{}.exe", std::process::id()));
        fs::write(&temp, "not a program").unwrap();
        assert!(!is_executable(&temp));
        fs::remove_file(&temp).unwrap();
        assert!(is_executable(&std::env::current_exe().unwrap()));
    }

    #[test]
    fn parses_config_dir_forms() {
        assert_eq!(
            config_dir_arg(r#""C:\a\github.exe" --config-dir "C:\Demo Home\h" --x"#).as_deref(),
            Some(r"C:\Demo Home\h")
        );
        assert_eq!(
            config_dir_arg(r"github.exe --config-dir C:\d\h --x").as_deref(),
            Some(r"C:\d\h")
        );
        assert_eq!(
            config_dir_arg(r"github.exe --config-dir=C:\d\h").as_deref(),
            Some(r"C:\d\h")
        );
        assert_eq!(config_dir_arg(r#""C:\a\github.exe""#), None);
    }

    #[test]
    fn base_path_is_a_sibling() {
        let base = base_path(Path::new(r"C:\Demos\home"));
        assert_eq!(base, PathBuf::from(r"C:\Demos\home.reset-base"));
    }
}
