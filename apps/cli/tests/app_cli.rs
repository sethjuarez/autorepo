//! Contract tests for `autorepo app ... --json`: NDJSON events, one final result, and exit codes.
//! No test launches the Copilot app: reset runs only with --dry-run or fails in preflight.

#[path = "../../../crates/autorepo-copilot-app/tests/common/mod.rs"]
mod common;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::Value;
use tempfile::TempDir;

use common::{ROOT, empty_home, snapshot, source_home};

struct Run {
    code: i32,
    events: Vec<Value>,
}

impl Run {
    fn result(&self) -> &Value {
        self.events.last().expect("no events")
    }
}

/// Runs the CLI with HOME/USERPROFILE pointed at `fake_user` so the "live" ~/.copilot is a temp dir.
fn run(fake_user: &Path, args: &[&str]) -> Run {
    let output = Command::new(env!("CARGO_BIN_EXE_autorepo"))
        .args(args)
        .env("USERPROFILE", fake_user)
        .env("HOME", fake_user)
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let events = stdout
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line)
                .unwrap_or_else(|_| panic!("stdout line is not JSON: {line}"))
        })
        .collect::<Vec<_>>();
    let results = events
        .iter()
        .filter(|event| event["type"] == "result")
        .count();
    assert_eq!(results, 1, "expected exactly one result event: {stdout}");
    assert_eq!(
        events.last().unwrap()["type"],
        "result",
        "result must be last"
    );
    for event in &events {
        match event["type"].as_str() {
            Some("progress") => {
                assert!(
                    event["phase"].is_string()
                        && event["pct"].is_u64()
                        && event["message"].is_string()
                )
            }
            Some("log") => assert!(event["level"].is_string() && event["message"].is_string()),
            Some("result") => assert!(event["ok"].is_boolean()),
            other => panic!("unexpected event type {other:?}"),
        }
    }
    Run {
        code: output.status.code().unwrap(),
        events,
    }
}

