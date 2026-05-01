//! Git remote operations: repo cloning and origin-URL parsing.

use std::path::Path;

use super::error::{GitError, Result};
use super::open_repo_at;

/// Clone a git repository from a URL into the given destination directory.
///
/// The destination must not already exist. If `shallow` is true, only the
/// latest commit is fetched (`--depth 1`). The clone is killed after 5
/// minutes to prevent indefinite hangs (unresponsive remotes, SSH prompts).
pub fn clone_repo(url: &str, destination: &Path, shallow: bool) -> Result<()> {
    if destination.exists() {
        return Err(GitError::CloneFailed(format!(
            "Destination already exists: {}",
            destination.display()
        )));
    }

    let dest_str = destination
        .to_str()
        .ok_or_else(|| GitError::CloneFailed("Invalid destination path".to_string()))?;

    let mut args = vec!["clone"];
    if shallow {
        args.extend(["--depth", "1"]);
    }
    args.extend([url, dest_str]);

    // Pipe stdin to /dev/null so SSH passphrase prompts fail immediately
    // instead of hanging the blocking thread.
    let mut child = std::process::Command::new("git")
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| GitError::CloneFailed(format!("Failed to run git clone: {e}")))?;

    // Poll with a 5-minute timeout to avoid blocking the thread pool forever.
    let timeout = std::time::Duration::from_secs(300);
    let poll_interval = std::time::Duration::from_millis(200);
    let start = std::time::Instant::now();

    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => {
                let stderr = child
                    .stderr
                    .take()
                    .and_then(|mut s| {
                        let mut buf = String::new();
                        std::io::Read::read_to_string(&mut s, &mut buf).ok()?;
                        Some(buf)
                    })
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                return Err(GitError::CloneFailed(stderr));
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    if destination.exists() {
                        let _ = std::fs::remove_dir_all(destination);
                    }
                    return Err(GitError::CloneFailed(
                        "Clone timed out after 5 minutes".to_string(),
                    ));
                }
                std::thread::sleep(poll_interval);
            }
            Err(e) => {
                return Err(GitError::CloneFailed(format!(
                    "Failed waiting for git clone: {e}"
                )));
            }
        }
    }
}

/// Extract the owner (first path segment) from a git remote URL.
///
/// Handles common formats:
/// - SSH shorthand: `git@github.com:owner/repo.git`
/// - HTTPS: `https://github.com/owner/repo.git`
/// - SSH URL: `ssh://git@github.com/owner/repo.git`
pub(crate) fn parse_owner_from_remote_url(url: &str) -> Option<String> {
    // SSH shorthand: git@host:owner/repo.git
    // Detect by presence of '@' before ':' and no "://" scheme prefix.
    if !url.contains("://") {
        if let Some(colon_pos) = url.find(':') {
            if url[..colon_pos].contains('@') {
                let after = &url[colon_pos + 1..];
                let owner = after.split('/').next()?;
                return (!owner.is_empty()).then(|| owner.to_string());
            }
        }
    }

    // URL format: scheme://[user@]host/owner/repo.git
    let without_scheme = url.split("://").nth(1).unwrap_or(url);
    let after_host = &without_scheme[without_scheme.find('/')? + 1..];
    let owner = after_host.split('/').next()?;
    (!owner.is_empty()).then(|| owner.to_string())
}

/// Look up the owner of a git repository by reading the `origin` remote URL.
/// Returns `None` if the path is not a git repo, has no origin remote, or the
/// URL cannot be parsed.
pub fn get_remote_owner(path: &Path) -> Option<String> {
    // jj workspaces have no `.git/` next to the working tree, so libgit2
    // can't open them. Shell out to `jj git remote list` instead -- the
    // remote-storage backend in `.jj/repo/store/` knows the URL.
    if crate::jj::JjWorkspace::is_jj_repo(path) && !path.join(".git").exists() {
        return get_remote_owner_via_jj(path);
    }
    let repo = open_repo_at(path).ok()?;
    let remote = repo.find_remote("origin").ok()?;
    let url = remote.url()?;
    parse_owner_from_remote_url(url)
}

