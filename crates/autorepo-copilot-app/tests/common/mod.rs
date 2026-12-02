//! Synthetic Copilot app home used by the integration tests. Nothing here comes from a real home.
#![allow(dead_code)]

use std::{
    fs,
    path::{Path, PathBuf},
};

use rusqlite::Connection;

pub const VERSION: i64 = 231;
pub const ROOT: &str = "11111111-1111-4111-8111-111111111111";
pub const CHILD: &str = "22222222-2222-4222-8222-222222222222";
pub const CHAT: &str = "33333333-3333-4333-8333-333333333333";
pub const OTHER: &str = "44444444-4444-4444-8444-444444444444";
pub const ROOT_WS: &str = "aaaaaaaa-0000-4000-8000-000000000001";
pub const CHILD_WS: &str = "aaaaaaaa-0000-4000-8000-000000000002";
pub const OTHER_WS: &str = "aaaaaaaa-0000-4000-8000-000000000004";
pub const PROJECT: &str = "bbbbbbbb-0000-4000-8000-000000000001";
pub const WORKTREE: &str = "cccccccc-0000-4000-8000-000000000001";
pub const AUTOMATION: &str = "dddddddd-0000-4000-8000-000000000001";
pub const FIRST_PROMPT: &str = "Plan the Waypoint travel assistant rollout";
// Synthetic token-shaped string, split so secret scanners don't flag the source.
pub const SECRET: &str = concat!("gh", "p_", "abcdefghijklmnopqrstuvwxyz0123456789AB");

const SCHEMA: &str = r#"
create table accounts (id text primary key, token text);
create table projects (
  id text primary key, name text, main_repo_path text, github_owner text, github_repo text,
  container_kind text, agent_owner_session_id text
);
create table worktrees (
  id text primary key, project_id text not null references projects(id), path text unique,
  branch text, base_branch text, created_at text
);
create table sessions (
  id text primary key, title text, title_source text, is_running integer, provider_id text,
  execution_location text, archived_at text, created_at text
);
create table workspaces (
  id text primary key, session_id text references sessions(id), name text, name_source text,
  project_id text references projects(id), worktree_id text references worktrees(id),
  creator_session_id text, coordinating_creator_session_id text, host_id text,
  pr_url text unique, archived_at text, provisional integer
);
create table persistent_projects (session_id text primary key references sessions(id), onboarding_state text);
create table persistent_project_assignments (
  id text primary key, coordinator_session_id text, child_session_id text, child_workspace_id text
);
create table chat_parent_links (session_id text primary key references sessions(id), parent_session_id text);
create table session_automations (
  id text primary key, owner_session_id text references sessions(id), name text, prompt text, paused_at text
);
create table activity_items (id integer primary key, session_id text, kind text, payload text);
create table session_open_canvases (session_id text, instance_id text, canvas_id text, primary key (session_id, instance_id));
"#;

pub fn create_db(path: &Path, version: i64) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    conn.pragma_update(None, "user_version", version).unwrap();
    conn
}

/// A target home: same schema, no rows.
pub fn empty_home(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    create_db(&dir.join("data.db"), VERSION);
    dunce(dir)
}

fn dunce(dir: &Path) -> PathBuf {
    let path = dir.canonicalize().unwrap();
    let text = path.to_string_lossy();
    PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned())
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn json(text: &str) -> String {
    serde_json::to_string(text).unwrap()
}

fn events(session: &str, prompts: &[&str], home: &str) -> String {
    let mut lines = vec![format!(
        r#"{{"id":"e0-{session}","parentId":null,"timestamp":"2026-11-01T00:00:00Z","type":"session.start","data":{{"cwd":{}}}}}"#,
        json(home)
    )];
    let mut parent = format!("e0-{session}");
    for (turn, prompt) in prompts.iter().enumerate() {
        let user = format!("u{turn}-{session}");
        let tool = format!("t{turn}-{session}");
        let reply = format!("a{turn}-{session}");
        lines.push(format!(
            r#"{{"id":"{user}","parentId":"{parent}","timestamp":"2026-11-01T00:0{turn}:00Z","type":"user.message","data":{{"content":{},"transformedContent":{}}}}}"#,
            json(prompt),
            json(&format!("<ctx/>{prompt}"))
        ));
        lines.push(format!(
            r#"{{"id":"{tool}","parentId":"{user}","timestamp":"2026-11-01T00:0{turn}:10Z","type":"tool.execution_complete","data":{{"result":{{"content":"{}"}}}}}}"#,
            "x".repeat(50)
        ));
        lines.push(format!(
            r#"{{"id":"{reply}","parentId":"{tool}","timestamp":"2026-11-01T00:0{turn}:20Z","type":"assistant.message","data":{{"content":"done {turn}"}}}}"#
        ));
        parent = reply;
    }
    lines.join("\n") + "\n"
}

