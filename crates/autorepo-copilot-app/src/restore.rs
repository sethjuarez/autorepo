use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use rusqlite::{Connection, ErrorCode, TransactionBehavior};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::{
    archive::{Archive, is_text_path, join_relative},
    error::{AppError, codes},
    home,
    materialize::{MaterializeOptions, materialize},
    rewrite::{Rewriter, is_uuid},
    sqlite::{self, Row},
};

const SESSION_RESETS: &[(&str, Value)] = &[
    ("is_running", Value::Bool(false)),
    ("remote_control_enabled", Value::Bool(false)),
    ("remote_connect_target", Value::Null),
    ("remote_session_mode", Value::Null),
    ("remote_availability", Value::Null),
    ("remote_create_state", Value::Null),
    ("remote_prompt_delivery", Value::Null),
    ("remote_lifecycle_owned", Value::Bool(false)),
    ("is_cloud_worker", Value::Bool(false)),
    ("provider_id", Value::Null),
    ("provisional", Value::Bool(false)),
    ("archived_at", Value::Null),
];
const WORKSPACE_RESETS: &[(&str, Value)] = &[
    ("port", Value::Bool(false)),
    ("agent_merge_enabled", Value::Bool(false)),
    ("archived_at", Value::Null),
    ("provisional", Value::Bool(false)),
];
const CLOUD_YAML_KEYS: &[&str] = &["mc_task_id:", "mc_session_id:", "mc_last_event_id:"];

fn no_progress(_phase: &str, _pct: u8, _message: &str) {}
fn never_cancelled() -> bool {
    false
}

/// Progress reporting and cooperative cancellation for long operations.
#[derive(Clone, Copy)]
pub struct Hooks<'a> {
    pub progress: &'a dyn Fn(&str, u8, &str),
    pub cancelled: &'a dyn Fn() -> bool,
}

impl Default for Hooks<'_> {
    fn default() -> Self {
        Self {
            progress: &no_progress,
            cancelled: &never_cancelled,
        }
    }
}

