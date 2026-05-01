//! Instance creation and cleanup utilities.
//!
//! This module provides shared logic for building new session instances,
//! used by both synchronous (TUI operations) and asynchronous (background poller) code paths.

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use chrono::Utc;

use crate::containers::{self, ContainerRuntimeInterface};
use crate::git::template::{resolve_template, TemplateVars};
use crate::git::GitWorktree;
use crate::jj::JjWorkspace;

use super::{
    civilizations, Config, Instance, JjWorkspaceInfo, SandboxInfo, WorkspaceInfo, WorkspaceRepo,
    WorktreeInfo,
};

/// Parameters for creating a new session instance.
#[derive(Debug, Clone)]
pub struct InstanceParams {
    pub title: String,
    pub path: String,
    pub group: String,
    pub tool: String,
    pub worktree_branch: Option<String>,
    pub create_new_branch: bool,
    pub sandbox: bool,
    /// The sandbox image to use. Required when sandbox is true.
    pub sandbox_image: String,
    pub yolo_mode: bool,
    /// Additional environment entries for the container.
    /// `KEY` = pass through from host, `KEY=VALUE` = set explicitly.
    pub extra_env: Vec<String>,
    /// Extra arguments to append after the agent binary
    pub extra_args: String,
    /// Command override for the agent binary (replaces the default binary)
    pub command_override: String,
    /// Additional repository paths for multi-repo workspace mode
    pub extra_repo_paths: Vec<String>,
}

/// Result of building an instance, tracking what was created for cleanup purposes.
pub struct BuildResult {
    pub instance: Instance,
    /// Path to worktree if one was created and managed by aoe
    pub created_worktree: Option<CreatedWorktree>,
    /// Workspace worktrees created during build (for cleanup)
    pub created_workspace_worktrees: Vec<CreatedWorktree>,
    /// jj workspace created by aoe, captured for rollback on later failure
    pub created_jj_workspace: Option<CreatedJjWorkspace>,
}

/// Info about a worktree created during instance building.
pub struct CreatedWorktree {
    pub path: PathBuf,
    pub main_repo_path: PathBuf,
}

/// Info about a jj workspace created during instance building.
pub struct CreatedJjWorkspace {
    pub path: PathBuf,
    pub main_repo_path: PathBuf,
}

/// Compute the on-disk path for a new jj workspace by expanding a template.
/// `main_repo` is the canonical path to the jj repo root; the template's
/// `{repo-name}` resolves to its file name and relative templates resolve
/// against the repo's parent directory (matching the worktree convention).
pub fn compute_jj_workspace_path(
    main_repo: &Path,
    template: &str,
    revset: &str,
    session_id: &str,
) -> Result<PathBuf> {
    let repo_name = main_repo
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "repo".to_string());
    let base_path = main_repo
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| main_repo.to_path_buf());

    let vars = TemplateVars {
        repo_name,
        branch: revset.to_string(),
        session_id: session_id.to_string(),
        base_path,
    };
    Ok(resolve_template(template, &vars)?)
}

/// Result of creating a multi-repo workspace.
pub struct WorkspaceResult {
    pub workspace_info: WorkspaceInfo,
    pub created_worktrees: Vec<CreatedWorktree>,
    pub workspace_path: PathBuf,
}