/// Read `jj git remote list` and pull out the URL for the `origin` remote.
fn get_remote_owner_via_jj(path: &Path) -> Option<String> {
    let output = std::process::Command::new("jj")
        .args(["git", "remote", "list"])
        .current_dir(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let Some((name, url)) = line.split_once(' ') else {
            continue;
        };
        if name == "origin" {
            return parse_owner_from_remote_url(url.trim());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_owner_ssh_shorthand() {
        assert_eq!(
            parse_owner_from_remote_url("git@github.com:njbrake/agent-of-empires.git"),
            Some("njbrake".to_string()),
        );
    }

    #[test]
    fn test_parse_owner_https() {
        assert_eq!(
            parse_owner_from_remote_url("https://github.com/njbrake/agent-of-empires.git"),
            Some("njbrake".to_string()),
        );
    }

    #[test]
    fn test_parse_owner_ssh_url() {
        assert_eq!(
            parse_owner_from_remote_url("ssh://git@github.com/njbrake/agent-of-empires.git"),
            Some("njbrake".to_string()),
        );
    }

    #[test]
    fn test_parse_owner_http() {
        assert_eq!(
            parse_owner_from_remote_url("http://github.com/mozilla-ai/lumigator.git"),
            Some("mozilla-ai".to_string()),
        );
    }

    #[test]
    fn test_parse_owner_no_dotgit_suffix() {
        assert_eq!(
            parse_owner_from_remote_url("https://github.com/njbrake/agent-of-empires"),
            Some("njbrake".to_string()),
        );
    }

    #[test]
    fn test_parse_owner_empty_url() {
        assert_eq!(parse_owner_from_remote_url(""), None);
    }

    /// Initialize an isolated jj-only workspace (no `.git/`) with `origin`
    /// pointing at the given URL. Returns (workspace dir, main repo holder,
    /// isolated home), or `None` when `jj` isn't installed.
    fn setup_jj_workspace_with_remote(
        url: &str,
    ) -> Option<(std::path::PathBuf, tempfile::TempDir, tempfile::TempDir)> {
        use std::process::Command;
        let home = tempfile::TempDir::new().ok()?;
        let main = tempfile::TempDir::new().ok()?;
        if !Command::new("jj")
            .args(["git", "init", main.path().to_str()?])
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .output()
            .ok()?
            .status
            .success()
        {
            return None;
        }
        let run = |args: &[&str]| {
            Command::new("jj")
                .args(args)
                .current_dir(main.path())
                .env("HOME", home.path())
                .env("XDG_CONFIG_HOME", home.path())
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        if !run(&["describe", "-m", "base"]) {
            return None;
        }
        if !run(&["git", "remote", "add", "origin", url]) {
            return None;
        }
        let ws_path = main.path().parent().unwrap().join(format!(
            "ws-{}",
            main.path().file_name().unwrap().to_string_lossy()
        ));
        if !run(&["workspace", "add", ws_path.to_str()?]) {
            return None;
        }
        assert!(!ws_path.join(".git").exists());
        Some((ws_path, main, home))
    }

    #[test]
    fn get_remote_owner_works_for_jj_only_workspace() {
        let Some((ws, _main, home)) =
            setup_jj_workspace_with_remote("git@github.com:njbrake/agent-of-empires.git")
        else {
            return;
        };
        std::env::set_var("HOME", home.path());
        std::env::set_var("XDG_CONFIG_HOME", home.path());
        let owner = get_remote_owner(&ws);
        assert_eq!(owner, Some("njbrake".to_string()));
        std::env::remove_var("HOME");
        std::env::remove_var("XDG_CONFIG_HOME");
        std::fs::remove_dir_all(&ws).ok();
    }

    #[test]
    fn get_remote_owner_returns_none_for_jj_workspace_without_origin() {
        // Use a fake URL added then removed -- but simpler: skip adding origin.
        use std::process::Command;
        let Some(home) = tempfile::TempDir::new().ok() else {
            return;
        };
        let Some(main) = tempfile::TempDir::new().ok() else {
            return;
        };
        if !Command::new("jj")
            .args(["git", "init", main.path().to_str().unwrap()])
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return;
        }
        let ws_path = main.path().parent().unwrap().join(format!(
            "ws-no-origin-{}",
            main.path().file_name().unwrap().to_string_lossy()
        ));
        if !Command::new("jj")
            .args(["workspace", "add", ws_path.to_str().unwrap()])
            .current_dir(main.path())
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return;
        }
        std::env::set_var("HOME", home.path());
        std::env::set_var("XDG_CONFIG_HOME", home.path());
        let owner = get_remote_owner(&ws_path);
        assert_eq!(owner, None);
        std::env::remove_var("HOME");
        std::env::remove_var("XDG_CONFIG_HOME");
        std::fs::remove_dir_all(&ws_path).ok();
    }
}
