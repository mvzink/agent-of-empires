//! `JjWorkspace` — jj workspace lifecycle. jj's "workspace" is the equivalent
//! concept to a git "worktree": an additional working copy attached to the
//! same repo. Each workspace has its own working-copy commit (`@`); unlike
//! git worktrees there is no bookmark/branch to check out.

use std::path::{Path, PathBuf};

use super::error::{JjError, Result};

/// One row from `jj workspace list`. Mirrors `crate::git::WorktreeEntry`
/// for parity with the `aoe worktree list/cleanup` CLI surface, except a
/// jj workspace is identified by a name (not a branch).
#[derive(Debug, Clone)]
pub struct JjWorkspaceEntry {
    /// Absolute path to the workspace root.
    pub path: PathBuf,
    /// Workspace name (`default` for the original workspace, or whatever
    /// `--name` was passed to `jj workspace add`).
    pub name: String,
    /// Short change-id of the workspace's working-copy commit. Empty when
    /// the working-copy commit could not be summarized.
    pub change_id: String,
}

pub struct JjWorkspace {
    pub repo_path: PathBuf,
}

impl JjWorkspace {
    pub fn new(repo_path: PathBuf) -> Result<Self> {
        if !Self::is_jj_repo(&repo_path) {
            return Err(JjError::NotAJjRepo);
        }
        Ok(Self { repo_path })
    }

    /// Returns true when `path` contains a `.jj/` directory. For colocated
    /// repos (`.git/` and `.jj/` both present) we prefer the jj layout, so
    /// callers should consult `is_jj_repo` before falling back to git.
    pub fn is_jj_repo(path: &Path) -> bool {
        path.join(".jj").is_dir()
    }

    /// Add a new workspace at `path`, attached to this repo. The new
    /// workspace gets its own working-copy commit (`@`); no bookmark is
    /// created.
    ///
    /// When `revision` is `Some`, the new working-copy commit is created on
    /// top of that revset, equivalent to `jj workspace add -r <rev> <path>`.
    /// `revision` accepts any jj change identifier (bookmark, change ID,
    /// `main`, `@-`, etc.), not just bookmarks.
    ///
    /// When `name` is `Some`, the workspace is registered under that name
    /// (`--name <name>`); otherwise jj defaults to the path's basename.
    /// Decoupling name from path lets callers use arbitrary revsets without
    /// polluting the workspace identifier.
    pub fn create_workspace(
        &self,
        path: &Path,
        revision: Option<&str>,
        name: Option<&str>,
    ) -> Result<()> {
        if path.exists() {
            return Err(JjError::WorkspaceAlreadyExists(path.to_path_buf()));
        }

        let path_str = path
            .to_str()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid path"))?;

        let mut args: Vec<&str> = vec!["workspace", "add"];
        if let Some(rev) = revision {
            args.push("-r");
            args.push(rev);
        }
        if let Some(n) = name {
            args.push("--name");
            args.push(n);
        }
        args.push(path_str);

        let output = std::process::Command::new("jj")
            .args(&args)
            .current_dir(&self.repo_path)
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            // jj's `workspace add -r <revset>` creates the workspace dir and
            // registers it before evaluating the revset, so a bad revset
            // leaves an orphaned workspace + dir on disk. Best-effort cleanup
            // so the caller sees the original error AND a clean state.
            self.try_cleanup_partial_workspace(path, name);
            return Err(JjError::CommandFailed(stderr));
        }