/// Create a multi-repo workspace with worktrees for each repository.
///
/// Validates repo paths, detects name collisions, creates worktrees inside
/// a shared workspace directory, and rolls back on any error.
pub fn create_workspace(
    primary_path: &std::path::Path,
    extra_repo_paths: &[PathBuf],
    branch: &str,
    create_new_branch: bool,
    workspace_template: &str,
) -> Result<WorkspaceResult> {
    let primary_main_repo = GitWorktree::find_main_repo(primary_path)?;
    let primary_git_wt = GitWorktree::new(primary_main_repo)?;

    let session_id = uuid::Uuid::new_v4().to_string();
    let session_id_short = &session_id[..8];

    let workspace_path =
        primary_git_wt.compute_path(branch, workspace_template, session_id_short)?;
    let workspace_dir = workspace_path.to_string_lossy().to_string();
    std::fs::create_dir_all(&workspace_path)?;

    let all_repo_paths: Vec<PathBuf> = std::iter::once(primary_path.to_path_buf())
        .chain(
            extra_repo_paths
                .iter()
                .map(|r| r.canonicalize().unwrap_or_else(|_| r.clone())),
        )
        .collect();

    // Check for duplicate repo directory names
    let mut seen_names = std::collections::HashSet::new();
    for repo_path in &all_repo_paths {
        let name = repo_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "repo".to_string());
        if !seen_names.insert(name.clone()) {
            let _ = std::fs::remove_dir_all(&workspace_path);
            bail!(
                "Duplicate repository name '{}' in workspace\n\
                 Tip: Rename one of the directories to avoid the collision",
                name
            );
        }
    }

    let mut repos = Vec::new();
    let mut created_worktrees: Vec<CreatedWorktree> = Vec::new();

    let cleanup = |created: &[CreatedWorktree], ws_path: &std::path::Path| {
        for wt in created {
            if let Ok(git_wt) = GitWorktree::new(wt.main_repo_path.clone()) {
                let _ = git_wt.remove_worktree(&wt.path, false);
            }
        }
        let _ = std::fs::remove_dir_all(ws_path);
    };

    for repo_path in &all_repo_paths {
        if !GitWorktree::is_git_repo(repo_path) {
            cleanup(&created_worktrees, &workspace_path);
            bail!(
                "Path is not in a git repository: {}\n\
                 Tip: All --repo paths must be git repositories",
                repo_path.display()
            );
        }

        let main_repo_path_raw = GitWorktree::find_main_repo(repo_path)?;
        let main_repo_path = main_repo_path_raw
            .canonicalize()
            .unwrap_or(main_repo_path_raw);
        let git_wt = GitWorktree::new(main_repo_path.clone())?;

        let repo_name = repo_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "repo".to_string());

        let worktree_subdir = workspace_path.join(&repo_name);

        if let Err(e) = git_wt.create_worktree(branch, &worktree_subdir, create_new_branch) {
            cleanup(&created_worktrees, &workspace_path);
            bail!("Failed to create worktree for {}: {}", repo_name, e);
        }

        created_worktrees.push(CreatedWorktree {
            path: worktree_subdir.clone(),
            main_repo_path: main_repo_path.clone(),
        });

        repos.push(WorkspaceRepo {
            name: repo_name,
            source_path: repo_path.to_string_lossy().to_string(),
            branch: branch.to_string(),
            worktree_path: worktree_subdir.to_string_lossy().to_string(),
            main_repo_path: main_repo_path.to_string_lossy().to_string(),
            managed_by_aoe: true,
        });
    }

    Ok(WorkspaceResult {
        workspace_info: WorkspaceInfo {
            branch: branch.to_string(),
            workspace_dir,
            repos,
            created_at: Utc::now(),
            cleanup_on_delete: true,
        },
        created_worktrees,
        workspace_path,
    })
}

