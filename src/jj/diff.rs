//! jj-native diff computation, mirroring `crate::git::diff`.
//!
//! Used when `repo_path` points at a jj workspace (only `.jj/`, no usable
//! `.git/`). Shells out to the `jj` CLI and reuses the diff types in
//! `crate::git::diff` so render code is unchanged.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use similar::{ChangeTag, TextDiff};

use super::error::{JjError, Result};
use crate::git::diff::{DiffFile, DiffHunk, DiffLine, FileDiff, FileStatus};

/// Run a jj subcommand from `repo_path` and return captured stdout. Treats
/// a non-zero exit as a `CommandFailed` error carrying jj's stderr.
fn run_jj(repo_path: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("jj")
        .args(args)
        .current_dir(repo_path)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(JjError::CommandFailed(stderr));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Returns true when `revset` resolves in `repo_path`. Used to detect
/// missing-base before running a diff that would otherwise fail loudly.
fn revset_exists(repo_path: &Path, revset: &str) -> bool {
    Command::new("jj")
        .args([
            "log",
            "-r",
            revset,
            "--no-graph",
            "-T",
            "''",
            "--limit",
            "1",
        ])
        .current_dir(repo_path)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Pick the merge-base-equivalent revset between `@` and `base`. jj's
/// `fork_point()` is the closest common ancestor, matching how the git
/// path uses `git merge-base` for GitHub-style PR diffs.
fn fork_point_revset(base: &str) -> String {
    format!("fork_point(@ | {})", base)
}

/// List changed files between the fork-point of `@` and `base` and `@`.
/// Mirrors `crate::git::diff::compute_changed_files`.
pub fn compute_changed_files(repo_path: &Path, base: &str) -> Result<Vec<DiffFile>> {
    if !revset_exists(repo_path, base) {
        return Ok(Vec::new());
    }
    let from = fork_point_revset(base);
    let summary = run_jj(
        repo_path,
        &["diff", "--summary", "--from", &from, "--to", "@"],
    )?;
    let git_diff = run_jj(
        repo_path,
        &["diff", "--git", "--no-pager", "--from", &from, "--to", "@"],
    )?;
    let stats = parse_git_diff_stats(&git_diff);

    let mut files = Vec::new();
    for line in summary.lines() {
        let Some((status_char, path)) = parse_summary_line(line) else {
            continue;
        };
        let status = match status_char {
            'A' => FileStatus::Added,
            'M' => FileStatus::Modified,
            'D' => FileStatus::Deleted,
            'R' => FileStatus::Renamed,
            'C' => FileStatus::Copied,
            _ => continue,
        };
        let path_buf = PathBuf::from(path);
        let (additions, deletions) = stats.get(&path_buf).copied().unwrap_or((0, 0));
        files.push(DiffFile {
            path: path_buf,
            old_path: None,
            status,
            additions,
            deletions,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// Parse one `jj diff --summary` line: `"<X> <path>"` where X is A/M/D/R/C.
fn parse_summary_line(line: &str) -> Option<(char, &str)> {
    let mut chars = line.char_indices();
    let (_, status) = chars.next()?;
    let (sep_idx, sep) = chars.next()?;
    if sep != ' ' {
        return None;
    }
    let path_start = sep_idx + sep.len_utf8();
    Some((status, &line[path_start..]))
}

/// Walk a unified-diff blob and accumulate (additions, deletions) per path.
/// Uses the b-side path when available (additions, modifications) and the
/// a-side path for deletions (`+++ /dev/null`).
fn parse_git_diff_stats(diff: &str) -> HashMap<PathBuf, (usize, usize)> {
    let mut stats: HashMap<PathBuf, (usize, usize)> = HashMap::new();
    let mut a_path: Option<PathBuf> = None;
    let mut b_path: Option<PathBuf> = None;
    let mut in_hunk = false;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            a_path = None;
            b_path = None;
            in_hunk = false;
            continue;
        }
        if line == "--- /dev/null" {
            a_path = None;
            continue;
        }
        if let Some(p) = line.strip_prefix("--- a/") {
            a_path = Some(PathBuf::from(p));
            continue;
        }
        if line == "+++ /dev/null" {
            b_path = None;
            continue;
        }
        if let Some(p) = line.strip_prefix("+++ b/") {
            b_path = Some(PathBuf::from(p));
            in_hunk = false;
            continue;
        }
        if line.starts_with("@@ ") {
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            continue;
        }
        let path = b_path.as_ref().or(a_path.as_ref());
        let Some(path) = path else { continue };
        let entry = stats.entry(path.clone()).or_insert((0, 0));
        if line.starts_with('+') {
            entry.0 += 1;
        } else if line.starts_with('-') {
            entry.1 += 1;
        }
    }
    stats
}

/// Compute the full diff for a single file using the fork-point of `base`
/// and `@` as the base content, and the working copy as the new content.
pub fn compute_file_diff(
    repo_path: &Path,
    file_path: &Path,
    base: &str,
    context_lines: usize,
) -> Result<FileDiff> {
    let from = if revset_exists(repo_path, base) {
        fork_point_revset(base)
    } else {
        // Fall back to comparing against the parent of `@`. Better than failing
        // outright, matches how git's get_merge_base_tree falls back.
        "@-".to_string()
    };

    let path_str = file_path
        .to_str()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "non-utf8 path"))?;

    let old_bytes = jj_file_show(repo_path, &from, path_str);
    let old_is_binary = old_bytes
        .as_ref()
        .map(|b| is_binary_bytes(b))
        .unwrap_or(false);

    let full_path = repo_path.join(file_path);
    let new_bytes = if full_path.exists() {
        std::fs::read(&full_path).ok()
    } else {
        None
    };
    let new_is_binary = new_bytes
        .as_ref()
        .map(|b| is_binary_bytes(b))
        .unwrap_or(false);

    let is_binary = old_is_binary || new_is_binary;

    let old_content = old_bytes
        .clone()
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default();
    let new_content = new_bytes
        .clone()
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default();

    let status = if old_bytes.is_none() && new_bytes.is_some() {
        FileStatus::Added
    } else if old_bytes.is_some() && new_bytes.is_none() {
        FileStatus::Deleted
    } else {
        FileStatus::Modified
    };

    if is_binary {
        return Ok(FileDiff {
            file: DiffFile {
                path: file_path.to_path_buf(),
                old_path: None,
                status,
                additions: 0,
                deletions: 0,
            },
            hunks: Vec::new(),
            is_binary: true,
        });
    }

    let text_diff = TextDiff::from_lines(&old_content, &new_content);
    let mut hunks = Vec::new();
    let mut additions = 0usize;
    let mut deletions = 0usize;

    for group in text_diff.grouped_ops(context_lines) {
        let mut hunk_lines = Vec::new();
        let mut old_start = None;
        let mut new_start = None;
        let mut old_count = 0usize;
        let mut new_count = 0usize;

        for op in &group {
            for change in text_diff.iter_changes(op) {
                let tag = change.tag();
                let content = change.value().to_string();

                match tag {
                    ChangeTag::Delete => {
                        deletions += 1;
                        old_count += 1;
                    }
                    ChangeTag::Insert => {
                        additions += 1;
                        new_count += 1;
                    }
                    ChangeTag::Equal => {
                        old_count += 1;
                        new_count += 1;
                    }
                }

                if old_start.is_none() {
                    old_start = change.old_index();
                }
                if new_start.is_none() {
                    new_start = change.new_index();
                }

                hunk_lines.push(DiffLine {
                    tag,
                    old_line_num: change.old_index().map(|i| i + 1),
                    new_line_num: change.new_index().map(|i| i + 1),
                    content,
                });
            }
        }

        if !hunk_lines.is_empty() {
            hunks.push(DiffHunk {
                old_start: old_start.map(|i| i + 1).unwrap_or(1),
                old_lines: old_count,
                new_start: new_start.map(|i| i + 1).unwrap_or(1),
                new_lines: new_count,
                lines: hunk_lines,
            });
        }
    }

    Ok(FileDiff {
        file: DiffFile {
            path: file_path.to_path_buf(),
            old_path: None,
            status,
            additions,
            deletions,
        },
        hunks,
        is_binary: false,
    })
}

/// Read raw bytes of a file at a given revision via `jj file show`.
/// Returns `None` if the file does not exist in that revision.
fn jj_file_show(repo_path: &Path, revset: &str, path: &str) -> Option<Vec<u8>> {
    let output = Command::new("jj")
        .args(["file", "show", "-r", revset, "--", path])
        .current_dir(repo_path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(output.stdout)
}

fn is_binary_bytes(content: &[u8]) -> bool {
    content.iter().take(8000).any(|&b| b == 0)
}

/// Return the names of local bookmarks in this repo. Sorted with `main`
/// or `master` first when present, mirroring `git::diff::list_branches`.
///
/// `jj bookmark list` emits one row per local + tracked-remote pair, so a
/// bookmark `main` tracking `main@origin` produces two rows both named
/// `main`. Filtering to non-remote rows would also drop bookmarks that
/// only live on a remote, so we just dedupe by name instead.
pub fn list_branches(repo_path: &Path) -> Result<Vec<String>> {
    let out = run_jj(repo_path, &["bookmark", "list", "-T", "name ++ \"\\n\""])?;
    let mut seen = std::collections::HashSet::new();
    let mut branches: Vec<String> = out
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .filter(|s| seen.insert(s.clone()))
        .collect();
    branches.sort_by(|a, b| {
        let a_is_main = a == "main" || a == "master";
        let b_is_main = b == "main" || b == "master";
        match (a_is_main, b_is_main) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.cmp(b),
        }
    });
    Ok(branches)
}

/// Pick a default base bookmark. Prefers `trunk()` when configured, then
/// falls back to `main` or `master` if those bookmarks exist locally.
///
/// Uses `bookmarks.map(|b| b.name())` rather than the bare `bookmarks`
/// keyword: the latter renders divergent local/remote bookmarks as
/// `main*`, which then bubbles up to revset queries as
/// `bookmark main* not found`.
pub fn get_default_branch(repo_path: &Path) -> Result<String> {
    let trunk = run_jj(
        repo_path,
        &[
            "log",
            "-r",
            "trunk()",
            "--no-graph",
            "-T",
            "bookmarks.map(|b| b.name()).join(\" \") ++ \"\\n\"",
            "--limit",
            "1",
        ],
    )
    .ok();
    if let Some(out) = trunk {
        if let Some(name) = out.lines().find_map(|l| {
            let trimmed = l.trim();
            (!trimmed.is_empty()).then(|| trimmed.split_whitespace().next().unwrap().to_string())
        }) {
            return Ok(name);
        }
    }

    let branches = list_branches(repo_path)?;
    for candidate in ["main", "master"] {
        if branches.iter().any(|b| b == candidate) {
            return Ok(candidate.to_string());
        }
    }
    branches
        .into_iter()
        .next()
        .ok_or_else(|| JjError::CommandFailed("no bookmarks in jj repo".to_string()))
}

/// Return a warning message if the diff against `base` would not reflect a
/// proper PR-style merge-base. Mirrors `git::diff::check_merge_base_status`.
pub fn check_merge_base_status(repo_path: &Path, base: &str) -> Option<String> {
    if !revset_exists(repo_path, base) {
        return Some(format!(
            "Bookmark '{}' not found. Diff may include unrelated changes.",
            base
        ));
    }
    if !revset_exists(repo_path, &fork_point_revset(base)) {
        return Some(format!(
            "No common ancestor between @ and '{}'. Diff is comparing directly and may include \
             unrelated changes.",
            base
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Initialize an isolated jj repo and return both the repo dir and a
    /// fresh "home" dir whose env vars callers must export when shelling
    /// out, so our tests don't pick up the user's `revset-aliases` (which
    /// commonly reference `main@origin` from real workflows).
    fn setup_jj_repo() -> Option<(TempDir, TempDir)> {
        let home = TempDir::new().ok()?;
        let repo = TempDir::new().ok()?;
        let status = Command::new("jj")
            .args(["git", "init", repo.path().to_str()?])
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .output()
            .ok()?;
        if !status.status.success() {
            return None;
        }
        Some((repo, home))
    }

    /// Run `jj` with `args` against `repo`, with HOME/XDG_CONFIG_HOME pointed
    /// at `home`. Panics on failure -- tests use `?`-style early skip via
    /// the optional setup.
    fn jj(repo: &Path, home: &Path, args: &[&str]) {
        let out = Command::new("jj")
            .args(args)
            .current_dir(repo)
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home)
            .output()
            .expect("jj invocation");
        assert!(
            out.status.success(),
            "jj {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Same as `run_jj` but with environment isolation; used to keep test
    /// invocations of the production functions deterministic.
    fn with_isolated_env<F, R>(home: &Path, f: F) -> R
    where
        F: FnOnce() -> R,
    {
        let prev_home = std::env::var_os("HOME");
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        // SAFETY: tests run with `--test-threads=1` for the jj test cases? No,
        // nextest runs in separate processes per test by default, so env
        // mutation here is process-local. Restore on the way out for the
        // single-process fallback (`cargo test` without --test-threads=1).
        std::env::set_var("HOME", home);
        std::env::set_var("XDG_CONFIG_HOME", home);
        let result = f();
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        result
    }

    #[test]
    fn compute_changed_files_lists_added_modified_deleted() {
        let Some((repo, home)) = setup_jj_repo() else {
            return;
        };
        // Base: a.txt with one line; b.txt with two lines.
        fs::write(repo.path().join("a.txt"), "alpha\n").unwrap();
        fs::write(repo.path().join("b.txt"), "one\ntwo\n").unwrap();
        jj(repo.path(), home.path(), &["describe", "-m", "base"]);
        jj(
            repo.path(),
            home.path(),
            &["bookmark", "create", "main", "-r", "@"],
        );
        jj(repo.path(), home.path(), &["new", "-m", "feature"]);
        // Modify a.txt, delete b.txt, add c.txt.
        fs::write(repo.path().join("a.txt"), "alpha-modified\n").unwrap();
        fs::remove_file(repo.path().join("b.txt")).unwrap();
        fs::write(repo.path().join("c.txt"), "added\n").unwrap();

        let files =
            with_isolated_env(home.path(), || compute_changed_files(repo.path(), "main")).unwrap();

        let by_path: HashMap<PathBuf, &DiffFile> =
            files.iter().map(|f| (f.path.clone(), f)).collect();
        assert_eq!(
            by_path.get(Path::new("a.txt")).map(|f| f.status),
            Some(FileStatus::Modified),
            "files: {files:?}"
        );
        assert_eq!(
            by_path.get(Path::new("b.txt")).map(|f| f.status),
            Some(FileStatus::Deleted),
            "files: {files:?}"
        );
        assert_eq!(
            by_path.get(Path::new("c.txt")).map(|f| f.status),
            Some(FileStatus::Added),
            "files: {files:?}"
        );
    }

    #[test]
    fn compute_changed_files_counts_additions_and_deletions() {
        let Some((repo, home)) = setup_jj_repo() else {
            return;
        };
        fs::write(repo.path().join("f.txt"), "a\nb\nc\n").unwrap();
        jj(repo.path(), home.path(), &["describe", "-m", "base"]);
        jj(
            repo.path(),
            home.path(),
            &["bookmark", "create", "main", "-r", "@"],
        );
        jj(repo.path(), home.path(), &["new", "-m", "feature"]);
        fs::write(repo.path().join("f.txt"), "a\nB\nC\nD\n").unwrap();

        let files =
            with_isolated_env(home.path(), || compute_changed_files(repo.path(), "main")).unwrap();
        let f = files.iter().find(|f| f.path == Path::new("f.txt")).unwrap();
        assert!(f.additions > 0, "expected additions > 0, got {f:?}");
        assert!(f.deletions > 0, "expected deletions > 0, got {f:?}");
    }

    #[test]
    fn compute_file_diff_for_modified_file_has_hunks() {
        let Some((repo, home)) = setup_jj_repo() else {
            return;
        };
        fs::write(repo.path().join("f.txt"), "one\ntwo\nthree\n").unwrap();
        jj(repo.path(), home.path(), &["describe", "-m", "base"]);
        jj(
            repo.path(),
            home.path(),
            &["bookmark", "create", "main", "-r", "@"],
        );
        jj(repo.path(), home.path(), &["new", "-m", "feature"]);
        fs::write(repo.path().join("f.txt"), "one\ntwo CHANGED\nthree\n").unwrap();

        let diff = with_isolated_env(home.path(), || {
            compute_file_diff(repo.path(), Path::new("f.txt"), "main", 3)
        })
        .unwrap();
        assert!(!diff.is_binary);
        assert_eq!(diff.file.status, FileStatus::Modified);
        assert!(!diff.hunks.is_empty(), "should produce at least one hunk");
        assert!(diff.file.additions >= 1);
        assert!(diff.file.deletions >= 1);
    }

    #[test]
    fn compute_file_diff_for_added_file_marks_added() {
        let Some((repo, home)) = setup_jj_repo() else {
            return;
        };
        fs::write(repo.path().join("seed.txt"), "seed\n").unwrap();
        jj(repo.path(), home.path(), &["describe", "-m", "base"]);
        jj(
            repo.path(),
            home.path(),
            &["bookmark", "create", "main", "-r", "@"],
        );
        jj(repo.path(), home.path(), &["new", "-m", "feature"]);
        fs::write(repo.path().join("new.txt"), "fresh\n").unwrap();

        let diff = with_isolated_env(home.path(), || {
            compute_file_diff(repo.path(), Path::new("new.txt"), "main", 3)
        })
        .unwrap();
        assert_eq!(diff.file.status, FileStatus::Added);
        assert!(diff.file.additions >= 1);
        assert_eq!(diff.file.deletions, 0);
    }

    #[test]
    fn list_branches_includes_local_bookmarks() {
        let Some((repo, home)) = setup_jj_repo() else {
            return;
        };
        jj(repo.path(), home.path(), &["describe", "-m", "base"]);
        jj(
            repo.path(),
            home.path(),
            &["bookmark", "create", "main", "-r", "@"],
        );
        jj(
            repo.path(),
            home.path(),
            &["bookmark", "create", "feature", "-r", "@"],
        );

        let branches = with_isolated_env(home.path(), || list_branches(repo.path())).unwrap();
        assert!(branches.contains(&"main".to_string()), "got {branches:?}");
        assert!(
            branches.contains(&"feature".to_string()),
            "got {branches:?}"
        );
        // main should sort first.
        assert_eq!(branches.first().map(String::as_str), Some("main"));
    }

    #[test]
    fn get_default_branch_returns_main_when_present() {
        let Some((repo, home)) = setup_jj_repo() else {
            return;
        };
        jj(repo.path(), home.path(), &["describe", "-m", "base"]);
        jj(
            repo.path(),
            home.path(),
            &["bookmark", "create", "main", "-r", "@"],
        );
        let name = with_isolated_env(home.path(), || get_default_branch(repo.path())).unwrap();
        assert_eq!(name, "main");
    }

    #[test]
    fn check_merge_base_status_warns_on_missing_bookmark() {
        let Some((repo, home)) = setup_jj_repo() else {
            return;
        };
        jj(repo.path(), home.path(), &["describe", "-m", "base"]);
        let warn = with_isolated_env(home.path(), || check_merge_base_status(repo.path(), "nope"));
        assert!(warn.is_some(), "expected warning for missing bookmark");
        assert!(warn.unwrap().contains("not found"));
    }

    /// Regression: when local `main` and `main@origin` diverge, jj's commit
    /// template renders `bookmarks` as `main*`. get_default_branch used to
    /// pick that up verbatim, then revset queries failed with
    /// "bookmark main* not found".
    #[test]
    fn get_default_branch_strips_divergence_marker() {
        let Some((repo, home)) = setup_jj_repo() else {
            return;
        };
        fs::write(repo.path().join("seed.txt"), "seed\n").unwrap();
        jj(repo.path(), home.path(), &["describe", "-m", "base"]);
        jj(
            repo.path(),
            home.path(),
            &["bookmark", "create", "main", "-r", "@"],
        );
        // Add a remote and start tracking `main@origin`. jj reports the
        // bookmark as divergent (no remote target yet) and the bare
        // `bookmarks` template renders `main*`.
        jj(
            repo.path(),
            home.path(),
            &[
                "git",
                "remote",
                "add",
                "origin",
                "git@example.com:test/repo.git",
            ],
        );
        let _ = Command::new("jj")
            .args(["bookmark", "track", "main@origin"])
            .current_dir(repo.path())
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .output();

        let name = with_isolated_env(home.path(), || get_default_branch(repo.path())).unwrap();
        assert_eq!(
            name, "main",
            "default branch must not include divergence marker (`*`); got {name:?}"
        );
    }

    /// `jj bookmark list` emits one row per local + tracked-remote pair.
    /// list_branches must dedupe so the picker doesn't show "main main".
    #[test]
    fn list_branches_dedupes_local_and_remote_rows() {
        let Some((repo, home)) = setup_jj_repo() else {
            return;
        };
        jj(repo.path(), home.path(), &["describe", "-m", "base"]);
        jj(
            repo.path(),
            home.path(),
            &["bookmark", "create", "main", "-r", "@"],
        );
        jj(
            repo.path(),
            home.path(),
            &[
                "git",
                "remote",
                "add",
                "origin",
                "git@example.com:test/repo.git",
            ],
        );
        let _ = Command::new("jj")
            .args(["bookmark", "track", "main@origin"])
            .current_dir(repo.path())
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .output();

        let branches = with_isolated_env(home.path(), || list_branches(repo.path())).unwrap();
        let mains: Vec<&String> = branches.iter().filter(|b| b.as_str() == "main").collect();
        assert_eq!(
            mains.len(),
            1,
            "expected exactly one 'main' entry; got {branches:?}"
        );
    }

    #[test]
    fn check_merge_base_status_ok_when_bookmark_exists() {
        let Some((repo, home)) = setup_jj_repo() else {
            return;
        };
        jj(repo.path(), home.path(), &["describe", "-m", "base"]);
        jj(
            repo.path(),
            home.path(),
            &["bookmark", "create", "main", "-r", "@"],
        );
        let warn = with_isolated_env(home.path(), || check_merge_base_status(repo.path(), "main"));
        assert!(warn.is_none(), "expected no warning, got {warn:?}");
    }

    #[test]
    fn parse_summary_line_handles_paths_with_spaces() {
        assert_eq!(
            parse_summary_line("M path with spaces.txt"),
            Some(('M', "path with spaces.txt"))
        );
        assert_eq!(
            parse_summary_line("A simple.txt"),
            Some(('A', "simple.txt"))
        );
    }

    #[test]
    fn parse_git_diff_stats_counts_per_file() {
        let diff = "diff --git a/foo.txt b/foo.txt\n\
                    index 1234..5678 100644\n\
                    --- a/foo.txt\n\
                    +++ b/foo.txt\n\
                    @@ -1,2 +1,2 @@\n\
                    -old\n\
                    +new\n\
                    diff --git a/bar.txt b/bar.txt\n\
                    new file mode 100644\n\
                    index 0000..1234\n\
                    --- /dev/null\n\
                    +++ b/bar.txt\n\
                    @@ -0,0 +1,2 @@\n\
                    +line1\n\
                    +line2\n";
        let stats = parse_git_diff_stats(diff);
        assert_eq!(stats.get(&PathBuf::from("foo.txt")), Some(&(1, 1)));
        assert_eq!(stats.get(&PathBuf::from("bar.txt")), Some(&(2, 0)));
    }

    #[test]
    fn parse_git_diff_stats_counts_deletions_against_a_path() {
        let diff = "diff --git a/foo.txt b/foo.txt\n\
                    deleted file mode 100644\n\
                    index 1234..0000\n\
                    --- a/foo.txt\n\
                    +++ /dev/null\n\
                    @@ -1,2 +0,0 @@\n\
                    -line1\n\
                    -line2\n";
        let stats = parse_git_diff_stats(diff);
        assert_eq!(stats.get(&PathBuf::from("foo.txt")), Some(&(0, 2)));
    }
}
