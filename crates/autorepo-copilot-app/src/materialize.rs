use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use crate::home;

#[derive(Debug, Clone, Default)]
pub struct MaterializeOptions {
    pub copilot_home: PathBuf,
    /// The home the archive came from; when it is on this machine, main repos are cloned from it.
    pub source_home: Option<PathBuf>,
    /// Only these worktree ids (all worktrees when `None`).
    pub worktree_ids: Option<Vec<String>>,
    pub allow_live_home: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreeOutcome {
    pub path: String,
    pub branch: Option<String>,
    /// `checkout`, `detached`, `exists`, `skipped-not-empty`, or `empty-folder`.
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

fn git(args: &[&str]) -> Output {
    Command::new("git")
        .args(args)
        .output()
        .unwrap_or_else(|error| Output {
            status: failed_status(),
            stdout: Vec::new(),
            stderr: error.to_string().into_bytes(),
        })
}

#[cfg(windows)]
fn failed_status() -> std::process::ExitStatus {
    use std::os::windows::process::ExitStatusExt;
    std::process::ExitStatus::from_raw(1)
}

#[cfg(not(windows))]
fn failed_status() -> std::process::ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    std::process::ExitStatus::from_raw(1 << 8)
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr)
        .trim()
        .chars()
        .take(200)
        .collect()
}

fn clean(path: &str) -> PathBuf {
    PathBuf::from(path.strip_prefix(r"\\?\").unwrap_or(path))
}

fn non_empty_dir(path: &Path) -> bool {
    fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some())
}

/// Give restored worktrees real git checkouts on their recorded branches. Missing main repos
/// are cloned from the source home when it is on this machine, else from GitHub. Source repos
/// are only read; uncommitted changes are not carried over.
pub fn materialize(options: &MaterializeOptions) -> Result<Vec<WorktreeOutcome>> {
    let target = home::absolute(&options.copilot_home)?;
    home::guard_live_home(&target, options.allow_live_home)?;
    let conn =
        Connection::open_with_flags(target.join("data.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut stmt = conn.prepare(
        "SELECT w.id, w.path, w.branch, p.main_repo_path, p.github_owner, p.github_repo, p.container_kind \
         FROM worktrees w JOIN projects p ON p.id = w.project_id",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    drop(conn);
    let source = options
        .source_home
        .as_ref()
        .map(|path| home::absolute(path))
        .transpose()?;
    let mut repo_ok: BTreeMap<String, bool> = BTreeMap::new();
    let mut outcomes = Vec::new();
    for (id, path, branch, repo, owner, name, kind) in rows {
        if let Some(only) = &options.worktree_ids
            && !only.contains(&id)
        {
            continue;
        }
        let Some(path) = path else { continue };
        let worktree = clean(&path);
        let outcome = |status: &str, detail: Option<String>| WorktreeOutcome {
            path: home::display(&worktree),
            branch: branch.clone(),
            status: status.to_owned(),
            detail,
        };
        if worktree.join(".git").exists() {
            outcomes.push(outcome("exists", None));
            continue;
        }
        if non_empty_dir(&worktree) {
            outcomes.push(outcome(
                "skipped-not-empty",
                Some("folder not empty and not a git checkout".to_owned()),
            ));
            continue;
        }
        let repo = repo.unwrap_or_default();
        let ok = *repo_ok.entry(repo.clone()).or_insert_with(|| {
            kind.as_deref() == Some("repository")
                && !repo.is_empty()
                && ensure_main_repo(
                    &repo,
                    owner.as_deref(),
                    name.as_deref(),
                    &target,
                    source.as_deref(),
                )
        });
        if !ok {
            fs::create_dir_all(&worktree)?;
            outcomes.push(outcome(
                "empty-folder",
                Some("main repo could not be restored".to_owned()),
            ));
            continue;
        }
        let main = home::display(&clean(&repo));
        if let Some(parent) = worktree.parent() {
            fs::create_dir_all(parent)?;
        }
        if worktree.exists() {
            fs::remove_dir(&worktree)?;
        }
        let worktree_text = home::display(&worktree);
        let mut attempts: Vec<Vec<String>> = Vec::new();
        if let Some(branch) = &branch {
            let remote = format!("refs/remotes/origin/{branch}");
            if git(&["-C", &main, "rev-parse", "--verify", "--quiet", &remote])
                .status
                .success()
            {
                attempts.push(vec![
                    "-B".into(),
                    branch.clone(),
                    worktree_text.clone(),
                    format!("origin/{branch}"),
                ]);
            }
            attempts.push(vec![worktree_text.clone(), branch.clone()]);
            attempts.push(vec!["-b".into(), branch.clone(), worktree_text.clone()]);
        }
        attempts.push(vec!["--detach".into(), worktree_text.clone()]);
        let mut last_error = String::new();
        let mut done = None;
        for extra in &attempts {
            let mut args = vec!["-C", main.as_str(), "worktree", "add", "--quiet"];
            args.extend(extra.iter().map(String::as_str));
            let output = git(&args);
            if output.status.success() {
                done = Some(if extra[0] == "--detach" {
                    "detached"
                } else {
                    "checkout"
                });
                break;
            }
            last_error = stderr(&output);
        }
        match done {
            Some(status) => outcomes.push(outcome(status, None)),
            None => {
                fs::create_dir_all(&worktree)?;
                outcomes.push(outcome("empty-folder", Some(last_error)));
            }
        }
    }
    Ok(outcomes)
}

fn under(path: &str, root: &Path) -> Option<String> {
    let path = path
        .strip_prefix(r"\\?\")
        .unwrap_or(path)
        .trim_end_matches(['\\', '/']);
    let root = home::display(root);
    let root = root.trim_end_matches(['\\', '/']);
    let rest = path.get(root.len()..)?;
    (path[..root.len()].eq_ignore_ascii_case(root) && rest.starts_with(['\\', '/']))
        .then(|| rest.trim_start_matches(['\\', '/']).to_owned())
}

fn ensure_main_repo(
    repo: &str,
    owner: Option<&str>,
    name: Option<&str>,
    target_home: &Path,
    source_home: Option<&Path>,
) -> bool {
    let target = clean(repo);
    if target.join(".git").exists() {
        return true;
    }
    if non_empty_dir(&target) {
        return false;
    }
    let mut candidates = Vec::new();
    if let (Some(relative), Some(source)) = (under(repo, target_home), source_home) {
        let local = source.join(relative);
        if local.join(".git").exists() && !home::same_path(source, target_home) {
            candidates.push(home::display(&local));
        }
    }
    if let (Some(owner), Some(name)) = (owner, name) {
        candidates.push(format!("https://github.com/{owner}/{name}.git"));
    }
    let target_text = home::display(&target);
    for source in candidates {
        if git(&["clone", "--quiet", &source, &target_text])
            .status
            .success()
        {
            if !source.starts_with("https://") {
                let url = git(&["-C", &source, "remote", "get-url", "origin"]);
                let url = String::from_utf8_lossy(&url.stdout).trim().to_owned();
                if !url.is_empty() {
                    git(&["-C", &target_text, "remote", "set-url", "origin", &url]);
                }
            }
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_matches_whole_path_prefix_only() {
        let root = Path::new(r"C:\Demo\home");
        if cfg!(windows) {
            assert_eq!(
                under(r"c:\demo\home\repos\x", root).as_deref(),
                Some(r"repos\x")
            );
            assert_eq!(under(r"C:\Demo\home2\x", root), None);
        }
    }
}