/// A source home with a persistent Project (root), a child coding session with a worktree, a
/// child chat, and one unrelated session that must not be captured.
pub fn source_home(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let dir = dunce(dir);
    let home = dir.to_string_lossy().to_string();
    let worktree_path = dir.join("copilot-worktrees").join("demo").join("feature");
    let conn = create_db(&dir.join("data.db"), VERSION);
    let exec = |sql: &str, params: &[&dyn rusqlite::ToSql]| {
        conn.execute(sql, params).unwrap();
    };
    exec("insert into accounts values ('acct', ?1)", &[&SECRET]);
    exec(
        "insert into projects values (?1, 'demo', ?2, 'octo', 'demo', 'repository', ?3)",
        &[
            &PROJECT,
            &dir.join("repos").join("demo").to_string_lossy().to_string(),
            &ROOT,
        ],
    );
    exec(
        "insert into worktrees values (?1, ?2, ?3, 'feature/x', 'main', '2026-11-01')",
        &[
            &WORKTREE,
            &PROJECT,
            &worktree_path.to_string_lossy().to_string(),
        ],
    );
    for (id, title, running, location) in [
        (ROOT, "Waypoint", 1, "local"),
        (CHILD, "Build the agent", 0, "cloud"),
        (CHAT, "Research chat", 0, "local"),
        (OTHER, "Unrelated", 0, "local"),
    ] {
        exec(
            "insert into sessions values (?1, ?2, 'auto', ?3, 'prov', ?4, null, '2026-11-01')",
            &[&id, &title, &running, &location],
        );
    }
    exec(
        "insert into workspaces values (?1, ?2, 'Waypoint', 'auto', ?3, null, null, null, 'local', null, null, 0)",
        &[&ROOT_WS, &ROOT, &PROJECT],
    );
    exec(
        "insert into workspaces values (?1, ?2, 'Build', 'auto', ?3, ?4, ?5, null, 'remote-1', 'https://github.com/octo/demo/pull/7', null, 0)",
        &[&CHILD_WS, &CHILD, &PROJECT, &WORKTREE, &ROOT],
    );
    exec(
        "insert into workspaces values (?1, ?2, 'Other', 'auto', ?3, null, null, null, 'local', null, null, 0)",
        &[&OTHER_WS, &OTHER, &PROJECT],
    );
    exec(
        "insert into persistent_projects values (?1, 'done')",
        &[&ROOT],
    );
    exec(
        "insert into persistent_project_assignments values ('asg-1', ?1, ?2, ?3)",
        &[&ROOT, &CHILD, &CHILD_WS],
    );
    exec(
        "insert into chat_parent_links values (?1, ?2)",
        &[&CHAT, &ROOT],
    );
    exec(
        "insert into session_automations values (?1, ?2, 'Nightly check', 'check the build', null)",
        &[&AUTOMATION, &ROOT],
    );
    exec(
        "insert into activity_items (session_id, kind, payload) values (?1, 'needs_input', ?2)",
        &[&ROOT, &format!(r#"{{"prompt":"{FIRST_PROMPT}"}}"#)],
    );
    exec(
        "insert into session_open_canvases values (?1, 'browser-1', 'browser')",
        &[&ROOT],
    );
    drop(conn);

    let state = dir.join("session-state");
    write(
        &state.join(ROOT).join("workspace.yaml"),
        &format!(
            "id: {ROOT}\ncwd: {home}\nname: Waypoint\nuser_named: false\nsummary: {FIRST_PROMPT}\nmc_task_id: task-1\nmc_session_id: mc-1\n"
        ),
    );
    write(
        &state.join(ROOT).join("events.jsonl"),
        &events(ROOT, &[FIRST_PROMPT, "add tests", "ship it"], &home),
    );
    write(
        &state.join(ROOT).join("files").join("notes.md"),
        &format!("Library note. token {SECRET} at {home}\\repos\\demo\n"),
    );
    write(&state.join(ROOT).join("inuse.123.lock"), "");
    write(
        &state.join(CHILD).join("workspace.yaml"),
        &format!(
            "id: {CHILD}\ncwd: {}\nname: Build\n",
            worktree_path.display()
        ),
    );
    write(
        &state.join(CHILD).join("events.jsonl"),
        &events(CHILD, &["build it"], &home),
    );
    write(
        &state.join(CHAT).join("workspace.yaml"),
        &format!("id: {CHAT}\ncwd: {home}\\chats\\{CHAT}\nname: Research chat\n"),
    );
    write(
        &state.join(CHAT).join("events.jsonl"),
        &events(CHAT, &["research"], &home),
    );
    write(
        &state.join(OTHER).join("events.jsonl"),
        &events(OTHER, &["other"], &home),
    );
    write(&dir.join("logs").join("app.log"), "log");
    dir
}

pub fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

/// Every file under `dir` with its bytes, for before/after comparisons.
pub fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push((path.clone(), fs::read(&path).unwrap()));
            }
        }
    }
    out.sort();
    out
}
