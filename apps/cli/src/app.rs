//! `autorepo app ...`: Copilot app Project snapshots (backup, inspect, transform,
//! restore, materialize, reset).
//!
//! Output contract (stable for automation such as Snipsy):
//! - `--json` writes NDJSON to stdout: `progress` and `log` events, then exactly one
//!   final `result` event. Human text goes to stderr.
//! - Exit codes: 0 ok, 2 usage, 3 precondition failed, 4 runtime failure, 130 cancelled.
//! - Commands never prompt. Commands that write require `--yes` (or `--dry-run`).

use std::{
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::{Result, anyhow};
use autorepo_copilot_app::{
    AppError, BackupOptions, ErrorKind, Hooks, MaterializeOptions, ResetOptions, RestoreOptions,
    RuleSet, error, home,
};
use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::cli::LabsSessionArgs;

pub const EXIT_OK: i32 = 0;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_PRECONDITION: i32 = 3;
pub const EXIT_RUNTIME: i32 = 4;
pub const EXIT_CANCELLED: i32 = 130;

#[derive(Debug, Args)]
pub struct AppArgs {
    /// Write NDJSON events to stdout (progress, log, and one final result).
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: AppCommand,
}

#[derive(Debug, Subcommand)]
pub enum AppCommand {
    /// Back up a persistent Project (root, children, history, Library, automations) read-only.
    Backup(BackupArgs),
    /// Summarize a snapshot without changing anything.
    Inspect(InspectArgs),
    /// Apply a declarative YAML/JSON rules file to a snapshot, writing a new snapshot.
    Transform(TransformArgs),
    /// Restore a snapshot into a Copilot app home as a new, independent Project.
    Restore(RestoreArgs),
    /// Recreate restored worktrees as real git checkouts on their branches.
    Materialize(MaterializeArgs),
    /// Close the app for a demo home, restore a snapshot from a pristine base, relaunch, and wait until ready.
    Reset(ResetArgs),
    /// Single-session capture/rehydrate tools (same as `labs session`).
    Session(LabsSessionArgs),
}

#[derive(Debug, Args)]
pub struct BackupArgs {
    /// Persistent Project id or any session id inside it.
    id: String,
    /// Output snapshot directory (must not exist or be empty).
    #[arg(long)]
    out: PathBuf,
    /// Source Copilot app home. Defaults to ~/.copilot (read-only).
    #[arg(long)]
    copilot_home: Option<PathBuf>,
    /// Only back up the given session, not the Project's children.
    #[arg(long)]
    no_children: bool,
}

#[derive(Debug, Args)]
pub struct InspectArgs {
    /// Snapshot directory.
    archive: PathBuf,
}

#[derive(Debug, Args)]
pub struct TransformArgs {
    /// Input snapshot directory (unchanged).
    archive: PathBuf,
    /// Rules file (YAML or JSON).
    #[arg(long)]
    rules: PathBuf,
    /// Output snapshot directory.
    #[arg(long)]
    out: PathBuf,
}

#[derive(Debug, Args)]
pub struct RestoreArgs {
    /// Snapshot directory.
    archive: PathBuf,
    /// Target Copilot app home. The live ~/.copilot is refused unless --allow-live-copilot-home.
    #[arg(long)]
    copilot_home: Option<PathBuf>,
    /// Validate and plan without writing.
    #[arg(long, conflicts_with = "yes")]
    dry_run: bool,
    /// Confirm writing to the target home.
    #[arg(long, conflicts_with = "dry_run")]
    yes: bool,
    /// Allow restoring into the default live ~/.copilot home.
    #[arg(long)]
    allow_live_copilot_home: bool,
    /// Keep original ids instead of remapping them (fails if they already exist).
    #[arg(long)]
    keep_ids: bool,
    /// Also recreate worktrees as git checkouts after restoring.
    #[arg(long)]
    materialize_worktrees: bool,
}

#[derive(Debug, Args)]
pub struct MaterializeArgs {
    /// Copilot app home to materialize worktrees in.
    #[arg(long)]
    copilot_home: PathBuf,
    /// Home the snapshot came from, used to clone local main repos.
    #[arg(long)]
    source_home: Option<PathBuf>,
    /// Limit to these worktree ids.
    #[arg(long = "worktree", value_delimiter = ',')]
    worktrees: Vec<String>,
    /// Confirm creating checkouts.
    #[arg(long)]
    yes: bool,
    /// Allow the default live ~/.copilot home.
    #[arg(long)]
    allow_live_copilot_home: bool,
}

#[derive(Debug, Args)]
pub struct ResetArgs {
    /// Snapshot directory (already transformed) to restore.
    #[arg(long)]
    snapshot: PathBuf,
    /// Isolated demo home (never the default ~/.copilot).
    #[arg(long)]
    home: PathBuf,
    /// Copilot app executable to launch with --config-dir <home>.
    #[arg(long)]
    app: PathBuf,
    /// Seconds to wait for the relaunched app to be ready.
    #[arg(long, default_value_t = 120)]
    ready_timeout: u64,
    /// Seconds to wait for a graceful close before failing (or forcing with --force-close).
    #[arg(long, default_value_t = 30)]
    close_timeout: u64,
    /// Force-close the demo home's app if it doesn't exit gracefully.
    #[arg(long)]
    force_close: bool,
    /// Recreate worktrees as git checkouts before relaunching.
    #[arg(long)]
    materialize_worktrees: bool,
    /// List planned actions without changing anything.
    #[arg(long, conflicts_with = "yes")]
    dry_run: bool,
    /// Confirm closing the demo app and replacing its home.
    #[arg(long, conflicts_with = "dry_run")]
    yes: bool,
}

/// Event writer for the human and `--json` output modes.
pub struct Output {
    json: bool,
}

impl Output {
    pub fn new(json: bool) -> Self {
        Self { json }
    }

    fn emit(&self, event: Value) {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{event}");
        let _ = stdout.flush();
    }

    pub fn progress(&self, phase: &str, pct: u8, message: &str) {
        if self.json {
            self.emit(json!({"type": "progress", "phase": phase, "pct": pct, "message": message}));
        } else {
            eprintln!("[{phase} {pct:>3}%] {message}");
        }
    }

    pub fn log(&self, level: &str, message: &str) {
        if self.json {
            self.emit(json!({"type": "log", "level": level, "message": message}));
        } else {
            eprintln!("{level}: {message}");
        }
    }

    fn ok(&self, data: Value, human: &str) {
        if self.json {
            self.emit(json!({"type": "result", "ok": true, "data": data}));
        } else {
            println!("{human}");
        }
    }

    /// Emit the failure result and return the exit code.
    pub fn fail(&self, code: &str, message: &str, exit: i32) -> i32 {
        if self.json {
            self.emit(json!({
                "type": "result",
                "ok": false,
                "error": {"code": code, "message": message},
            }));
        }
        eprintln!("error: {message}");
        exit
    }
}

static CANCEL: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
fn install_cancel_handler() {
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler,
    };

    unsafe extern "system" fn handler(ctrl_type: u32) -> windows_sys::core::BOOL {
        if ctrl_type == CTRL_C_EVENT || ctrl_type == CTRL_BREAK_EVENT {
            CANCEL.store(true, Ordering::SeqCst);
            1
        } else {
            0
        }
    }

    // SAFETY: registers a handler that only stores to a static atomic.
    unsafe {
        SetConsoleCtrlHandler(Some(handler), 1);
    }
}

