use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result};

use crate::error::{AppError, codes};

/// The app's default home (`~/.copilot`), which these tools never write without an explicit flag.
pub fn default_copilot_home() -> Result<PathBuf> {
    let home = env::var_os("USERPROFILE")
        .or_else(|| env::var_os("HOME"))
        .context("failed to find USERPROFILE or HOME for the default Copilot home")?;
    Ok(PathBuf::from(home).join(".copilot"))
}

/// Resolve an optional `--copilot-home` value, defaulting to `~/.copilot`.
pub fn resolve_home(value: Option<&Path>) -> Result<PathBuf> {
    match value {
        Some(path) => absolute(&expand_tilde(path)?),
        None => absolute(&default_copilot_home()?),
    }
}

/// True when `path` is the default live app home, after resolving junctions and symlinks.
pub fn is_default_home(path: &Path) -> Result<bool> {
    Ok(same_path(path, &default_copilot_home()?))
}

/// Refuse to write the live app home unless the caller explicitly allows it.
pub fn guard_live_home(path: &Path, allow_live: bool) -> Result<()> {
    if is_default_home(path)? && !allow_live {
        return Err(AppError::precondition(
            codes::LIVE_HOME_REFUSED,
            format!(
                "refusing to write the default live Copilot home {}; pass --copilot-home <isolated dir> (or --allow-live-copilot-home if you really mean it)",
                display(path)
            ),
        )
        .into());
    }
    Ok(())
}

/// Refuse while an app instance owns `home` (tracked in `<home>/run/app-owner.pid`).
pub fn guard_app_not_running(home: &Path) -> Result<()> {
    if let Some(pid) = running_app_pid(home) {
        return Err(AppError::precondition(
            codes::APP_RUNNING,
            format!(
                "a Copilot app instance (pid {pid}) owns {}; close it before changing this home",
                display(home)
            ),
        )
        .into());
    }
    Ok(())
}

pub fn running_app_pid(home: &Path) -> Option<u32> {
    let text = fs::read_to_string(home.join("run").join("app-owner.pid")).ok()?;
    let pid = text.split_whitespace().next()?.parse::<u32>().ok()?;
    process_alive(pid).then_some(pid)
}

fn process_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    if cfg!(windows) {
        let Ok(output) = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
        else {
            return false;
        };
        String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
    } else {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
}

pub fn expand_tilde(path: &Path) -> Result<PathBuf> {
    let text = path.to_string_lossy();
    if text == "~" || text.starts_with("~/") || text.starts_with("~\\") {
        let home = env::var_os("USERPROFILE")
            .or_else(|| env::var_os("HOME"))
            .context("failed to find USERPROFILE or HOME for ~ expansion")?;
        return Ok(PathBuf::from(home).join(text.get(2..).unwrap_or("")));
    }
    Ok(path.to_path_buf())
}

/// Absolute form of `path`, canonicalized when it exists, without a `\\?\` prefix.
pub fn absolute(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()?.join(path)
    };
    let resolved = absolute.canonicalize().unwrap_or(absolute);
    Ok(PathBuf::from(display(&resolved)))
}

/// Path text without the Windows verbatim prefix.
pub fn display(path: &Path) -> String {
    let text = path.to_string_lossy();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
}

pub fn same_path(left: &Path, right: &Path) -> bool {
    let left = absolute(left).map(|p| display(&p)).unwrap_or_default();
    let right = absolute(right).map(|p| display(&p)).unwrap_or_default();
    if cfg!(windows) {
        left.eq_ignore_ascii_case(&right)
    } else {
        left == right
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_running_app_from_owner_pid() {
        let home = tempfile::tempdir().unwrap();
        assert!(guard_app_not_running(home.path()).is_ok());
        fs::create_dir_all(home.path().join("run")).unwrap();
        fs::write(
            home.path().join("run").join("app-owner.pid"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        let error = guard_app_not_running(home.path()).unwrap_err().to_string();
        assert!(error.contains("close it before"), "{error}");
    }

    #[test]
    fn refuses_default_home_without_override() {
        let home = default_copilot_home().unwrap();
        assert!(guard_live_home(&home, false).is_err());
        assert!(guard_live_home(&home, true).is_ok());
        let other = tempfile::tempdir().unwrap();
        assert!(guard_live_home(other.path(), false).is_ok());
    }
}
