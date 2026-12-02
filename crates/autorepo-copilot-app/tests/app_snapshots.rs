mod common;

use std::{cell::Cell, fs, path::Path, process::Command};

use autorepo_copilot_app::{
    BackupOptions, Hooks, MaterializeOptions, ResetOptions, RestoreOptions, RuleSet, backup, codes,
    inspect, materialize, reset, restore, transform,
};
use common::*;
use rusqlite::Connection;
use tempfile::TempDir;

fn take(home: &Path, out: &Path) -> autorepo_copilot_app::BackupReport {
    backup(&BackupOptions {
        copilot_home: home.to_path_buf(),
        id: ROOT.to_owned(),
        out: out.to_path_buf(),
        include_children: true,
    })
    .unwrap()
}

fn code(error: &anyhow::Error) -> &'static str {
    autorepo_copilot_app::error::find(error)
        .map(|error| error.code)
        .unwrap_or("none")
}

fn restore_into(archive: &Path, home: &Path) -> autorepo_copilot_app::RestoreReport {
    restore(
        &RestoreOptions {
            archive: archive.to_path_buf(),
            copilot_home: home.to_path_buf(),
            ..RestoreOptions::default()
        },
        &Hooks::default(),
    )
    .unwrap()
}

fn query(home: &Path, sql: &str) -> Vec<String> {
    let conn = Connection::open(home.join("data.db")).unwrap();
    let mut stmt = conn.prepare(sql).unwrap();
    stmt.query_map([], |row| row.get::<_, rusqlite::types::Value>(0))
        .unwrap()
        .map(|value| match value.unwrap() {
            rusqlite::types::Value::Text(text) => text,
            rusqlite::types::Value::Integer(number) => number.to_string(),
            rusqlite::types::Value::Null => String::new(),
            other => format!("{other:?}"),
        })
        .collect()
}

fn setup() -> (TempDir, std::path::PathBuf, std::path::PathBuf) {
    let temp = TempDir::new().unwrap();
    let source = source_home(&temp.path().join("source"));
    let archive = temp.path().join("archive");
    take(&source, &archive);
    (temp, source, archive)
}

#[test]
fn backup_captures_the_project_tree_and_leaves_the_source_untouched() {
    let temp = TempDir::new().unwrap();
    let source = source_home(&temp.path().join("source"));
    let before = snapshot(&source);
    let report = take(&source, &temp.path().join("archive"));
    assert_eq!(snapshot(&source), before, "source home was modified");

    let mut sessions = report.manifest.sessions.clone();
    sessions.sort();
    assert_eq!(sessions, vec![ROOT, CHILD, CHAT]);
    assert_eq!(report.manifest.root_session_id, ROOT);
    assert_eq!(report.manifest.user_version, VERSION);
    let archive = temp.path().join("archive");
    assert!(!archive.join("db").join("accounts.json").exists());
    let db_text = fs::read_dir(archive.join("db"))
        .unwrap()
        .map(|entry| read(&entry.unwrap().path()))
        .collect::<String>();
    assert!(!db_text.contains(OTHER));
    for table in [
        "session_automations",
        "persistent_projects",
        "worktrees",
        "session_open_canvases",
    ] {
        assert!(
            archive.join("db").join(format!("{table}.json")).is_file(),
            "{table}"
        );
    }
    let files = archive.join("files").join("session-state");
    assert!(files.join(ROOT).join("files").join("notes.md").is_file());
    assert!(!files.join(ROOT).join("inuse.123.lock").exists());
    assert!(!files.join(OTHER).exists());

    let inspection = inspect(&archive).unwrap();
    assert_eq!(inspection.sessions.len(), 3);
    assert_eq!(inspection.automations.len(), 1);
    assert_eq!(inspection.worktrees.len(), 1);
}

#[test]
fn backup_refuses_a_non_empty_out_dir() {
    let (temp, source, archive) = setup();
    let error = backup(&BackupOptions {
        copilot_home: source,
        id: ROOT.to_owned(),
        out: archive,
        include_children: true,
    })
    .unwrap_err();
    assert!(error.to_string().contains("not empty"), "{error}");
    drop(temp);
}

#[test]
fn shipped_ai_tour_rules_apply_to_a_project() {
    let (temp, _source, archive) = setup();
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/examples/app-snapshots/ai-tour-act3.rules.yml");
    let rules = RuleSet::load(&path).unwrap();
    let out = temp.path().join("act3");
    let report = transform(&archive, &rules, &out).unwrap();
    assert_eq!(report.applied.len(), rules.rules.len());
    let inspection = inspect(&out).unwrap();
    let root = inspection
        .sessions
        .iter()
        .find(|session| session.root)
        .unwrap();
    assert_eq!(root.title.as_deref(), Some("Contract-policy agent"));
}

