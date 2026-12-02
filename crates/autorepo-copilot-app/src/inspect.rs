use std::path::Path;

use anyhow::Result;
use serde::Serialize;
use serde_json::Value;

use crate::archive::Archive;

#[derive(Debug, Clone, Serialize)]
pub struct Inspection {
    pub archive: String,
    pub created_at: String,
    pub source_home: String,
    pub user_version: i64,
    pub root_session_id: String,
    pub sessions: Vec<SessionSummary>,
    pub workspaces: usize,
    pub automations: Vec<AutomationSummary>,
    pub worktrees: Vec<WorktreeSummary>,
    pub row_counts: std::collections::BTreeMap<String, usize>,
    pub file_count: usize,
    pub transforms: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionSummary {
    pub id: String,
    pub title: Option<String>,
    pub root: bool,
    pub persistent_project: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AutomationSummary {
    pub id: String,
    pub session_id: Option<String>,
    pub name: Option<String>,
    pub paused: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreeSummary {
    pub path: Option<String>,
    pub branch: Option<String>,
}

fn text(row: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    row.get(key).and_then(Value::as_str).map(str::to_owned)
}

pub fn inspect(path: &Path) -> Result<Inspection> {
    let archive = Archive::load(path)?;
    let manifest = &archive.manifest;
    let projects = archive
        .rows("persistent_projects")
        .iter()
        .filter_map(|row| text(row, "session_id"))
        .collect::<std::collections::BTreeSet<_>>();
    let mut sessions = manifest
        .sessions
        .iter()
        .map(|id| SessionSummary {
            id: id.clone(),
            title: archive
                .rows("sessions")
                .iter()
                .find(|row| text(row, "id").as_deref() == Some(id))
                .and_then(|row| text(row, "title"))
                .or_else(|| manifest.titles.get(id).cloned().flatten()),
            root: *id == manifest.root_session_id,
            persistent_project: projects.contains(id),
        })
        .collect::<Vec<_>>();
    sessions.sort_by_key(|session| !session.root);
    Ok(Inspection {
        archive: path.display().to_string(),
        created_at: manifest.created_at.clone(),
        source_home: manifest.source_home.clone(),
        user_version: manifest.user_version,
        root_session_id: manifest.root_session_id.clone(),
        sessions,
        workspaces: manifest.workspaces.len(),
        automations: archive
            .rows("session_automations")
            .iter()
            .map(|row| AutomationSummary {
                id: text(row, "id").unwrap_or_default(),
                session_id: text(row, "session_id"),
                name: text(row, "name"),
                paused: row.get("paused_at").is_some_and(|value| !value.is_null()),
            })
            .collect(),
        worktrees: archive
            .rows("worktrees")
            .iter()
            .map(|row| WorktreeSummary {
                path: text(row, "path"),
                branch: text(row, "branch"),
            })
            .collect(),
        row_counts: manifest.row_counts.clone(),
        file_count: archive.file_paths()?.len(),
        transforms: manifest.transforms.len(),
    })
}