impl Hooks<'_> {
    pub fn check(&self) -> Result<()> {
        if (self.cancelled)() {
            return Err(AppError::cancelled().into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub struct RestoreOptions {
    pub archive: PathBuf,
    pub copilot_home: PathBuf,
    pub dry_run: bool,
    pub keep_ids: bool,
    pub allow_live_home: bool,
    pub materialize_worktrees: bool,
    /// Skip the running-app check (used by `reset`, which restores into a staging copy).
    pub skip_running_check: bool,
    /// Home path written into restored rows and files, when different from `copilot_home`
    /// (`reset` restores into a staging copy that is later swapped into place).
    pub final_home: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoredSession {
    pub old_id: String,
    pub new_id: String,
    pub title: Option<String>,
    pub root: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoreReport {
    pub home: String,
    pub dry_run: bool,
    pub root_session_id: String,
    pub sessions: Vec<RestoredSession>,
    pub inserted: BTreeMap<String, usize>,
    pub skipped: BTreeMap<String, usize>,
    pub files: usize,
    pub worktrees: Vec<String>,
    pub automations_paused: usize,
}

fn bump(map: &mut BTreeMap<String, usize>, key: &str) {
    *map.entry(key.to_owned()).or_default() += 1;
}

fn text(row: &Row, key: &str) -> Option<String> {
    row.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// Restore an archive into an isolated app home with fresh ids, rewritten paths, paused
/// automations, and local-only sessions. All rows commit together; files are removed again if
/// anything fails before the commit.
pub fn restore(options: &RestoreOptions, hooks: &Hooks) -> Result<RestoreReport> {
    let home = home::absolute(&options.copilot_home)?;
    home::guard_live_home(&home, options.allow_live_home)?;
    let final_home = match &options.final_home {
        Some(path) => home::absolute(path)?,
        None => home.clone(),
    };
    home::guard_live_home(&final_home, options.allow_live_home)?;
    let db_path = home.join("data.db");
    if !db_path.is_file() {
        return Err(AppError::precondition(
            codes::MISSING_DATA_DB,
            format!(
                "{} is missing; launch the app once with --config-dir {} and close it first",
                db_path.display(),
                home::display(&home)
            ),
        )
        .into());
    }
    if !options.skip_running_check {
        home::guard_app_not_running(&home)?;
    }
    (hooks.progress)("preflight", 5, "loading archive");
    let archive = Archive::load(&options.archive)?;
    let manifest = archive.manifest.clone();
    let mut conn = Connection::open(&db_path)
        .with_context(|| format!("failed to open {}", db_path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let target_version = sqlite::user_version(&conn)?;
    if target_version != manifest.user_version {
        return Err(AppError::precondition(
            codes::SCHEMA_MISMATCH,
            format!(
                "schema mismatch: archive was taken at app DB version {} but the target home is at {target_version}; use the same Copilot app version on both machines",
                manifest.user_version
            ),
        )
        .into());
    }

    let new_home = home::display(&final_home);
    let manifest_sessions = manifest.sessions.iter().cloned().collect::<BTreeSet<_>>();
    let mut ids = manifest_sessions
        .iter()
        .chain(&manifest.workspaces)
        .cloned()
        .collect::<BTreeSet<_>>();
    for rows in archive.tables.values() {
        for row in rows {
            for (key, value) in row {
                if (key == "id" || key.ends_with("_owner") || key == "owner_id")
                    && let Some(value) = value.as_str()
                    && is_uuid(value)
                {
                    ids.insert(value.to_owned());
                }
            }
        }
    }
    let mut tables = archive.tables.clone();
    let path_only = Rewriter::new(HashMap::new(), &manifest.source_home, &new_home);
    let mut reused_projects = HashMap::new();
    for project in tables.get_mut("projects").into_iter().flatten() {
        if let Some(owner) = text(project, "agent_owner_session_id")
            && !manifest_sessions.contains(&owner)
        {
            project.insert("agent_owner_session_id".to_owned(), Value::Null);
        }
        if let (Some(id), Some(path)) = (text(project, "id"), text(project, "main_repo_path"))
            && let Ok(existing) = conn.query_row(
                "SELECT id FROM projects WHERE main_repo_path = ?1 COLLATE NOCASE",
                [path_only.text(&path)],
                |row| row.get::<_, String>(0),
            )
        {
            reused_projects.insert(id, existing);
        }
    }
    let mut id_map = HashMap::new();
    if options.keep_ids {
        let clash = manifest
            .sessions
            .iter()
            .filter(|id| {
                conn.query_row("SELECT 1 FROM sessions WHERE id = ?1", [id], |_| Ok(()))
                    .is_ok()
            })
            .cloned()
            .collect::<Vec<_>>();
        if !clash.is_empty() {
            return Err(AppError::precondition(
                codes::SESSION_EXISTS,
                format!(
                    "--keep-ids: sessions already exist in the target: {}",
                    clash.join(", ")
                ),
            )
            .into());
        }
    } else {
        for id in &ids {
            id_map.insert(id.clone(), uuid::Uuid::new_v4().to_string());
        }
    }
    id_map.extend(reused_projects.clone());
    let mut rewriter = Rewriter::new(id_map, &manifest.source_home, &new_home);

    let files = archive.file_paths()?;
    for relative in &files {
        let dest = join_relative(&home, &rewriter.text(relative));
        if dest.exists() {
            return Err(AppError::precondition(
                codes::TARGET_EXISTS,
                format!(
                    "{} already exists in the target home; restore into a clean home or drop --keep-ids",
                    dest.display()
                ),
            )
            .into());
        }
    }
    hooks.check()?;

    (hooks.progress)("database", 20, "inserting rows");
    conn.execute_batch("PRAGMA foreign_keys = ON")?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch("PRAGMA defer_foreign_keys = ON")?;
    let target_tables = sqlite::tables(&tx)?.into_iter().collect::<BTreeSet<_>>();
    let mut order = vec![
        "projects".to_owned(),
        "worktrees".to_owned(),
        "sessions".to_owned(),
        "workspaces".to_owned(),
        "persistent_projects".to_owned(),
    ];
    order.extend(
        tables
            .keys()
            .filter(|table| !order.contains(table))
            .cloned()
            .collect::<Vec<_>>(),
    );
    let mut inserted = BTreeMap::new();
    let mut skipped = BTreeMap::new();
    let mut worktrees = Vec::new();
    let mut automations_paused = 0;
    let now = chrono::Utc::now().to_rfc3339();
    for table in &order {
        hooks.check()?;
        let Some(rows) = tables.get(table) else {
            continue;
        };
        if !target_tables.contains(table) {
            skipped.insert(format!("{table}(missing in target)"), rows.len());
            continue;
        }
        let columns = sqlite::columns(&tx, table)?;
        let names = columns
            .iter()
            .map(|column| column.name.clone())
            .collect::<BTreeSet<_>>();
        let pks = columns
            .iter()
            .filter(|column| column.pk > 0)
            .collect::<Vec<_>>();
        let drop_pk = match pks.as_slice() {
            [only] if only.decl_type.eq_ignore_ascii_case("INTEGER") => Some(only.name.clone()),
            _ => None,
        };
        for raw in rows {
            if table == "projects"
                && text(raw, "id").is_some_and(|id| reused_projects.contains_key(&id))
            {
                bump(&mut skipped, "projects(reused)");
                continue;
            }
            if table.starts_with("project_")
                && text(raw, "project_id").is_some_and(|id| reused_projects.contains_key(&id))
            {
                continue;
            }
            if table == "worktrees"
                && let Some(path) = text(raw, "path")
            {
                let path = rewriter.text(&path);
                if tx
                    .query_row(
                        "SELECT 1 FROM worktrees WHERE path = ?1 COLLATE NOCASE",
                        [&path],
                        |_| Ok(()),
                    )
                    .is_ok()
                {
                    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..6];
                    rewriter.add_path(&path, &format!("{path}-restored-{suffix}"));
                    bump(&mut skipped, "worktrees(path suffixed)");
                }
            }
            let mut row = prepare(table, raw, &rewriter, &now);
            row.retain(|key, _| names.contains(key) && Some(key) != drop_pk.as_ref());
            if table == "worktrees"
                && let Some(path) = text(&row, "path")
            {
                worktrees.push((text(&row, "id").unwrap_or_default(), path));
            }
            if table == "session_automations" {
                automations_paused += 1;
            }
            if table == "persistent_projects" {
                upsert_persistent_project(&tx, &row)?;
                bump(&mut inserted, table);
                continue;
            }
            match sqlite::insert(&tx, table, &row) {
                Ok(_) => bump(&mut inserted, table),
                Err(error) if error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) => {
                    if table == "workspaces" && error.to_string().contains("UNIQUE") {
                        for (key, value) in row.iter_mut() {
                            if key.contains("pr_") {
                                *value = Value::Null;
                            }
                        }
                        sqlite::insert(&tx, table, &row)
                            .with_context(|| format!("failed to insert into {table}"))?;
                        bump(&mut inserted, table);
                    } else {
                        bump(&mut skipped, table);
                    }
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("failed to insert into {table}"));
                }
            }
        }
    }
    let violations =
        sqlite::query_rows(&tx, "PRAGMA foreign_key_check", std::iter::empty::<&str>())?;
    if !violations.is_empty() {
        anyhow::bail!(
            "foreign key check failed: {}",
            Value::Array(violations.into_iter().take(10).map(Value::Object).collect())
        );
    }

    let mut written = Vec::new();
    if !options.dry_run {
        (hooks.progress)("files", 50, &format!("writing {} files", files.len()));
        let result = write_files(
            &archive,
            &files,
            &home,
            &final_home,
            &rewriter,
            hooks,
            &mut written,
        );
        if let Err(error) = result {
            remove_written(&home, &written);
            return Err(error);
        }
        (hooks.progress)("commit", 90, "committing");
        if let Err(error) = tx.commit() {
            remove_written(&home, &written);
            return Err(error).context("failed to commit restore");
        }
    } else {
        tx.rollback()?;
    }

    let sessions = manifest
        .sessions
        .iter()
        .map(|old| RestoredSession {
            old_id: old.clone(),
            new_id: rewriter.id(old),
            title: manifest.titles.get(old).cloned().flatten(),
            root: *old == manifest.root_session_id,
        })
        .collect::<Vec<_>>();
    let report = RestoreReport {
        home: home::display(&final_home),
        dry_run: options.dry_run,
        root_session_id: rewriter.id(&manifest.root_session_id),
        sessions,
        inserted,
        skipped,
        files: if options.dry_run {
            files.len()
        } else {
            written.len()
        },
        worktrees: worktrees.iter().map(|(_, path)| path.clone()).collect(),
        automations_paused,
    };
    if !options.dry_run {
        append_log(&home, &options.archive, &manifest, &rewriter)?;
        if options.materialize_worktrees {
            (hooks.progress)("worktrees", 95, "materializing worktrees");
            materialize(&MaterializeOptions {
                copilot_home: home.clone(),
                source_home: Some(PathBuf::from(&manifest.source_home)),
                worktree_ids: Some(worktrees.iter().map(|(id, _)| id.clone()).collect()),
                allow_live_home: options.allow_live_home,
            })?;
        }
    }
    (hooks.progress)("done", 100, "restore complete");
    Ok(report)
}

fn prepare(table: &str, raw: &Row, rewriter: &Rewriter, now: &str) -> Row {
    let mut row = raw
        .iter()
        .map(|(key, value)| (key.clone(), rewriter.value(value)))
        .collect::<Map<_, _>>();
    let resets: &[(&str, Value)] = match table {
        "sessions" => SESSION_RESETS,
        "workspaces" => WORKSPACE_RESETS,
        _ => &[],
    };
    for (key, value) in resets {
        if row.contains_key(*key) {
            let value = match value {
                Value::Bool(flag) => Value::from(i64::from(*flag)),
                other => other.clone(),
            };
            row.insert((*key).to_owned(), value);
        }
    }
    match table {
        "sessions" => {
            if row
                .get("execution_location")
                .and_then(Value::as_str)
                .is_some_and(|location| location != "local")
            {
                row.insert(
                    "execution_location".to_owned(),
                    Value::String("local".to_owned()),
                );
            }
        }
        "workspaces" => {
            if row.contains_key("host_id") {
                row.insert("host_id".to_owned(), Value::String("local".to_owned()));
            }
        }
        "session_automations" if row.get("paused_at").is_none_or(Value::is_null) => {
            row.insert("paused_at".to_owned(), Value::String(now.to_owned()));
        }
        _ => {}
    }
    row
}

fn upsert_persistent_project(conn: &Connection, row: &Row) -> Result<()> {
    let Some(session) = text(row, "session_id") else {
        return Ok(());
    };
    let exists = conn
        .query_row(
            "SELECT 1 FROM persistent_projects WHERE session_id = ?1",
            [&session],
            |_| Ok(()),
        )
        .is_ok();
    if !exists {
        sqlite::insert(conn, "persistent_projects", row)?;
        return Ok(());
    }
    let sets = row
        .iter()
        .filter(|(key, _)| key.as_str() != "session_id")
        .collect::<Vec<_>>();
    if sets.is_empty() {
        return Ok(());
    }
    let sql = format!(
        "UPDATE persistent_projects SET {} WHERE session_id = ?",
        sets.iter()
            .map(|(key, _)| format!("{} = ?", sqlite::quote(key)))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let mut params = sets
        .iter()
        .map(|(_, value)| sqlite::to_sql(value))
        .collect::<Vec<_>>();
    params.push(rusqlite::types::Value::Text(session));
    conn.execute(&sql, rusqlite::params_from_iter(params))?;
    Ok(())
}

fn write_files(
    archive: &Archive,
    files: &[String],
    home: &Path,
    final_home: &Path,
    rewriter: &Rewriter,
    hooks: &Hooks,
    written: &mut Vec<PathBuf>,
) -> Result<()> {
    for (index, relative) in files.iter().enumerate() {
        if index % 200 == 0 {
            hooks.check()?;
        }
        let dest = join_relative(home, &rewriter.text(relative));
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut data = fs::read(archive.file_path(relative))?;
        if is_text_path(relative)
            && let Ok(text) = String::from_utf8(data.clone())
        {
            let mut text = rewriter.text(&text);
            if relative.ends_with("workspace.yaml") {
                text = text
                    .lines()
                    .filter(|line| !CLOUD_YAML_KEYS.iter().any(|key| line.starts_with(key)))
                    .collect::<Vec<_>>()
                    .join("\n")
                    + "\n";
                ensure_cwd(&text, home, final_home)?;
            }
            data = text.into_bytes();
        }
        fs::write(&dest, data).with_context(|| format!("failed to write {}", dest.display()))?;
        written.push(dest);
    }
    Ok(())
}

/// Chat sessions run in a scratch folder under the home; recreate it empty.
fn ensure_cwd(yaml: &str, home: &Path, final_home: &Path) -> Result<()> {
    let Some(cwd) = yaml
        .lines()
        .find_map(|line| line.strip_prefix("cwd:"))
        .map(|value| value.trim().trim_matches(['"', '\'']).replace("\\\\", "\\"))
    else {
        return Ok(());
    };
    let cwd = cwd.strip_prefix(r"\\?\").unwrap_or(&cwd);
    let final_text = home::display(final_home);
    if cwd.len() > final_text.len() && cwd[..final_text.len()].eq_ignore_ascii_case(&final_text) {
        let local = join_relative(home, &cwd[final_text.len()..]);
        fs::create_dir_all(local)?;
    }
    Ok(())
}

fn remove_written(home: &Path, written: &[PathBuf]) {
    for file in written.iter().rev() {
        let _ = fs::remove_file(file);
        let mut parent = file.parent();
        while let Some(dir) = parent {
            if dir == home || !dir.starts_with(home) || fs::remove_dir(dir).is_err() {
                break;
            }
            parent = dir.parent();
        }
    }
}

fn append_log(
    home: &Path,
    archive: &Path,
    manifest: &crate::archive::Manifest,
    rewriter: &Rewriter,
) -> Result<()> {
    let log = home.join("restored-sessions.json");
    let mut prior = fs::read_to_string(&log)
        .ok()
        .and_then(|text| serde_json::from_str::<Vec<Value>>(&text).ok())
        .unwrap_or_default();
    let id_map = manifest
        .sessions
        .iter()
        .chain(&manifest.workspaces)
        .map(|old| (old.clone(), Value::String(rewriter.id(old))))
        .collect::<Map<_, _>>();
    prior.push(serde_json::json!({
        "at": chrono::Utc::now().to_rfc3339(),
        "archive": home::display(&home::absolute(archive)?),
        "root": rewriter.id(&manifest.root_session_id),
        "id_map": id_map,
    }));
    fs::write(&log, serde_json::to_vec_pretty(&prior)?)?;
    Ok(())
}