#[test]
fn transform_applies_demo_rules_to_a_copy() {
    let (temp, _source, archive) = setup();
    let before = snapshot(&archive);
    let rules = RuleSet::parse(&format!(
        r#"
schema: 1
rules:
  - op: rename_project
    title: Contract policy agent
  - op: replace_first_user_message
    text: build a contract-policy agent
  - op: drop_turns
    session: root
    from: 2
    to: 2
  - op: trim_tool_results
    max_chars: 10
  - op: drop_sessions
    sessions: [{{ title: Research chat }}]
  - op: rename_session
    session: {CHILD}
    title: Policy engine
  - op: redact_secrets
  - op: replace_text
    find: Library note
    replace: Field note
"#
    ))
    .unwrap();
    let out = temp.path().join("curated");
    let report = transform(&archive, &rules, &out).unwrap();
    assert_eq!(report.applied.len(), 8);
    assert_eq!(snapshot(&archive), before, "input archive was modified");

    let inspection = inspect(&out).unwrap();
    let titles = inspection
        .sessions
        .iter()
        .map(|session| session.title.clone().unwrap_or_default())
        .collect::<Vec<_>>();
    assert!(
        titles.contains(&"Contract policy agent".to_owned()),
        "{titles:?}"
    );
    assert!(titles.contains(&"Policy engine".to_owned()), "{titles:?}");
    assert_eq!(inspection.sessions.len(), 2);
    assert_eq!(inspection.transforms, 1);

    let state = out.join("files").join("session-state");
    let events = read(&state.join(ROOT).join("events.jsonl"));
    let first_user = events
        .lines()
        .find(|line| line.contains("\"user.message\""))
        .unwrap();
    assert!(first_user.contains("\"content\":\"build a contract-policy agent\""));
    assert!(first_user.contains("<ctx/>build a contract-policy agent"));
    assert!(!events.contains("add tests"), "turn 2 was not dropped");
    assert!(events.contains("ship it"));
    // Turn 3's prompt is reparented onto the last surviving event of turn 1.
    let third = events
        .lines()
        .find(|line| line.contains("ship it"))
        .unwrap();
    assert!(
        third.contains(&format!("\"parentId\":\"a0-{ROOT}\"")),
        "{third}"
    );
    assert!(events.contains("[trimmed for demo]"));
    assert!(!read(&state.join(ROOT).join("workspace.yaml")).contains(FIRST_PROMPT));
    assert!(read(&state.join(ROOT).join("workspace.yaml")).contains("name: Contract policy agent"));
    let activity = read(&out.join("db").join("activity_items.json"));
    assert!(
        activity.contains("build a contract-policy agent"),
        "{activity}"
    );
    let notes = read(&state.join(ROOT).join("files").join("notes.md"));
    assert!(
        notes.contains("Field note") && notes.contains("[REDACTED]") && !notes.contains(SECRET)
    );
    assert!(!state.join(CHAT).exists());
}

#[test]
fn transform_rejects_unknown_ops_and_cleans_up_on_failure() {
    let (temp, _source, archive) = setup();
    assert!(RuleSet::parse("schema: 1\nrules:\n  - op: explode\n").is_err());
    assert!(RuleSet::parse("schema: 2\nrules: []\n").is_err());
    let rules =
        RuleSet::parse("schema: 1\nrules:\n  - op: drop_sessions\n    sessions: [root]\n").unwrap();
    let out = temp.path().join("bad");
    assert!(transform(&archive, &rules, &out).is_err());
    assert!(!out.exists());
}

#[test]
fn restore_remaps_ids_and_paths_and_neutralizes_live_state() {
    let (temp, source, archive) = setup();
    let target = empty_home(&temp.path().join("target"));
    let report = restore_into(&archive, &target);
    assert_eq!(report.sessions.len(), 3);
    assert_eq!(report.automations_paused, 1);
    let new_root = report.root_session_id.clone();
    assert_ne!(new_root, ROOT);

    let ids = query(&target, "select id from sessions");
    assert_eq!(ids.len(), 3);
    assert!(
        !ids.iter()
            .any(|id| [ROOT, CHILD, CHAT].contains(&id.as_str()))
    );
    assert_eq!(
        query(&target, "select session_id from persistent_projects"),
        vec![new_root.clone()]
    );
    assert_eq!(
        query(
            &target,
            "select distinct cast(is_running as text) from sessions"
        ),
        vec!["0"]
    );
    assert_eq!(
        query(&target, "select distinct execution_location from sessions"),
        vec!["local"]
    );
    assert_eq!(
        query(&target, "select distinct host_id from workspaces"),
        vec!["local"]
    );
    assert!(query(&target, "select paused_at from session_automations")[0].len() > 10);
    assert_eq!(
        query(&target, "select owner_session_id from session_automations"),
        vec![new_root.clone()]
    );
    let worktree = &query(&target, "select path from worktrees")[0];
    let target_text = target.to_string_lossy().to_string();
    assert!(
        worktree
            .to_lowercase()
            .starts_with(&target_text.to_lowercase()),
        "{worktree}"
    );
    assert_eq!(query(&target, "select count(*) from accounts")[0], "0");

    let state = target.join("session-state").join(&new_root);
    let yaml = read(&state.join("workspace.yaml"));
    assert!(yaml.contains(&format!("id: {new_root}")), "{yaml}");
    assert!(!yaml.contains("mc_task_id") && !yaml.contains("mc_session_id"));
    let notes = read(&state.join("files").join("notes.md"));
    assert!(notes.contains(&target_text) && !notes.contains(&source.to_string_lossy().to_string()));
    assert!(read(&state.join("events.jsonl")).contains(&target_text.replace('\\', "\\\\")));
    let log = read(&target.join("restored-sessions.json"));
    assert!(log.contains(&new_root));
}