/// Build an instance with all setup (worktree resolution, sandbox config).
///
/// This does NOT start the instance or create Docker containers - that happens
/// separately via `instance.start()`. This separation allows for proper cleanup
/// if starting fails.
pub fn build_instance(
    params: InstanceParams,
    existing_titles: &[&str],
    profile: &str,
) -> Result<BuildResult> {
    // Host-only agents (e.g. settl) cannot run in a sandbox or use worktrees.
    let is_host_only = crate::agents::get_agent(&params.tool).is_some_and(|a| a.host_only);
    if is_host_only && params.sandbox {
        bail!(
            "{} can only run on the host, not in a sandbox.",
            params.tool
        );
    }
    if is_host_only && params.worktree_branch.is_some() {
        bail!("{} does not support worktree mode.", params.tool);
    }

    if params.sandbox {
        let runtime = containers::get_container_runtime();
        if !runtime.is_available() {
            bail!("Container runtime is not installed. Please install Docker or Apple Container to use sandbox mode.");
        }
        if !runtime.is_daemon_running() {
            bail!("Container runtime daemon is not running. Please start Docker or Apple Container to use sandbox mode.");
        }
    }

    let config =
        super::repo_config::resolve_config_with_repo(profile, std::path::Path::new(&params.path))
            .unwrap_or_else(|e| {
                tracing::warn!("Failed to load config, using defaults: {}", e);
                Config::default()
            });

    let mut final_path = PathBuf::from(&params.path)
        .canonicalize()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| params.path.clone());

    let mut worktree_info = None;
    let mut created_worktree = None;
    let mut workspace_info = None;
    let mut created_workspace_worktrees: Vec<CreatedWorktree> = Vec::new();
    let mut jj_workspace_info: Option<JjWorkspaceInfo> = None;
    let mut created_jj_workspace: Option<CreatedJjWorkspace> = None;

    if let Some(branch) = &params.worktree_branch {
        let primary_path_buf = PathBuf::from(&params.path);
        let is_jj = JjWorkspace::is_jj_repo(&primary_path_buf);

        if is_jj && params.extra_repo_paths.is_empty() {
            // jj branch: the dialog's "Worktree" field is interpreted as a
            // revset and passed straight to `jj workspace add -r`. No
            // bookmark is created — workspace identity comes from `@`.
            let main_repo = primary_path_buf
                .canonicalize()
                .unwrap_or_else(|_| primary_path_buf.clone());

            let session_id = uuid::Uuid::new_v4().to_string();
            let target = compute_jj_workspace_path(
                &main_repo,
                &config.jj_workspace.path_template,
                branch,
                &session_id[..8],
            )?;
            if target.exists() {
                bail!("jj workspace already exists at {}", target.display());
            }
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }

            let jj = JjWorkspace::new(main_repo.clone())?;
            jj.create_workspace(&target, Some(branch), Some(&session_id[..8]))?;

            final_path = target.to_string_lossy().to_string();
            created_jj_workspace = Some(CreatedJjWorkspace {
                path: target.clone(),
                main_repo_path: main_repo.clone(),
            });
            jj_workspace_info = Some(JjWorkspaceInfo {
                workspace_path: target.to_string_lossy().to_string(),
                main_repo_path: main_repo.to_string_lossy().to_string(),
                managed_by_aoe: true,
                revision: Some(branch.clone()),
                created_at: Utc::now(),
            });
        } else if !params.extra_repo_paths.is_empty() {
            let primary_path = PathBuf::from(&params.path)
                .canonicalize()
                .unwrap_or_else(|_| PathBuf::from(&params.path));
            let extra_paths: Vec<PathBuf> =
                params.extra_repo_paths.iter().map(PathBuf::from).collect();

            let ws_result = create_workspace(
                &primary_path,
                &extra_paths,
                branch,
                params.create_new_branch,
                &config.worktree.workspace_path_template,
            )?;

            final_path = ws_result.workspace_path.to_string_lossy().to_string();
            workspace_info = Some(ws_result.workspace_info);
            created_workspace_worktrees = ws_result.created_worktrees;
        } else {
            // Single worktree mode (existing logic)
            let path = PathBuf::from(&params.path);
            if !GitWorktree::is_git_repo(&path) {
                bail!("Path is not in a git repository");
            }
            let main_repo_path_raw = GitWorktree::find_main_repo(&path)?;
            let main_repo_path = main_repo_path_raw
                .canonicalize()
                .unwrap_or(main_repo_path_raw);
            let git_wt = GitWorktree::new(main_repo_path.clone())?;

            // Choose appropriate template based on repo type (bare vs regular)
            // Use main_repo_path (not path) to correctly detect bare repos when running from a worktree
            let is_bare = GitWorktree::is_bare_repo(&main_repo_path);
            let template = if is_bare {
                &config.worktree.bare_repo_path_template
            } else {
                &config.worktree.path_template
            };

            if !params.create_new_branch {
                let existing_worktrees = git_wt.list_worktrees()?;
                if let Some(existing) = existing_worktrees
                    .iter()
                    .find(|wt| wt.branch.as_deref() == Some(branch))
                {
                    final_path = existing.path.to_string_lossy().to_string();
                    worktree_info = Some(WorktreeInfo {
                        branch: branch.clone(),
                        main_repo_path: main_repo_path.to_string_lossy().to_string(),
                        managed_by_aoe: false,
                        created_at: Utc::now(),
                    });
                } else {
                    let session_id = uuid::Uuid::new_v4().to_string();
                    let worktree_path = git_wt.compute_path(branch, template, &session_id[..8])?;

                    git_wt.create_worktree(branch, &worktree_path, false)?;

                    final_path = worktree_path.to_string_lossy().to_string();
                    created_worktree = Some(CreatedWorktree {
                        path: worktree_path,
                        main_repo_path: main_repo_path.clone(),
                    });
                    worktree_info = Some(WorktreeInfo {
                        branch: branch.clone(),
                        main_repo_path: main_repo_path.to_string_lossy().to_string(),
                        managed_by_aoe: true,
                        created_at: Utc::now(),
                    });
                }
            } else {
                let session_id = uuid::Uuid::new_v4().to_string();
                let worktree_path = git_wt.compute_path(branch, template, &session_id[..8])?;

                if worktree_path.exists() {
                    bail!("Worktree already exists at {}", worktree_path.display());
                }

                git_wt.create_worktree(branch, &worktree_path, true)?;

                final_path = worktree_path.to_string_lossy().to_string();
                created_worktree = Some(CreatedWorktree {
                    path: worktree_path,
                    main_repo_path: main_repo_path.clone(),
                });
                worktree_info = Some(WorktreeInfo {
                    branch: branch.clone(),
                    main_repo_path: main_repo_path.to_string_lossy().to_string(),
                    managed_by_aoe: true,
                    created_at: Utc::now(),
                });
            }
        }
    }

    // Validate that the final path exists and is a directory.
    // This catches cases where the user typed a non-existent path in the TUI;
    // without this check tmux silently falls back to the home directory.
    let final_path_buf = PathBuf::from(&final_path);
    if !final_path_buf.exists() {
        bail!("Project path does not exist: {}", final_path);
    }
    if !final_path_buf.is_dir() {
        bail!("Project path is not a directory: {}", final_path);
    }

    // For jj sessions the "Worktree" field is a revset (e.g. `@-`,
    // `main@origin`), not a name, so don't let it become the session title.
    let title_fallback = if JjWorkspace::is_jj_repo(&PathBuf::from(&params.path)) {
        None
    } else {
        params.worktree_branch.clone()
    };
    let final_title = resolve_title(&params.title, &title_fallback, existing_titles);

    let mut instance = Instance::new(&final_title, &final_path);
    instance.group_path = params.group;
    instance.tool = params.tool.clone();
    instance.detect_as = config
        .session
        .agent_detect_as
        .get(&params.tool)
        .cloned()
        .unwrap_or_default();
    instance.command = crate::agents::get_agent(&params.tool)
        .filter(|a| a.set_default_command)
        .map(|a| a.binary.to_string())
        .unwrap_or_default();
    instance.worktree_info = worktree_info;
    instance.workspace_info = workspace_info;
    instance.jj_workspace_info = jj_workspace_info;
    instance.yolo_mode = params.yolo_mode;

    // Apply command overrides and custom agent commands from resolved config.
    // Priority: per-session params > agent_command_override > custom_agents > AgentDef default.
    if !params.command_override.is_empty() {
        instance.command = params.command_override;
    } else {
        let resolved = config.session.resolve_tool_command(&params.tool);
        if !resolved.is_empty() {
            instance.command = resolved;
        }
    }
    if !params.extra_args.is_empty() {
        instance.extra_args = params.extra_args;
    } else if let Some(extra) = config.session.agent_extra_args.get(&params.tool) {
        if !extra.is_empty() {
            instance.extra_args = extra.clone();
        }
    }

    if params.sandbox {
        instance.sandbox_info = Some(SandboxInfo {
            enabled: true,
            container_id: None,
            image: params.sandbox_image.clone(),
            container_name: containers::DockerContainer::generate_name(&instance.id),
            extra_env: if params.extra_env.is_empty() {
                None
            } else {
                Some(params.extra_env.clone())
            },
            custom_instruction: config.sandbox.custom_instruction.clone(),
        });
    }

    Ok(BuildResult {
        instance,
        created_worktree,
        created_workspace_worktrees,
        created_jj_workspace,
    })
}