#[cfg(not(windows))]
fn install_cancel_handler() {}

/// Run an `app` command (other than `session`) and return its exit code.
pub fn run(command: AppCommand, json: bool) -> i32 {
    let out = Output::new(json);
    install_cancel_handler();
    match execute(command, &out) {
        Ok(()) => EXIT_OK,
        Err(error) => report_error(&out, &error),
    }
}

fn report_error(out: &Output, error: &anyhow::Error) -> i32 {
    let message = format!("{error:#}");
    match error::find(error) {
        Some(app_error) => {
            let exit = match app_error.kind {
                ErrorKind::Precondition => EXIT_PRECONDITION,
                ErrorKind::Cancelled => EXIT_CANCELLED,
                ErrorKind::Runtime => EXIT_RUNTIME,
            };
            out.fail(app_error.code, &message, exit)
        }
        None => out.fail("RUNTIME_ERROR", &message, EXIT_RUNTIME),
    }
}

fn require_confirmation(yes: bool, command: &str) -> Result<()> {
    if yes {
        return Ok(());
    }
    Err(AppError::precondition(
        error::codes::CONFIRMATION_REQUIRED,
        format!("app {command} changes local state; pass --yes (or --dry-run to plan)"),
    )
    .into())
}

fn execute(command: AppCommand, out: &Output) -> Result<()> {
    let progress = |phase: &str, pct: u8, message: &str| out.progress(phase, pct, message);
    let cancelled = || CANCEL.load(Ordering::SeqCst);
    let hooks = Hooks {
        progress: &progress,
        cancelled: &cancelled,
    };

    match command {
        AppCommand::Backup(args) => {
            let copilot_home = home::resolve_home(args.copilot_home.as_deref())?;
            out.progress("backup", 0, &format!("reading {}", copilot_home.display()));
            let report = autorepo_copilot_app::backup(&BackupOptions {
                copilot_home,
                id: args.id,
                out: args.out,
                include_children: !args.no_children,
            })?;
            out.progress("backup", 100, "snapshot written");
            let manifest = &report.manifest;
            out.ok(
                json!({"out": report.out, "manifest": manifest}),
                &format!(
                    "Backed up {} session(s), {} file(s) to {}",
                    manifest.sessions.len(),
                    manifest.file_count,
                    report.out.display()
                ),
            );
        }
        AppCommand::Inspect(args) => {
            let inspection = autorepo_copilot_app::inspect(&args.archive)?;
            let human = human_inspection(&inspection);
            out.ok(serde_json::to_value(&inspection)?, &human);
        }
        AppCommand::Transform(args) => {
            let rules = RuleSet::load(&args.rules)?;
            out.progress("transform", 0, &format!("{} rule(s)", rules.rules.len()));
            let report = autorepo_copilot_app::transform(&args.archive, &rules, &args.out)?;
            for applied in &report.applied {
                out.log("info", applied);
            }
            out.progress("transform", 100, "snapshot written");
            out.ok(
                serde_json::to_value(&report)?,
                &format!(
                    "Applied {} rule(s); {} session(s) in {}",
                    report.applied.len(),
                    report.sessions,
                    report.out.display()
                ),
            );
        }
        AppCommand::Restore(args) => {
            if !args.dry_run {
                require_confirmation(args.yes, "restore")?;
            }
            let copilot_home = home::resolve_home(args.copilot_home.as_deref())?;
            let report = autorepo_copilot_app::restore(
                &RestoreOptions {
                    archive: args.archive,
                    copilot_home,
                    dry_run: args.dry_run,
                    keep_ids: args.keep_ids,
                    allow_live_home: args.allow_live_copilot_home,
                    materialize_worktrees: args.materialize_worktrees,
                    ..RestoreOptions::default()
                },
                &hooks,
            )?;
            let verb = if report.dry_run {
                "Would restore"
            } else {
                "Restored"
            };
            let human = format!(
                "{verb} {} session(s) into {} (root {}, {} automation(s) paused)",
                report.sessions.len(),
                report.home,
                report.root_session_id,
                report.automations_paused
            );
            out.ok(serde_json::to_value(&report)?, &human);
        }
        AppCommand::Materialize(args) => {
            require_confirmation(args.yes, "materialize")?;
            let outcomes = autorepo_copilot_app::materialize(&MaterializeOptions {
                copilot_home: home::resolve_home(Some(&args.copilot_home))?,
                source_home: args.source_home,
                worktree_ids: (!args.worktrees.is_empty()).then_some(args.worktrees),
                allow_live_home: args.allow_live_copilot_home,
            })?;
            let human = outcomes
                .iter()
                .map(|outcome| format!("{}  {}", outcome.status, outcome.path))
                .collect::<Vec<_>>()
                .join("\n");
            out.ok(json!({"worktrees": outcomes}), &human);
        }
        AppCommand::Reset(args) => {
            if !args.dry_run {
                require_confirmation(args.yes, "reset")?;
            }
            let report = autorepo_copilot_app::reset(
                &ResetOptions {
                    snapshot: args.snapshot,
                    home: args.home,
                    app: args.app,
                    ready_timeout: Duration::from_secs(args.ready_timeout),
                    close_timeout: Duration::from_secs(args.close_timeout),
                    force_close: args.force_close,
                    dry_run: args.dry_run,
                    materialize_worktrees: args.materialize_worktrees,
                    launcher: None,
                },
                &hooks,
            )?;
            let human = if report.dry_run {
                let mut lines = vec![format!("Planned reset of {}:", report.home)];
                lines.extend(
                    report
                        .actions
                        .iter()
                        .map(|action| format!("  {:<12} {}", action.action, action.detail)),
                );
                lines.join("\n")
            } else {
                format!(
                    "Reset {} and relaunched the app (pid {}, ready in {} ms)",
                    report.home,
                    report.pid.map(|pid| pid.to_string()).unwrap_or_default(),
                    report.ready_ms.unwrap_or_default()
                )
            };
            out.ok(serde_json::to_value(&report)?, &human);
        }
        AppCommand::Session(_) => {
            return Err(anyhow!("app session is dispatched by the CLI router"));
        }
    }
    Ok(())
}

fn human_inspection(inspection: &autorepo_copilot_app::Inspection) -> String {
    let mut lines = vec![
        format!("Snapshot {}", inspection.archive),
        format!(
            "  created {} from {} (db user_version {})",
            inspection.created_at, inspection.source_home, inspection.user_version
        ),
        format!(
            "  {} session(s), {} workspace(s), {} file(s), {} transform(s)",
            inspection.sessions.len(),
            inspection.workspaces,
            inspection.file_count,
            inspection.transforms
        ),
    ];
    for session in &inspection.sessions {
        lines.push(format!(
            "  {} {} {}",
            if session.root { "*" } else { "-" },
            session.id,
            session.title.as_deref().unwrap_or("(untitled)")
        ));
    }
    for automation in &inspection.automations {
        lines.push(format!(
            "  automation {} {}{}",
            automation.id,
            automation.name.as_deref().unwrap_or(""),
            if automation.paused { " (paused)" } else { "" }
        ));
    }
    for worktree in &inspection.worktrees {
        lines.push(format!(
            "  worktree {} @ {}",
            worktree.path.as_deref().unwrap_or("?"),
            worktree.branch.as_deref().unwrap_or("?")
        ));
    }
    lines.join("\n")
}