#[test]
fn restoring_twice_creates_a_second_copy_with_a_suffixed_worktree() {
    let (temp, _source, archive) = setup();
    let target = empty_home(&temp.path().join("target"));
    let first = restore_into(&archive, &target);
    let second = restore_into(&archive, &target);
    assert_ne!(first.root_session_id, second.root_session_id);
    assert_eq!(query(&target, "select id from sessions").len(), 6);
    let paths = query(&target, "select path from worktrees order by path");
    assert_eq!(paths.len(), 2);
    assert!(
        paths.iter().any(|path| path.contains("-restored-")),
        "{paths:?}"
    );
    // The PR URL is unique per workspace; the second copy drops it rather than failing.
    assert_eq!(
        query(
            &target,
            "select count(*) from workspaces where pr_url is not null"
        )[0],
        "1"
    );
}

#[test]
fn restore_refuses_unsafe_targets() {
    let (temp, _source, archive) = setup();
    let run = |home: &Path| {
        restore(
            &RestoreOptions {
                archive: archive.clone(),
                copilot_home: home.to_path_buf(),
                ..RestoreOptions::default()
            },
            &Hooks::default(),
        )
        .unwrap_err()
    };

    let missing = temp.path().join("missing");
    fs::create_dir_all(&missing).unwrap();
    assert_eq!(code(&run(&missing)), codes::MISSING_DATA_DB);

    let old = temp.path().join("old");
    fs::create_dir_all(&old).unwrap();
    create_db(&old.join("data.db"), VERSION - 1);
    let error = run(&old);
    assert_eq!(code(&error), codes::SCHEMA_MISMATCH);
    assert!(error.to_string().contains("same Copilot app version"));

    let busy = empty_home(&temp.path().join("busy"));
    fs::create_dir_all(busy.join("run")).unwrap();
    fs::write(
        busy.join("run").join("app-owner.pid"),
        std::process::id().to_string(),
    )
    .unwrap();
    assert_eq!(code(&run(&busy)), codes::APP_RUNNING);

    let live = autorepo_copilot_app::home::default_copilot_home().unwrap();
    assert_eq!(code(&run(&live)), codes::LIVE_HOME_REFUSED);
}

#[test]
fn dry_run_and_cancel_leave_the_target_unchanged() {
    let (temp, _source, archive) = setup();
    let target = empty_home(&temp.path().join("target"));
    let before = snapshot(&target);
    let report = restore(
        &RestoreOptions {
            archive: archive.clone(),
            copilot_home: target.clone(),
            dry_run: true,
            ..RestoreOptions::default()
        },
        &Hooks::default(),
    )
    .unwrap();
    assert!(report.dry_run && report.files > 0);
    assert_eq!(snapshot(&target), before);

    // Cancel once rows are inserted and files are being written.
    let writing = Cell::new(false);
    let progress = |phase: &str, _: u8, _: &str| writing.set(writing.get() || phase == "files");
    let cancelled = || writing.get();
    let hooks = Hooks {
        progress: &progress,
        cancelled: &cancelled,
    };
    let error = restore(
        &RestoreOptions {
            archive,
            copilot_home: target.clone(),
            ..RestoreOptions::default()
        },
        &hooks,
    )
    .unwrap_err();
    assert_eq!(code(&error), codes::CANCELLED);
    assert_eq!(query(&target, "select count(*) from sessions")[0], "0");
    assert!(
        !target.join("session-state").exists()
            || fs::read_dir(target.join("session-state"))
                .unwrap()
                .next()
                .is_none()
    );
}