/// Clean up resources created during a failed or cancelled instance build.
///
/// This handles:
/// - Removing worktrees created by aoe
/// - Removing Docker containers
/// - Killing tmux sessions
pub fn cleanup_instance(
    instance: &Instance,
    created_worktree: Option<&CreatedWorktree>,
    created_workspace_worktrees: &[CreatedWorktree],
    created_jj_workspace: Option<&CreatedJjWorkspace>,
) {
    if let Some(wt) = created_worktree {
        if let Ok(git_wt) = GitWorktree::new(wt.main_repo_path.clone()) {
            if let Err(e) = git_wt.remove_worktree(&wt.path, false) {
                tracing::warn!("Failed to clean up worktree: {}", e);
            }
        }
    }

    if let Some(ws) = created_jj_workspace {
        if let Ok(jj) = JjWorkspace::new(ws.main_repo_path.clone()) {
            if let Err(e) = jj.remove_workspace(&ws.path) {
                tracing::warn!("Failed to clean up jj workspace: {}", e);
            }
        }
    }

    // Workspace worktree cleanup
    for wt in created_workspace_worktrees {
        if let Ok(git_wt) = GitWorktree::new(wt.main_repo_path.clone()) {
            if let Err(e) = git_wt.remove_worktree(&wt.path, false) {
                tracing::warn!("Failed to clean up workspace worktree: {}", e);
            }
        }
    }
    // Clean up workspace directory if workspace was created
    if let Some(ws_info) = &instance.workspace_info {
        let _ = std::fs::remove_dir_all(&ws_info.workspace_dir);
    }

    if let Some(sandbox) = &instance.sandbox_info {
        if sandbox.enabled {
            let container = containers::DockerContainer::from_session_id(&instance.id);
            if container.exists().unwrap_or(false) {
                if let Err(e) = container.remove(true) {
                    tracing::warn!("Failed to clean up container: {}", e);
                }
            }
        }
    }

    let _ = instance.kill();
}