        Ok(())
    }

    /// Remove a half-created workspace from main-repo bookkeeping and disk.
    /// Errors are swallowed: the caller is already in an error path and the
    /// real failure reason should surface, not a follow-on cleanup error.
    fn try_cleanup_partial_workspace(&self, path: &Path, name: Option<&str>) {
        let resolved_name = name
            .map(|n| n.to_string())
            .or_else(|| path.file_name().and_then(|n| n.to_str()).map(String::from));
        if let Some(n) = resolved_name {
            let _ = std::process::Command::new("jj")
                .args(["workspace", "forget", &n])
                .current_dir(&self.repo_path)
                .output();
        }
        let _ = std::fs::remove_dir_all(path);
    }

    /// List all workspaces attached to this repo. Each entry has the
    /// workspace's name, absolute path, and the short change-id of its
    /// working-copy commit. Uses a tab-delimited template so paths
    /// containing spaces survive the round-trip intact.
    pub fn list_workspaces(&self) -> Result<Vec<JjWorkspaceEntry>> {
        let template = "self.name() ++ \"\\t\" ++ self.root() ++ \"\\t\" ++ \
                        self.target().change_id().short() ++ \"\\n\"";
        let output = std::process::Command::new("jj")
            .args(["workspace", "list", "-T", template])
            .current_dir(&self.repo_path)
            .output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(JjError::CommandFailed(stderr));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut entries = Vec::new();
        for line in stdout.lines() {
            let mut parts = line.splitn(3, '\t');
            let name = parts.next().unwrap_or("").to_string();
            let path = parts.next().unwrap_or("").to_string();
            let change_id = parts.next().unwrap_or("").to_string();
            if name.is_empty() || path.is_empty() {
                continue;
            }
            entries.push(JjWorkspaceEntry {
                path: PathBuf::from(path),
                name,
                change_id,
            });
        }
        Ok(entries)
    }

    /// Forget the workspace at `path` and delete its directory. Running
    /// `jj workspace forget` from inside the workspace forgets that workspace
    /// by default, so we don't need to discover its name out-of-band.
    pub fn remove_workspace(&self, path: &Path) -> Result<()> {
        if !path.exists() {
            return Err(JjError::WorkspaceNotFound(path.to_path_buf()));
        }

        let output = std::process::Command::new("jj")
            .args(["workspace", "forget"])
            .current_dir(path)
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(JjError::CommandFailed(stderr));
        }

        std::fs::remove_dir_all(path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Initialize an isolated jj repo in a fresh tempdir. Returns `None` when
    /// `jj` is unavailable so tests can skip cleanly on minimal CI images.
    fn setup_test_jj_repo() -> Option<TempDir> {
        let dir = TempDir::new().ok()?;
        let status = std::process::Command::new("jj")
            .args(["git", "init", dir.path().to_str()?])
            .output()
            .ok()?;
        if !status.status.success() {
            return None;
        }
        Some(dir)
    }

    #[test]
    fn is_jj_repo_false_for_empty_dir() {
        let dir = TempDir::new().unwrap();
        assert!(!JjWorkspace::is_jj_repo(dir.path()));
    }

    #[test]
    fn is_jj_repo_true_when_jj_dir_exists() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join(".jj")).unwrap();
        assert!(JjWorkspace::is_jj_repo(dir.path()));
    }

    #[test]
    fn is_jj_repo_true_for_colocated_repo() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::create_dir(dir.path().join(".jj")).unwrap();
        assert!(JjWorkspace::is_jj_repo(dir.path()));
    }

    #[test]
    fn new_returns_error_for_non_jj_directory() {
        let dir = TempDir::new().unwrap();
        let result = JjWorkspace::new(dir.path().to_path_buf());
        assert!(matches!(result, Err(JjError::NotAJjRepo)));
    }

    #[test]
    fn new_succeeds_for_jj_repo() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join(".jj")).unwrap();
        let workspace = JjWorkspace::new(dir.path().to_path_buf()).unwrap();
        assert_eq!(workspace.repo_path, dir.path());
    }

    #[test]
    fn create_workspace_makes_new_workspace_at_path() {
        let Some(dir) = setup_test_jj_repo() else {
            return;
        };
        let ws = JjWorkspace::new(dir.path().to_path_buf()).unwrap();

        let target_parent = TempDir::new().unwrap();
        let target = target_parent.path().join("ws");

        ws.create_workspace(&target, None, None).unwrap();

        assert!(target.exists(), "workspace directory should be created");
        assert!(
            target.join(".jj").exists(),
            "workspace should have its own .jj marker"
        );
    }

    #[test]
    fn create_workspace_errors_when_path_already_exists() {
        let Some(dir) = setup_test_jj_repo() else {
            return;
        };
        let ws = JjWorkspace::new(dir.path().to_path_buf()).unwrap();

        let occupied = TempDir::new().unwrap();
        let result = ws.create_workspace(occupied.path(), None, None);

        assert!(matches!(result, Err(JjError::WorkspaceAlreadyExists(_))));
    }

    #[test]
    fn create_workspace_with_revision_sets_parent_to_that_revision() {
        let Some(dir) = setup_test_jj_repo() else {
            return;
        };

        // Create a named bookmark we can ask jj to branch from.
        let describe = std::process::Command::new("jj")
            .args(["describe", "-m", "base commit"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        if !describe.status.success() {
            // Some jj configs (e.g. immutable_heads aliases referencing
            // main@origin) make describe fail in a fresh repo. Skip rather
            // than fail the test — the codepath is still exercised.
            return;
        }
        let bookmark = std::process::Command::new("jj")
            .args(["bookmark", "create", "base", "-r", "@"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        if !bookmark.status.success() {
            return;
        }

        let ws = JjWorkspace::new(dir.path().to_path_buf()).unwrap();
        let target_parent = TempDir::new().unwrap();
        let target = target_parent.path().join("ws-at-base");

        ws.create_workspace(&target, Some("base"), None).unwrap();

        // The new workspace's parent (@-) should be our `base` bookmark.
        let parent = std::process::Command::new("jj")
            .args(["log", "-r", "@-", "-T", "bookmarks", "--no-graph"])
            .current_dir(&target)
            .output()
            .unwrap();
        let parent_out = String::from_utf8_lossy(&parent.stdout);
        assert!(
            parent_out.contains("base"),
            "@- of new workspace should carry the base bookmark; got: {parent_out}"
        );
    }

    #[test]
    fn remove_workspace_deletes_directory_and_forgets_in_main_repo() {
        let Some(dir) = setup_test_jj_repo() else {
            return;
        };
        let ws = JjWorkspace::new(dir.path().to_path_buf()).unwrap();
        let target_parent = TempDir::new().unwrap();
        let target = target_parent.path().join("victim");
        ws.create_workspace(&target, None, None).unwrap();
        assert!(target.exists());

        ws.remove_workspace(&target).unwrap();

        assert!(!target.exists(), "workspace dir should be removed");

        // jj should no longer list the forgotten workspace.
        let listing = std::process::Command::new("jj")
            .args(["workspace", "list", "-T", "name ++ \"\\n\""])
            .current_dir(dir.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&listing.stdout);
        assert!(
            !stdout.lines().any(|l| l == "victim"),
            "workspace 'victim' should be forgotten; got: {stdout}"
        );
    }

    #[test]
    fn create_workspace_cleans_up_when_revision_invalid() {
        // Repro: when the revset doesn't resolve, jj's `workspace add -r` has
        // already created the workspace directory and registered it in the
        // main repo before erroring out. Our wrapper must roll that back so
        // the caller sees the error AND a clean disk + clean workspace list.
        let Some(dir) = setup_test_jj_repo() else {
            return;
        };
        let ws = JjWorkspace::new(dir.path().to_path_buf()).unwrap();
        let target_parent = TempDir::new().unwrap();
        let target = target_parent.path().join("partial");
        let unique_name = "partial-bad-rev";
        let bad_revision = "no-such-revision-xyz-aoe-test";

        let result = ws.create_workspace(&target, Some(bad_revision), Some(unique_name));
        assert!(
            result.is_err(),
            "create_workspace must fail when revset doesn't resolve"
        );

        assert!(
            !target.exists(),
            "workspace dir must be cleaned up after failed add; left at {}",
            target.display()
        );

        let listing = std::process::Command::new("jj")
            .args(["workspace", "list", "-T", "name ++ \"\\n\""])
            .current_dir(dir.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&listing.stdout);
        assert!(
            !stdout.lines().any(|l| l == unique_name),
            "workspace '{unique_name}' must not be left registered in main repo; got: {stdout}"
        );
    }

    #[test]
    fn create_workspace_with_explicit_name_uses_that_name_in_jj_listing() {
        let Some(dir) = setup_test_jj_repo() else {
            return;
        };
        let ws = JjWorkspace::new(dir.path().to_path_buf()).unwrap();
        let target_parent = TempDir::new().unwrap();
        // Path basename intentionally differs from the workspace name to
        // prove the name is taken from the explicit arg, not the path.
        let target = target_parent.path().join("path-basename");

        ws.create_workspace(&target, None, Some("explicit-name"))
            .unwrap();

        let listing = std::process::Command::new("jj")
            .args(["workspace", "list", "-T", "name ++ \"\\n\""])
            .current_dir(dir.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&listing.stdout);
        assert!(
            stdout.lines().any(|l| l == "explicit-name"),
            "workspace should be named 'explicit-name'; got: {stdout}"
        );
        assert!(
            !stdout.lines().any(|l| l == "path-basename"),
            "workspace should NOT use path basename when name is given; got: {stdout}"
        );
    }

    #[test]
    fn list_workspaces_returns_default_for_fresh_repo() {
        let Some(dir) = setup_test_jj_repo() else {
            return;
        };
        let ws = JjWorkspace::new(dir.path().to_path_buf()).unwrap();
        let entries = ws.list_workspaces().unwrap();
        assert!(
            entries.iter().any(|e| e.name == "default"),
            "expected 'default' workspace, got {entries:?}"
        );
    }

    #[test]
    fn list_workspaces_includes_added_workspace() {
        let Some(dir) = setup_test_jj_repo() else {
            return;
        };
        let ws = JjWorkspace::new(dir.path().to_path_buf()).unwrap();
        let target_parent = TempDir::new().unwrap();
        let target = target_parent.path().join("extra");
        ws.create_workspace(&target, None, Some("extra")).unwrap();

        let entries = ws.list_workspaces().unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"default"), "got {names:?}");
        assert!(names.contains(&"extra"), "got {names:?}");
        // Path on the 'extra' entry should be the workspace root we created.
        let extra_entry = entries.iter().find(|e| e.name == "extra").unwrap();
        assert_eq!(
            extra_entry.path.canonicalize().unwrap(),
            target.canonicalize().unwrap(),
            "expected path {} got {}",
            target.display(),
            extra_entry.path.display()
        );
    }

    #[test]
    fn remove_workspace_errors_when_path_missing() {
        let Some(dir) = setup_test_jj_repo() else {
            return;
        };
        let ws = JjWorkspace::new(dir.path().to_path_buf()).unwrap();
        let nonexistent = dir.path().join("does-not-exist");
        let result = ws.remove_workspace(&nonexistent);
        assert!(matches!(result, Err(JjError::WorkspaceNotFound(_))));
    }
}
