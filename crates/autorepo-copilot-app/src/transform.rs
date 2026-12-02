use std::{
    collections::{BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    archive::{Archive, copy_dir, is_text_path, prepare_out_dir},
    home, sqlite,
};

pub const TRIM_MARKER: &str = "\n[trimmed for demo]";
pub const REDACTED: &str = "[REDACTED]";

/// A rules file: `schema: 1` and an ordered list of `rules`, each tagged by `op`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RuleSet {
    pub schema: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub rules: Vec<Rule>,
}

impl RuleSet {
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("failed to read rules {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("invalid rules file {}", path.display()))
    }

    /// Parse YAML or JSON (JSON is valid YAML).
    pub fn parse(text: &str) -> Result<Self> {
        let rules: Self = serde_yaml::from_str(text)?;
        if rules.schema != 1 {
            bail!("unsupported rules schema {} (expected 1)", rules.schema);
        }
        Ok(rules)
    }
}

/// Picks a session: `root`, a session id, or `{ title: "..." }` (exact match).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum Selector {
    Title { title: String },
    Id(String),
}

impl Default for Selector {
    fn default() -> Self {
        Self::Id("root".to_owned())
    }
}

impl Selector {
    pub fn resolve(&self, archive: &Archive) -> Result<String> {
        let manifest = &archive.manifest;
        match self {
            Self::Id(id) if id == "root" => Ok(manifest.root_session_id.clone()),
            Self::Id(id) => {
                if manifest.sessions.iter().any(|session| session == id) {
                    Ok(id.clone())
                } else {
                    bail!("session {id} is not in this archive")
                }
            }
            Self::Title { title } => {
                let hits = manifest
                    .sessions
                    .iter()
                    .filter(|id| session_title(archive, id).as_deref() == Some(title.as_str()))
                    .collect::<Vec<_>>();
                match hits.as_slice() {
                    [one] => Ok((*one).clone()),
                    [] => bail!("no session titled {title:?} in this archive"),
                    _ => bail!("{} sessions are titled {title:?}; use an id", hits.len()),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Rule {
    /// Rename the root Project (its coordinator session and workspace).
    RenameProject {
        title: String,
    },
    RenameSession {
        session: Selector,
        title: String,
    },
    /// Remove sessions (and their workspaces, rows, and files). The root cannot be dropped.
    DropSessions {
        sessions: Vec<Selector>,
    },
    /// Replace the first user prompt of a session (default: root) and its copies in metadata.
    ReplaceFirstUserMessage {
        #[serde(default)]
        session: Selector,
        text: String,
    },
    /// Remove user turns `from..=to` (1-based; `to` defaults to the last turn).
    DropTurns {
        session: Selector,
        from: usize,
        #[serde(default)]
        to: Option<usize>,
    },
    /// Shorten tool results longer than `max_chars` (all sessions unless `session` is set).
    TrimToolResults {
        max_chars: usize,
        #[serde(default)]
        session: Option<Selector>,
    },
    /// Replace text in rows, titles, and text files. `regex: true` treats `find` as a regex.
    ReplaceText {
        find: String,
        replace: String,
        #[serde(default)]
        regex: bool,
    },
    /// Replace common token shapes (GitHub, OpenAI-style, AWS, Slack, bearer, JWT).
    RedactSecrets,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransformReport {
    pub out: PathBuf,
    pub applied: Vec<String>,
    pub sessions: usize,
    pub file_count: usize,
}

/// Copy `input` to `out` and apply `rules` to the copy. `input` is never modified.
pub fn transform(input: &Path, rules: &RuleSet, out: &Path) -> Result<TransformReport> {
    let input = home::absolute(input)?;
    let out = home::absolute(out)?;
    if home::same_path(&input, &out) || out.starts_with(&input) {
        bail!("--out must be a new directory outside the input archive");
    }
    Archive::load(&input)?;
    prepare_out_dir(&out)?;
    copy_dir(&input, &out)?;
    let result = apply_rules(&out, rules);
    if result.is_err() {
        let _ = fs::remove_dir_all(&out);
    }
    let (applied, archive) = result?;
    Ok(TransformReport {
        out,
        applied,
        sessions: archive.manifest.sessions.len(),
        file_count: archive.manifest.file_count,
    })
}

fn apply_rules(dir: &Path, rules: &RuleSet) -> Result<(Vec<String>, Archive)> {
    let mut archive = Archive::load(dir)?;
    let mut applied = Vec::new();
    for (index, rule) in rules.rules.iter().enumerate() {
        let message =
            apply(&mut archive, rule).with_context(|| format!("rule {} failed", index + 1))?;
        applied.push(message);
    }
    let mut record = serde_json::to_value(rules)?;
    if let Value::Object(map) = &mut record {
        map.insert(
            "applied_at".to_owned(),
            Value::String(chrono::Utc::now().to_rfc3339()),
        );
    }
    archive.manifest.transforms.push(record);
    archive.save()?;
    Ok((applied, archive))
}

pub fn apply(archive: &mut Archive, rule: &Rule) -> Result<String> {
    match rule {
        Rule::RenameProject { title } => {
            let root = archive.manifest.root_session_id.clone();
            rename_session(archive, &root, title)?;
            Ok(format!("renamed Project to {title:?}"))
        }
        Rule::RenameSession { session, title } => {
            let id = session.resolve(archive)?;
            rename_session(archive, &id, title)?;
            Ok(format!("renamed session {id} to {title:?}"))
        }
        Rule::DropSessions { sessions } => {
            let ids = sessions
                .iter()
                .map(|selector| selector.resolve(archive))
                .collect::<Result<BTreeSet<_>>>()?;
            drop_sessions(archive, &ids)
        }
        Rule::ReplaceFirstUserMessage { session, text } => {
            let id = session.resolve(archive)?;
            replace_first_user_message(archive, &id, text)
        }
        Rule::DropTurns { session, from, to } => {
            let id = session.resolve(archive)?;
            drop_turns(archive, &id, *from, *to)
        }
        Rule::TrimToolResults { max_chars, session } => {
            let ids = match session {
                Some(selector) => vec![selector.resolve(archive)?],
                None => archive.manifest.sessions.clone(),
            };
            let mut trimmed = 0;
            for id in ids {
                trimmed += trim_tool_results(archive, &id, *max_chars)?;
            }
            Ok(format!(
                "trimmed {trimmed} tool result(s) to {max_chars} chars"
            ))
        }
        Rule::ReplaceText {
            find,
            replace,
            regex,
        } => {
            let count = if *regex {
                let pattern = Regex::new(find).with_context(|| format!("invalid regex {find}"))?;
                replace_everywhere(archive, &|text: &str| {
                    pattern
                        .is_match(text)
                        .then(|| pattern.replace_all(text, replace.as_str()).into_owned())
                })?
            } else {
                if find.is_empty() {
                    bail!("replace_text: find must not be empty");
                }
                let escaped = (json_escape(find), json_escape(replace));
                replace_everywhere(archive, &|text: &str| {
                    let mut changed = false;
                    let mut out = text.to_owned();
                    if out.contains(find.as_str()) {
                        out = out.replace(find.as_str(), replace);
                        changed = true;
                    }
                    if escaped.0 != *find && out.contains(escaped.0.as_str()) {
                        out = out.replace(escaped.0.as_str(), &escaped.1);
                        changed = true;
                    }
                    changed.then_some(out)
                })?
            };
            Ok(format!("replaced text in {count} place(s)"))
        }
        Rule::RedactSecrets => {
            let patterns = secret_patterns();
            let count = replace_everywhere(archive, &|text: &str| {
                let mut out = std::borrow::Cow::Borrowed(text);
                for pattern in &patterns {
                    if pattern.is_match(&out) {
                        out = std::borrow::Cow::Owned(
                            pattern.replace_all(&out, REDACTED).into_owned(),
                        );
                    }
                }
                match out {
                    std::borrow::Cow::Owned(text) => Some(text),
                    std::borrow::Cow::Borrowed(_) => None,
                }
            })?;
            Ok(format!("redacted secrets in {count} place(s)"))
        }
    }
}

pub fn secret_patterns() -> Vec<Regex> {
    [
        r"\bgh[pousr]_[A-Za-z0-9]{36,}",
        r"\bgithub_pat_[A-Za-z0-9_]{22,}",
        r"\bsk-(?:proj-|ant-)?[A-Za-z0-9_-]{20,}",
        r"\bAKIA[0-9A-Z]{16}\b",
        r"\bxox[baprs]-[A-Za-z0-9-]{10,}",
        r"(?i)\bbearer\s+[A-Za-z0-9._~+/-]{20,}=*",
        r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
    ]
    .iter()
    .map(|pattern| Regex::new(pattern).expect("valid secret pattern"))
    .collect()
}

fn json_escape(text: &str) -> String {
    let quoted = Value::String(text.to_owned()).to_string();
    quoted[1..quoted.len() - 1].to_owned()
}

fn text_of(row: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    row.get(key).and_then(Value::as_str).map(str::to_owned)
}

pub fn session_title(archive: &Archive, id: &str) -> Option<String> {
    archive
        .rows("sessions")
        .iter()
        .find(|row| text_of(row, "id").as_deref() == Some(id))
        .and_then(|row| text_of(row, "title"))
        .or_else(|| archive.manifest.titles.get(id).cloned().flatten())
}

fn session_file(archive: &Archive, id: &str, name: &str) -> PathBuf {
    archive
        .files_dir()
        .join("session-state")
        .join(id)
        .join(name)
}

fn rename_session(archive: &mut Archive, id: &str, title: &str) -> Result<()> {
    let mut found = false;
    for row in archive.tables.entry("sessions".to_owned()).or_default() {
        if text_of(row, "id").as_deref() == Some(id) {
            row.insert("title".to_owned(), Value::String(title.to_owned()));
            if row.contains_key("title_source") {
                row.insert("title_source".to_owned(), Value::String("user".to_owned()));
            }
            found = true;
        }
    }
    if !found {
        bail!("session {id} has no row in this archive");
    }
    for row in archive.tables.entry("workspaces".to_owned()).or_default() {
        if text_of(row, "session_id").as_deref() == Some(id) {
            if row.contains_key("name") {
                row.insert("name".to_owned(), Value::String(title.to_owned()));
            }
            if row.contains_key("name_source") {
                row.insert("name_source".to_owned(), Value::String("user".to_owned()));
            }
        }
    }
    archive
        .manifest
        .titles
        .insert(id.to_owned(), Some(title.to_owned()));
    let yaml = session_file(archive, id, "workspace.yaml");
    if yaml.is_file() {
        let quoted = serde_yaml::to_string(title)?.trim_end().to_owned();
        let mut named = false;
        let mut lines = fs::read_to_string(&yaml)?
            .lines()
            .map(|line| {
                if line.starts_with("name:") {
                    named = true;
                    format!("name: {quoted}")
                } else if line.starts_with("user_named:") {
                    "user_named: true".to_owned()
                } else {
                    line.to_owned()
                }
            })
            .collect::<Vec<_>>();
        if !named {
            lines.push(format!("name: {quoted}"));
        }
        fs::write(&yaml, lines.join("\n") + "\n")?;
    }
    Ok(())
}

fn drop_sessions(archive: &mut Archive, ids: &BTreeSet<String>) -> Result<String> {
    if ids.contains(&archive.manifest.root_session_id) {
        bail!("drop_sessions cannot drop the root Project session");
    }
    let mut dropped = ids.clone();
    for row in archive.rows("workspaces") {
        if let Some(session) = text_of(row, "session_id")
            && ids.contains(&session)
            && let Some(workspace) = text_of(row, "id")
        {
            dropped.insert(workspace);
        }
    }
    let mut removed_rows = 0;
    for rows in archive.tables.values_mut() {
        let before = rows.len();
        rows.retain(|row| {
            !row.values()
                .any(|value| value.as_str().is_some_and(|text| dropped.contains(text)))
        });
        removed_rows += before - rows.len();
    }
    let live_worktrees = archive
        .rows("workspaces")
        .iter()
        .filter_map(|row| text_of(row, "worktree_id"))
        .collect::<BTreeSet<_>>();
    if let Some(worktrees) = archive.tables.get_mut("worktrees") {
        let before = worktrees.len();
        worktrees.retain(|row| text_of(row, "id").is_some_and(|id| live_worktrees.contains(&id)));
        removed_rows += before - worktrees.len();
    }
    let manifest = &mut archive.manifest;
    manifest.sessions.retain(|id| !dropped.contains(id));
    manifest.workspaces.retain(|id| !dropped.contains(id));
    manifest.titles.retain(|id, _| !dropped.contains(id));
    let mut removed_files = 0;
    for relative in archive.file_paths()? {
        if relative
            .split('/')
            .any(|part| dropped.iter().any(|id| part.contains(id.as_str())))
        {
            fs::remove_file(archive.file_path(&relative))?;
            removed_files += 1;
        }
    }
    remove_empty_dirs(&archive.files_dir())?;
    Ok(format!(
        "dropped {} session(s): {removed_rows} row(s), {removed_files} file(s)",
        ids.len()
    ))
}

fn remove_empty_dirs(dir: &Path) -> Result<bool> {
    if !dir.is_dir() {
        return Ok(false);
    }
    let mut empty = true;
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            if !remove_empty_dirs(&path)? {
                empty = false;
            }
        } else {
            empty = false;
        }
    }
    if empty {
        fs::remove_dir(dir)?;
    }
    Ok(empty)
}

/// Read a JSONL file, let `edit` change parsed events, and write back only the changed lines
/// (unchanged lines keep their exact bytes and key order).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Edit {
    Keep,
    Changed,
    Delete,
}

fn edit_jsonl(path: &Path, mut edit: impl FnMut(usize, &str, &mut Value) -> Edit) -> Result<usize> {
    let text =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let mut out = String::with_capacity(text.len());
    let mut changed = 0;
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let mut event: Value = match serde_json::from_str(line) {
            Ok(event) => event,
            Err(_) => {
                out.push_str(line);
                out.push('\n');
                continue;
            }
        };
        match edit(index, line, &mut event) {
            Edit::Delete => changed += 1,
            Edit::Changed => {
                out.push_str(&serde_json::to_string(&event)?);
                out.push('\n');
                changed += 1;
            }
            Edit::Keep => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    if changed > 0 {
        fs::write(path, out)?;
    }
    Ok(changed)
}

fn events_path(archive: &Archive, id: &str) -> Result<PathBuf> {
    let path = session_file(archive, id, "events.jsonl");
    if !path.is_file() {
        bail!("session {id} has no events.jsonl in this archive");
    }
    Ok(path)
}

fn is_user_message(event: &Value) -> bool {
    event.get("type").and_then(Value::as_str) == Some("user.message")
}

fn replace_first_user_message(archive: &mut Archive, id: &str, text: &str) -> Result<String> {
    let path = events_path(archive, id)?;
    let mut old = None;
    edit_jsonl(&path, |_, line, event| {
        if old.is_some() || !line.contains("user.message") || !is_user_message(event) {
            return Edit::Keep;
        }
        let Some(data) = event.get_mut("data").and_then(Value::as_object_mut) else {
            return Edit::Keep;
        };
        let previous = data
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        data.insert("content".to_owned(), Value::String(text.to_owned()));
        let transformed = match data.get("transformedContent").and_then(Value::as_str) {
            Some(current) if !previous.is_empty() && current.contains(&previous) => {
                current.replacen(&previous, text, 1)
            }
            _ => text.to_owned(),
        };
        if data.contains_key("transformedContent") {
            data.insert("transformedContent".to_owned(), Value::String(transformed));
        }
        old = Some(previous);
        Edit::Changed
    })?;
    let Some(old) = old else {
        bail!("session {id} has no user.message event");
    };
    let mut copies = 0;
    if old.chars().count() >= 8 && old != text {
        for rows in archive.tables.values_mut() {
            for row in rows.iter_mut() {
                if !row.values().any(|value| value.as_str() == Some(id)) {
                    continue;
                }
                for value in row.values_mut() {
                    if let Value::String(current) = value
                        && current.contains(&old)
                    {
                        *current = current.replace(&old, text);
                        copies += 1;
                    }
                }
            }
        }
        let yaml = session_file(archive, id, "workspace.yaml");
        if yaml.is_file() {
            let current = fs::read_to_string(&yaml)?;
            if current.contains(&old) {
                fs::write(&yaml, current.replace(&old, text))?;
                copies += 1;
            }
        }
        let folder = archive.files_dir().join("session-state").join(id);
        if folder.is_dir() {
            let mut dbs = Vec::new();
            crate::archive::walk_files(&folder, &mut |file| {
                if file.extension().and_then(|ext| ext.to_str()) == Some("db") {
                    dbs.push(file.to_path_buf());
                }
                Ok(())
            })?;
            for db in dbs {
                copies += replace_in_db(&db, &old, text)?;
            }
        }
    }
    Ok(format!(
        "replaced first user message of {id} ({copies} metadata copy/copies updated)"
    ))
}

fn replace_in_db(path: &Path, old: &str, new: &str) -> Result<usize> {
    let conn = rusqlite::Connection::open(path)?;
    let mut changed = 0;
    for table in sqlite::tables(&conn)? {
        if table.starts_with("sqlite_") {
            continue;
        }
        for column in sqlite::columns(&conn, &table)? {
            if !column.is_text() {
                continue;
            }
            let name = sqlite::quote(&column.name);
            let sql = format!(
                "UPDATE {} SET {name} = replace({name}, ?1, ?2) WHERE instr({name}, ?1) > 0",
                sqlite::quote(&table)
            );
            changed += conn.execute(&sql, [old, new]).unwrap_or(0);
        }
    }
    Ok(changed)
}

fn drop_turns(archive: &mut Archive, id: &str, from: usize, to: Option<usize>) -> Result<String> {
    if from == 0 {
        bail!("drop_turns: from is 1-based");
    }
    let path = events_path(archive, id)?;
    let text = fs::read_to_string(&path)?;
    let mut turn = 0;
    let mut turns = Vec::new();
    for line in text.lines() {
        if line.contains("user.message")
            && serde_json::from_str::<Value>(line).is_ok_and(|event| is_user_message(&event))
        {
            turn += 1;
        }
        turns.push(turn);
    }
    let total = turn;
    let to = to.unwrap_or(total);
    if from > total || to < from {
        bail!("drop_turns: session {id} has {total} turn(s); cannot drop {from}..={to}");
    }
    let mut parents: HashMap<String, Option<String>> = HashMap::new();
    for (index, line) in text.lines().enumerate() {
        if (from..=to).contains(&turns[index])
            && let Ok(event) = serde_json::from_str::<Value>(line)
            && let Some(event_id) = event.get("id").and_then(Value::as_str)
        {
            parents.insert(
                event_id.to_owned(),
                event
                    .get("parentId")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            );
        }
    }
    let survivor = |mut parent: Option<String>| {
        let mut hops = 0;
        while let Some(current) = parent.clone() {
            match parents.get(&current) {
                Some(next) if hops < parents.len() => {
                    parent = next.clone();
                    hops += 1;
                }
                _ => break,
            }
        }
        parent
    };
    edit_jsonl(&path, |index, _, event| {
        if (from..=to).contains(&turns[index]) {
            return Edit::Delete;
        }
        let Some(parent) = event.get("parentId").and_then(Value::as_str) else {
            return Edit::Keep;
        };
        if !parents.contains_key(parent) {
            return Edit::Keep;
        }
        let parent = survivor(Some(parent.to_owned()));
        let Some(map) = event.as_object_mut() else {
            return Edit::Keep;
        };
        map.insert(
            "parentId".to_owned(),
            parent.map(Value::String).unwrap_or(Value::Null),
        );
        Edit::Changed
    })?;
    Ok(format!("dropped turns {from}..={to} of {total} from {id}"))
}

fn trim_tool_results(archive: &mut Archive, id: &str, max_chars: usize) -> Result<usize> {
    let path = session_file(archive, id, "events.jsonl");
    if !path.is_file() {
        return Ok(0);
    }
    edit_jsonl(&path, |_, line, event| {
        if !line.contains("\"result\"") {
            return Edit::Keep;
        }
        let Some(result) = event
            .get_mut("data")
            .and_then(|data| data.get_mut("result"))
            .and_then(Value::as_object_mut)
        else {
            return Edit::Keep;
        };
        let mut changed = false;
        for key in ["content", "detailedContent"] {
            if let Some(Value::String(content)) = result.get_mut(key)
                && let Some((cut, _)) = content.char_indices().nth(max_chars)
            {
                content.truncate(cut);
                content.push_str(TRIM_MARKER);
                changed = true;
            }
        }
        if changed { Edit::Changed } else { Edit::Keep }
    })
}

/// Apply `edit` to every row string, title, and UTF-8 text file. Returns how many changed.
fn replace_everywhere(
    archive: &mut Archive,
    edit: &dyn Fn(&str) -> Option<String>,
) -> Result<usize> {
    let mut count = 0;
    for rows in archive.tables.values_mut() {
        for row in rows.iter_mut() {
            for value in row.values_mut() {
                if let Value::String(text) = value
                    && let Some(next) = edit(text)
                {
                    *text = next;
                    count += 1;
                }
            }
        }
    }
    for title in archive.manifest.titles.values_mut().flatten() {
        if let Some(next) = edit(title) {
            *title = next;
            count += 1;
        }
    }
    for relative in archive.file_paths()? {
        if !is_text_path(&relative) {
            continue;
        }
        let path = archive.file_path(&relative);
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        if let Some(next) = edit(&text) {
            fs::write(&path, next)?;
            count += 1;
        }
    }
    Ok(count)
}