/// Resolve the session title: use the provided title, or the worktree branch name,
/// or fall back to a random civilization name.
fn resolve_title(
    title: &str,
    worktree_branch: &Option<String>,
    existing_titles: &[&str],
) -> String {
    if title.is_empty() {
        if let Some(ref branch) = worktree_branch {
            branch.clone()
        } else {
            civilizations::generate_random_title(existing_titles)
        }
    } else {
        title.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_empty_title_with_worktree_uses_branch_name() {
        let title = resolve_title("", &Some("feature-auth".to_string()), &[]);
        assert_eq!(title, "feature-auth");
    }

    #[test]
    fn test_empty_title_without_worktree_uses_civilization() {
        let title = resolve_title("", &None, &[]);
        assert!(
            civilizations::CIVILIZATIONS.contains(&title.as_str()),
            "Expected a civilization name, got: {}",
            title
        );
    }

    #[test]
    fn test_provided_title_with_worktree_keeps_title() {
        let title = resolve_title("My Session", &Some("feature-auth".to_string()), &[]);
        assert_eq!(title, "My Session");
    }

    #[test]
    fn test_provided_title_without_worktree_keeps_title() {
        let title = resolve_title("Custom Name", &None, &[]);
        assert_eq!(title, "Custom Name");
    }

    /// Initialize an isolated jj repo for builder tests. Returns None when
    /// `jj` is missing so we skip cleanly instead of failing.
    fn setup_jj_repo() -> Option<tempfile::TempDir> {
        let dir = tempfile::TempDir::new().ok()?;
        let out = std::process::Command::new("jj")
            .args(["git", "init", dir.path().to_str()?])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(dir)
    }

    fn minimal_params(path: String, worktree_branch: Option<String>) -> InstanceParams {
        InstanceParams {
            title: String::new(),
            path,
            group: String::new(),
            tool: "claude".to_string(),
            worktree_branch,
            create_new_branch: true,
            sandbox: false,
            sandbox_image: String::new(),
            yolo_mode: false,
            extra_env: Vec::new(),
            extra_args: String::new(),
            command_override: String::new(),
            extra_repo_paths: Vec::new(),
        }
    }

    #[test]
    fn jj_workspace_target_path_uses_default_template() {
        let main = std::path::Path::new("/home/me/myrepo");
        let path =
            compute_jj_workspace_path(main, "../{repo-name}-jj-workspaces/{branch}", "main", "abc")
                .unwrap();
        // Default scheme: sibling directory under repo's parent.
        assert!(path.ends_with("myrepo-jj-workspaces/main"), "got {path:?}");
    }

    #[test]
    fn jj_workspace_target_path_substitutes_session_id_and_branch() {
        let main = std::path::Path::new("/r/foo");
        let path = compute_jj_workspace_path(
            main,
            "../foo-ws/{branch}-{session-id}",
            "feature/x",
            "deadbeef",
        )
        .unwrap();
        // Branch sanitized: '/' becomes '-'.
        assert!(path.ends_with("foo-ws/feature-x-deadbeef"), "got {path:?}");
    }

    #[test]
    fn jj_workspace_target_path_supports_absolute_template() {
        let main = std::path::Path::new("/r/foo");
        let path =
            compute_jj_workspace_path(main, "/srv/jj/{repo-name}/{branch}", "main", "id").unwrap();
        assert_eq!(path, std::path::PathBuf::from("/srv/jj/foo/main"));
    }

    #[test]
    fn build_instance_with_jj_repo_creates_workspace_and_populates_info() {
        let Some(dir) = setup_jj_repo() else {
            return;
        };
        let repo_path = dir.path().to_string_lossy().to_string();
        let params = minimal_params(repo_path.clone(), Some("@".to_string()));

        let result = build_instance(params, &[], "default").unwrap();

        let info = result
            .instance
            .jj_workspace_info
            .as_ref()
            .expect("jj_workspace_info should be populated");
        assert!(info.managed_by_aoe);
        assert_eq!(info.revision.as_deref(), Some("@"));
        assert_eq!(
            info.main_repo_path,
            std::path::PathBuf::from(&repo_path)
                .canonicalize()
                .unwrap()
                .to_string_lossy()
        );

        // The workspace directory should exist with its own .jj marker, and
        // the instance's project_path should point at it (not the repo root).
        let ws_path = std::path::PathBuf::from(&info.workspace_path);
        assert!(ws_path.exists(), "workspace dir should exist: {ws_path:?}");
        assert!(ws_path.join(".jj").exists());
        assert_eq!(result.instance.project_path, info.workspace_path);

        // No git worktree should be created when path is a jj repo.
        assert!(result.instance.worktree_info.is_none());
        assert!(result.created_worktree.is_none());

        // Cleanup so we don't leave workspaces around.
        let ws =
            crate::jj::JjWorkspace::new(std::path::PathBuf::from(&info.main_repo_path)).unwrap();
        let _ = ws.remove_workspace(&ws_path);
    }

    #[test]
    fn build_instance_with_jj_repo_uses_civilization_title_when_blank() {
        let Some(dir) = setup_jj_repo() else {
            return;
        };
        let repo_path = dir.path().to_string_lossy().to_string();
        // Empty title + a revset that would be useless as a session title.
        let params = minimal_params(repo_path.clone(), Some("@".to_string()));

        let result = build_instance(params, &[], "default").unwrap();

        assert_ne!(
            result.instance.title, "@",
            "jj revset should not leak into session title; expected civilization fallback"
        );
        assert!(
            civilizations::CIVILIZATIONS.contains(&result.instance.title.as_str()),
            "expected civilization name, got: {}",
            result.instance.title
        );

        // Cleanup.
        if let Some(info) = result.instance.jj_workspace_info.as_ref() {
            let ws_path = std::path::PathBuf::from(&info.workspace_path);
            let ws = crate::jj::JjWorkspace::new(std::path::PathBuf::from(&info.main_repo_path))
                .unwrap();
            let _ = ws.remove_workspace(&ws_path);
        }
    }
}