fn s(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn setup() -> (TempDir, PathBuf) {
    let temp = TempDir::new().unwrap();
    let source = source_home(&temp.path().join("source"));
    let archive = temp.path().join("archive");
    let backup = run(
        temp.path(),
        &[
            "app",
            "backup",
            ROOT,
            "--copilot-home",
            s(&source),
            "--out",
            s(&archive),
            "--json",
        ],
    );
    assert_eq!(backup.code, 0, "{:?}", backup.events);
    assert_eq!(backup.result()["ok"], true);
    assert_eq!(backup.result()["data"]["manifest"]["root_session_id"], ROOT);
    (temp, archive)
}

#[test]
fn backup_transform_inspect_and_restore_emit_results() {
    let (temp, archive) = setup();
    let rules = temp.path().join("rules.yml");
    fs::write(
        &rules,
        "schema: 1\nrules:\n  - op: rename_project\n    title: Waypoint (a week later)\n",
    )
    .unwrap();
    let curated = temp.path().join("curated");
    let transform = run(
        temp.path(),
        &[
            "app",
            "transform",
            s(&archive),
            "--rules",
            s(&rules),
            "--out",
            s(&curated),
            "--json",
        ],
    );
    assert_eq!(transform.code, 0, "{:?}", transform.events);

    let inspect = run(temp.path(), &["app", "inspect", s(&curated), "--json"]);
    assert_eq!(inspect.code, 0);
    let root = inspect.result()["data"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["root"] == true)
        .unwrap()
        .clone();
    assert_eq!(root["title"], "Waypoint (a week later)");

    let target = empty_home(&temp.path().join("target"));
    let restore = run(
        temp.path(),
        &[
            "app",
            "restore",
            s(&curated),
            "--copilot-home",
            s(&target),
            "--yes",
            "--json",
        ],
    );
    assert_eq!(restore.code, 0, "{:?}", restore.events);
    assert!(
        restore
            .events
            .iter()
            .any(|event| event["type"] == "progress")
    );
    assert_eq!(restore.result()["data"]["automations_paused"], 1);
}

#[test]
fn writes_without_yes_fail_fast_with_a_precondition() {
    let (temp, archive) = setup();
    let target = empty_home(&temp.path().join("target"));
    let before = snapshot(&target);
    let restore = run(
        temp.path(),
        &[
            "app",
            "restore",
            s(&archive),
            "--copilot-home",
            s(&target),
            "--json",
        ],
    );
    assert_eq!(restore.code, 3);
    assert_eq!(restore.result()["error"]["code"], "CONFIRMATION_REQUIRED");
    assert_eq!(snapshot(&target), before);

    let reset = run(
        temp.path(),
        &[
            "app",
            "reset",
            "--snapshot",
            s(&archive),
            "--home",
            s(&target),
            "--app",
            s(&archive),
            "--json",
        ],
    );
    assert_eq!(reset.code, 3);
    assert_eq!(reset.result()["error"]["code"], "CONFIRMATION_REQUIRED");
}

#[test]
fn live_home_and_schema_mismatch_are_refused() {
    let (temp, archive) = setup();
    // The fake user's ~/.copilot stands in for the live home.
    let live = empty_home(&temp.path().join(".copilot"));
    let refused = run(
        temp.path(),
        &[
            "app",
            "restore",
            s(&archive),
            "--copilot-home",
            s(&live),
            "--yes",
            "--json",
        ],
    );
    assert_eq!(refused.code, 3);
    assert_eq!(refused.result()["error"]["code"], "LIVE_HOME_REFUSED");

    let other = temp.path().join("other-version");
    fs::create_dir_all(&other).unwrap();
    common::create_db(&other.join("data.db"), common::VERSION + 1);
    let mismatch = run(
        temp.path(),
        &[
            "app",
            "restore",
            s(&archive),
            "--copilot-home",
            s(&other),
            "--yes",
            "--json",
        ],
    );
    assert_eq!(mismatch.code, 3);
    assert_eq!(mismatch.result()["error"]["code"], "SCHEMA_MISMATCH");
}

#[test]
fn reset_dry_run_lists_planned_actions_and_changes_nothing() {
    let (temp, archive) = setup();
    let home = empty_home(&temp.path().join("demo-home"));
    let before = snapshot(&home);
    // A real PE image to pass preflight; dry-run stops after planning and never launches it.
    let app = std::env::current_exe().unwrap();
    let reset = run(
        temp.path(),
        &[
            "app",
            "reset",
            "--snapshot",
            s(&archive),
            "--home",
            s(&home),
            "--app",
            s(&app),
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(reset.code, 0, "{:?}", reset.events);
    let data = &reset.result()["data"];
    assert_eq!(data["dryRun"], true);
    let actions = data["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|action| action["action"].as_str().unwrap().to_owned())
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
fn reset_refuses_a_non_executable_app_before_changing_anything() {
    let (temp, archive) = setup();
    let home = empty_home(&temp.path().join("demo-home"));
    let before = snapshot(&home);
    let app = temp.path().join("fake-app.exe");
    fs::write(&app, "not a program").unwrap();
    let reset = run(
        temp.path(),
        &[
            "app",
            "reset",
            "--snapshot",
            s(&archive),
            "--home",
            s(&home),
            "--app",
            s(&app),
            "--yes",
            "--json",
        ],
    );
    assert_eq!(reset.code, 3);
    assert_eq!(reset.result()["error"]["code"], "NOT_EXECUTABLE");
    assert_eq!(snapshot(&home), before);
}

#[test]
fn usage_and_missing_snapshot_errors_use_stable_codes() {
    let temp = TempDir::new().unwrap();
    let usage = run(temp.path(), &["app", "reset", "--json"]);
    assert_eq!(usage.code, 2);
    assert_eq!(usage.result()["error"]["code"], "USAGE");

    let missing = run(
        temp.path(),
        &["app", "inspect", s(&temp.path().join("nope")), "--json"],
    );
    assert_eq!(missing.code, 3);
    assert_eq!(missing.result()["error"]["code"], "NOT_FOUND");
}
