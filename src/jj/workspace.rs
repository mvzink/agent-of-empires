//! `JjWorkspace` — jj workspace lifecycle. jj's "workspace" is the equivalent
//! concept to a git "worktree": an additional working copy attached to the
//! same repo. Each workspace has its own working-copy commit (`@`); unlike
//! git worktrees there is no bookmark/branch to check out.

use std::path::{Path, PathBuf};

use super::error::{JjError, Result};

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
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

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
}
