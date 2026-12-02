use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use serde_json::Value;

use crate::{
    archive::{Archive, FORMAT, Manifest, prepare_out_dir, walk_files},
    home,
    rewrite::is_uuid,
    sqlite::{self, Row, fetch_in},
};

const EXCLUDED_TABLES: &[&str] = &[
    "accounts",
    "model_providers",
    "provider_models",
    "app_state",
    "settings",
    "sqlite_sequence",
    "schema_migration_reversals",
    "canvas_catalog_cache",
    "takeoff_session_bindings",
    "remote_session_adoption_suppressions",
    "session_deletion_intents",
    "session_creation_intents",
    "automation_group_contexts",
    "remote_environments",
    "remote_environment_metadata",
    "reusable_worktree_pool",
    "session_account_projects",
    "session_automation_runtime_reports",
];
const EXCLUDED_PREFIXES: &[&str] = &[
    "agent_merge_",
    "workspace_archive_",
    "factory_",
    "software_factor",
    "sqlite_",
    "my_copilot_",
];
const EXCLUDED_SUBSTRINGS: &[&str] = &[
    "notification_claims",
    "detach_notifications",
    "revocations",
    "_fts",
];
const DISCOVERED_TABLES: &[&str] = &["sessions", "workspaces", "projects", "worktrees"];
/// Home folders that never hold per-session state (or hold checkouts handled separately).
pub const NON_ID_HOME_DIRS: &[&str] = &[
    "logs",
    "webview2",
    "run",
    "crash-reports",
    "media-cache",
    "copilot-worktrees",
    "installed-plugins",
    "plugin-data",
    "extensions",
    "home-backgrounds",
    "pkg",
    "bin",
];

pub fn excluded_table(table: &str) -> bool {
    EXCLUDED_TABLES.contains(&table)
        || EXCLUDED_PREFIXES
            .iter()
            .any(|prefix| table.starts_with(prefix))
        || EXCLUDED_SUBSTRINGS
            .iter()
            .any(|needle| table.contains(needle))
}

pub fn skip_file(name: &str) -> bool {
    name.starts_with("inuse.") || name.ends_with(".lock")
}

#[derive(Debug, Clone)]
pub struct BackupOptions {
    pub copilot_home: PathBuf,
    /// A persistent Project's coordinator session id, any session id, or a workspace id.
    pub id: String,
    pub out: PathBuf,
    pub include_children: bool,
}

#[derive(Debug, Clone)]
pub struct BackupReport {
    pub out: PathBuf,
    pub manifest: Manifest,
}

/// Copy a Project (or one session) out of an app home into an archive directory.
/// The source `data.db` is opened read-only; nothing in the source home is written.
pub fn backup(options: &BackupOptions) -> Result<BackupReport> {
    let source = home::absolute(&options.copilot_home)?;
    let conn = sqlite::open_snapshot(&source.join("data.db"))?;
    let user_version = sqlite::user_version(&conn)?;
    let root = resolve_root(&conn, &options.id)?;
    let (sessions, workspaces) = discover(&conn, &root, options.include_children)?;
    let rows = collect_rows(&conn, &sessions, &workspaces)?;
    drop(conn);

    let mut id_names = sessions
        .union(&workspaces)
        .cloned()
        .collect::<BTreeSet<_>>();
    for table_rows in rows.values() {
        for row in table_rows {
            if let Some(Value::String(id)) = row.get("id")
                && is_uuid(id)
            {
                id_names.insert(id.clone());
            }
        }
    }
    for table in [
        "persistent_project_memory_owners",
        "persistent_project_memory_bindings",
    ] {
        for row in rows.get(table).into_iter().flatten() {
            for value in row.values() {
                if let Value::String(text) = value
                    && is_uuid(text)
                {
                    id_names.insert(text.clone());
                }
            }
        }
    }

    let out = home::absolute(&options.out)?;
    prepare_out_dir(&out)?;
    let files_root = out.join("files");
    let mut file_count = 0;
    for top in sorted_dirs(&source)? {
        let name = top.file_name().unwrap_or_default().to_string_lossy();
        if NON_ID_HOME_DIRS.contains(&name.as_ref()) {
            continue;
        }
        for child in sorted_entries(&top)? {
            let child_name = child.file_name().unwrap_or_default().to_string_lossy();
            let stem = child.file_stem().unwrap_or_default().to_string_lossy();
            if !id_names.contains(child_name.as_ref()) && !id_names.contains(stem.as_ref()) {
                continue;
            }
            let mut copy = |file: &Path| -> Result<()> {
                let file_name = file.file_name().unwrap_or_default().to_string_lossy();
                if skip_file(&file_name) {
                    return Ok(());
                }
                let dest = files_root.join(file.strip_prefix(&source)?);
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(file, &dest)
                    .with_context(|| format!("failed to copy {}", file.display()))?;
                file_count += 1;
                Ok(())
            };
            if child.is_dir() {
                walk_files(&child, &mut copy)?;
            } else if child.is_file() {
                copy(&child)?;
            }
        }
    }

    let titles = rows
        .get("sessions")
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = row.get("id")?.as_str()?.to_owned();
            Some((
                id,
                row.get("title").and_then(Value::as_str).map(str::to_owned),
            ))
        })
        .collect();
    let manifest = Manifest {
        format: FORMAT,
        created_at: chrono::Utc::now().to_rfc3339(),
        source_home: home::display(&source),
        user_version,
        root_session_id: root,
        sessions: sessions.into_iter().collect(),
        workspaces: workspaces.into_iter().collect(),
        row_counts: BTreeMap::new(),
        file_count,
        titles,
        transforms: Vec::new(),
        extra: Default::default(),
    };
    let mut archive = Archive {
        dir: out.clone(),
        manifest,
        tables: rows,
    };
    archive.save()?;
    Ok(BackupReport {
        out,
        manifest: archive.manifest,
    })
}