#[test]
fn materialize_checks_out_restored_worktrees_from_the_local_source_repo() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let (temp, source, archive) = setup();
    let repo = source.join("repos").join("demo");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
    };
    git(&["init", "--quiet", "-b", "main"]);
    fs::write(repo.join("README.md"), "demo").unwrap();
    git(&["add", "."]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.com",
        "commit",
        "--quiet",
        "-m",
        "init",
    ]);
    git(&["branch", "feature/x"]);
    git(&[
        "remote",
        "add",
        "origin",
        "https://example.invalid/octo/demo.git",
    ]);

    let target = empty_home(&temp.path().join("target"));
    let report = restore_into(&archive, &target);
    let outcomes = materialize(&MaterializeOptions {
        copilot_home: target.clone(),
        source_home: Some(source.clone()),
        worktree_ids: None,
        allow_live_home: false,
    })
    .unwrap();
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    assert_eq!(outcomes[0].status, "checkout", "{outcomes:?}");
    let worktree = Path::new(&report.worktrees[0]);
    assert!(worktree.join("README.md").is_file());
    let branch = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["branch", "--show-current"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&branch.stdout).trim(), "feature/x");
    let origin = Command::new("git")
        .arg("-C")
        .arg(target.join("repos").join("demo"))
        .args(["remote", "get-url", "origin"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&origin.stdout).contains("example.invalid"));
}

/// Reset options whose launcher is a stub: tests never start a process. The `app` path only
/// has to exist for preflight and is never executed.
fn reset_options(temp: &Path, archive: &Path, home: &Path) -> ResetOptions {
    let app = temp.join("app-placeholder.txt");
    fs::write(&app, "never executed").unwrap();
    ResetOptions {
        snapshot: archive.to_path_buf(),
        home: home.to_path_buf(),
        app,
        ready_timeout: std::time::Duration::from_secs(1),
        close_timeout: std::time::Duration::from_secs(1),
        force_close: false,
        dry_run: true,
        materialize_worktrees: false,
        launcher: Some(std::sync::Arc::new(|_: &Path, _: &Path, _, _: &Hooks| {
            Ok(4242)
        })),
    }
}

#[test]
fn reset_dry_run_plans_without_touching_anything() {
    let (temp, _source, archive) = setup();
    let home = empty_home(&temp.path().join("demo-home"));
    let before = snapshot(&home);
    let report = reset(
        &reset_options(temp.path(), &archive, &home),
        &Hooks::default(),
    )
    .unwrap();
    assert!(report.dry_run);
    let actions = report
        .actions
        .iter()
        .map(|action| action.action.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        actions,
        [
            "capture-base",
            "stage",
            "restore",
            "swap",
            "launch",
            "wait-ready"
        ]
    );
    assert_eq!(snapshot(&home), before);
    assert!(!autorepo_copilot_app::reset::base_path(&home).exists());
}

#[test]
fn reset_preflight_refuses_before_changing_anything() {
    let (temp, _source, archive) = setup();
    let old = temp.path().join("old-home");
    fs::create_dir_all(&old).unwrap();
    create_db(&old.join("data.db"), VERSION + 1);
    let mut options = reset_options(temp.path(), &archive, &old);
    options.dry_run = false;
    let error = reset(&options, &Hooks::default()).unwrap_err();
    assert_eq!(code(&error), codes::SCHEMA_MISMATCH);

    options.home = autorepo_copilot_app::home::default_copilot_home().unwrap();
    assert_eq!(
        code(&reset(&options, &Hooks::default()).unwrap_err()),
        codes::LIVE_HOME_REFUSED
    );

    options.home = empty_home(&temp.path().join("h"));
    options.app = temp.path().join("missing.exe");
    assert_eq!(
        code(&reset(&options, &Hooks::default()).unwrap_err()),
        codes::NOT_FOUND
    );
}

#[test]
fn reset_rebuilds_the_home_from_base_each_time() {
    let (temp, _source, archive) = setup();
    let home = empty_home(&temp.path().join("demo-home"));
    fs::create_dir_all(home.join("webview2")).unwrap();
    fs::write(home.join("webview2").join("profile"), "cookie").unwrap();
    let mut options = reset_options(temp.path(), &archive, &home);
    options.dry_run = false;
    // Each run rebuilds from the base, so repeated resets give the same home.
    for _ in 0..2 {
        let report = reset(&options, &Hooks::default()).unwrap();
        assert_eq!(report.pid, Some(4242));
        assert!(report.ready_ms.is_some());
        assert_eq!(query(&home, "select count(*) from sessions")[0], "3");
        assert_eq!(read(&home.join("webview2").join("profile")), "cookie");
    }
    let base = autorepo_copilot_app::reset::base_path(&home);
    assert_eq!(query(&base, "select count(*) from sessions")[0], "0");
    let leftovers = fs::read_dir(temp.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry.file_name().to_string_lossy().contains(".reset-")
                && !entry.file_name().to_string_lossy().ends_with(".reset-base")
        })
        .count();
    assert_eq!(leftovers, 0, "staging or old folders left behind");
}