fn resolve_root(conn: &Connection, id: &str) -> Result<String> {
    if !fetch_in(conn, "sessions", "id", [id])?.is_empty() {
        return Ok(id.to_owned());
    }
    if let Some(session) = fetch_in(conn, "workspaces", "id", [id])?
        .first()
        .and_then(|row| row.get("session_id"))
        .and_then(Value::as_str)
    {
        return Ok(session.to_owned());
    }
    bail!("no session or workspace with id {id} in data.db")
}

fn string_values<'a>(rows: &'a [Row], column: &str) -> impl Iterator<Item = String> + 'a {
    let column = column.to_owned();
    rows.iter().filter_map(move |row| {
        row.get(&column)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

/// Root session plus (optionally) every child session/workspace linked to it, to a fixpoint.
pub fn discover(
    conn: &Connection,
    root: &str,
    children: bool,
) -> Result<(BTreeSet<String>, BTreeSet<String>)> {
    let mut sessions = BTreeSet::from([root.to_owned()]);
    let mut workspaces = BTreeSet::new();
    loop {
        let before = (sessions.len(), workspaces.len());
        workspaces.extend(string_values(
            &fetch_in(conn, "workspaces", "session_id", &sessions)?,
            "id",
        ));
        if children {
            for column in ["creator_session_id", "coordinating_creator_session_id"] {
                workspaces.extend(string_values(
                    &fetch_in(conn, "workspaces", column, &sessions)?,
                    "id",
                ));
            }
            for column in ["parent_session_id", "coordinating_creator_session_id"] {
                sessions.extend(string_values(
                    &fetch_in(conn, "chat_parent_links", column, &sessions)?,
                    "session_id",
                ));
            }
            workspaces.extend(string_values(
                &fetch_in(
                    conn,
                    "workspace_parent_links",
                    "parent_workspace_id",
                    &workspaces,
                )?,
                "child_workspace_id",
            ));
            let assignments = fetch_in(
                conn,
                "persistent_project_assignments",
                "coordinator_session_id",
                &sessions,
            )?;
            sessions.extend(string_values(&assignments, "child_session_id"));
            workspaces.extend(string_values(&assignments, "child_workspace_id"));
        }
        sessions.extend(string_values(
            &fetch_in(conn, "workspaces", "id", &workspaces)?,
            "session_id",
        ));
        sessions = string_values(&fetch_in(conn, "sessions", "id", &sessions)?, "id").collect();
        workspaces =
            string_values(&fetch_in(conn, "workspaces", "id", &workspaces)?, "id").collect();
        if (sessions.len(), workspaces.len()) == before {
            return Ok((sessions, workspaces));
        }
    }
}

fn row_key(row: &Row, pk: &[String]) -> String {
    if pk.is_empty() {
        Value::Object(row.clone()).to_string()
    } else {
        pk.iter()
            .map(|column| row.get(column).cloned().unwrap_or(Value::Null).to_string())
            .collect::<Vec<_>>()
            .join("\u{1f}")
    }
}

/// Every row that belongs to the discovered sessions/workspaces, following new row ids.
pub fn collect_rows(
    conn: &Connection,
    sessions: &BTreeSet<String>,
    workspaces: &BTreeSet<String>,
) -> Result<BTreeMap<String, Vec<Row>>> {
    let mut rows = BTreeMap::new();
    rows.insert(
        "sessions".to_owned(),
        fetch_in(conn, "sessions", "id", sessions)?,
    );
    rows.insert(
        "workspaces".to_owned(),
        fetch_in(conn, "workspaces", "id", workspaces)?,
    );
    let mut ids = sessions.union(workspaces).cloned().collect::<BTreeSet<_>>();
    let all_tables = sqlite::tables(conn)?;
    let scan = all_tables
        .iter()
        .filter(|table| {
            !excluded_table(table)
                && !DISCOVERED_TABLES.contains(&table.as_str())
                && !table.starts_with("project_")
        })
        .cloned()
        .collect::<Vec<_>>();
    let mut shapes = BTreeMap::new();
    for table in &scan {
        let columns = sqlite::columns(conn, table)?;
        let mut pk = columns
            .iter()
            .filter(|column| column.pk > 0)
            .collect::<Vec<_>>();
        pk.sort_by_key(|column| column.pk);
        let pk = pk
            .into_iter()
            .map(|column| column.name.clone())
            .collect::<Vec<_>>();
        let text = columns
            .iter()
            .filter(|column| column.is_text())
            .map(|column| column.name.clone())
            .collect::<Vec<_>>();
        shapes.insert(table.clone(), (pk, text));
    }
    let mut seen: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut changed = true;
    while changed {
        changed = false;
        for table in &scan {
            let (pk, text_columns) = &shapes[table];
            for column in text_columns {
                for row in fetch_in(conn, table, column, &ids)? {
                    if !seen
                        .entry(table.clone())
                        .or_default()
                        .insert(row_key(&row, pk))
                    {
                        continue;
                    }
                    if let Some(Value::String(id)) = row.get("id")
                        && is_uuid(id)
                        && ids.insert(id.clone())
                    {
                        changed = true;
                    }
                    rows.entry(table.clone()).or_insert_with(Vec::new).push(row);
                }
            }
        }
    }

    let owners = rows
        .get("persistent_project_memory_bindings")
        .map(|bindings| string_values(bindings, "owner_id").collect::<BTreeSet<_>>())
        .unwrap_or_default();
    if !owners.is_empty() {
        rows.insert(
            "persistent_project_memory_owners".to_owned(),
            fetch_in(conn, "persistent_project_memory_owners", "id", &owners)?,
        );
    }
    let worktree_ids = string_values(&rows["workspaces"], "worktree_id").collect::<BTreeSet<_>>();
    let worktrees = fetch_in(conn, "worktrees", "id", &worktree_ids)?;
    let mut project_ids = string_values(&rows["workspaces"], "project_id")
        .chain(string_values(&worktrees, "project_id"))
        .collect::<BTreeSet<_>>();
    let mut projects = fetch_in(conn, "projects", "id", &project_ids)?;
    for project in fetch_in(conn, "projects", "agent_owner_session_id", sessions)? {
        if let Some(id) = project.get("id").and_then(Value::as_str)
            && project_ids.insert(id.to_owned())
        {
            projects.push(project);
        }
    }
    rows.insert("worktrees".to_owned(), worktrees);

    for table in all_tables
        .iter()
        .filter(|table| table.starts_with("project_") && !excluded_table(table))
    {
        let mut got = fetch_in(conn, table, "project_id", &project_ids)?;
        got.extend(fetch_in(conn, table, "session_id", sessions)?);
        got.extend(fetch_in(conn, table, "coordinator_session_id", sessions)?);
        let mut unique = BTreeMap::new();
        for row in got {
            unique.insert(Value::Object(row.clone()).to_string(), row);
        }
        let kept = unique
            .into_values()
            .filter(|row| {
                ["session_id", "coordinator_session_id"]
                    .iter()
                    .all(|column| match row.get(*column).and_then(Value::as_str) {
                        Some(value) if !value.is_empty() => sessions.contains(value),
                        _ => true,
                    })
            })
            .collect::<Vec<_>>();
        if !kept.is_empty() {
            rows.insert(table.clone(), kept);
        }
    }
    let extra = rows
        .iter()
        .filter(|(table, _)| table.starts_with("project_"))
        .flat_map(|(_, table_rows)| string_values(table_rows, "project_id"))
        .filter(|id| !project_ids.contains(id))
        .collect::<BTreeSet<_>>();
    projects.extend(fetch_in(conn, "projects", "id", &extra)?);
    rows.insert("projects".to_owned(), projects);
    rows.retain(|_, table_rows| !table_rows.is_empty());
    Ok(rows)
}

fn sorted_entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort();
    Ok(entries)
}

fn sorted_dirs(dir: &Path) -> Result<Vec<PathBuf>> {
    Ok(sorted_entries(dir)?
        .into_iter()
        .filter(|path| path.is_dir())
        .collect())
}
