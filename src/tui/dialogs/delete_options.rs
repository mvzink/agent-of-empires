//! Unified delete dialog

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;

use super::DialogResult;
use crate::tui::components::buttons::render_yes_no;
use crate::tui::components::checkbox::{checkbox_line, CheckboxStyle};
use crate::tui::styles::Theme;

/// Options for what to clean up when deleting a session
#[derive(Clone, Debug, Default)]
pub struct DeleteOptions {
    pub delete_worktree: bool,
    pub force_delete: bool,
    pub delete_branch: bool,
    pub delete_sandbox: bool,
}

/// Configuration for what cleanup options to show in the dialog
#[derive(Clone, Debug, Default)]
pub struct DeleteDialogConfig {
    pub worktree_branch: Option<String>,
    /// True when the session is backed by an aoe-managed jj workspace.
    /// jj workspaces have no bookmark, so we offer the same "delete the
    /// working copy" choice as for git worktrees but skip the branch
    /// checkbox.
    pub has_jj_workspace: bool,
    pub has_sandbox: bool,
    /// Project path used to load repo-level config overrides.
    pub project_path: Option<String>,
}

impl DeleteDialogConfig {
    /// Build the dialog config from a session instance, mirroring the
    /// cleanup-target detection used by the deletion path.
    pub fn from_instance(inst: &crate::session::Instance) -> Self {
        let worktree_branch = inst
            .worktree_info
            .as_ref()
            .filter(|wt| wt.managed_by_aoe)
            .map(|wt| wt.branch.clone())
            .or_else(|| inst.workspace_info.as_ref().map(|w| w.branch.clone()));
        let has_jj_workspace = inst
            .jj_workspace_info
            .as_ref()
            .is_some_and(|jj| jj.managed_by_aoe);
        Self {
            worktree_branch,
            has_jj_workspace,
            has_sandbox: inst.sandbox_info.as_ref().is_some_and(|s| s.enabled),
            project_path: Some(inst.project_path.clone()),
        }
    }
}

/// Focus states for navigation
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusElement {
    WorktreeCheckbox,
    ForceCheckbox,
    BranchCheckbox,
    SandboxCheckbox,
    YesButton,
    NoButton,
}

/// Unified delete dialog that adapts based on available cleanup options
pub struct UnifiedDeleteDialog {
    session_title: String,
    config: DeleteDialogConfig,
    options: DeleteOptions,
    focus: FocusElement,
    focusable_elements: Vec<FocusElement>,
}

impl UnifiedDeleteDialog {
    pub fn new(session_title: String, config: DeleteDialogConfig, profile: &str) -> Self {
        let user_config = match config.project_path.as_ref() {
            Some(p) => crate::session::repo_config::resolve_config_with_repo_or_warn(
                profile,
                std::path::Path::new(p),
            ),
            None => crate::session::profile_config::resolve_config_or_warn(profile),
        };

        let has_worktree_target = config.worktree_branch.is_some() || config.has_jj_workspace;
        let options = DeleteOptions {
            delete_worktree: has_worktree_target && user_config.worktree.auto_cleanup,
            force_delete: false,
            delete_branch: config.worktree_branch.is_some()
                && user_config.worktree.delete_branch_on_cleanup,
            delete_sandbox: config.has_sandbox && user_config.sandbox.auto_cleanup,
        };

        let initial_focus = if has_worktree_target {
            FocusElement::WorktreeCheckbox
        } else if config.has_sandbox {
            FocusElement::SandboxCheckbox
        } else {
            FocusElement::NoButton
        };

        let focusable_elements = Self::build_focusable_elements(&config, &options);

        Self {
            session_title,
            config,
            options,
            focus: initial_focus,
            focusable_elements,
        }
    }

    fn build_focusable_elements(
        config: &DeleteDialogConfig,
        options: &DeleteOptions,
    ) -> Vec<FocusElement> {
        let mut elements = Vec::new();
        let has_worktree_target = config.worktree_branch.is_some() || config.has_jj_workspace;
        if has_worktree_target {
            elements.push(FocusElement::WorktreeCheckbox);
            if options.delete_worktree {
                elements.push(FocusElement::ForceCheckbox);
            }
            // jj workspaces don't carry a bookmark; only offer branch
            // deletion when there's a real git branch to remove.
            if config.worktree_branch.is_some() {
                elements.push(FocusElement::BranchCheckbox);
            }
        }
        if config.has_sandbox {
            elements.push(FocusElement::SandboxCheckbox);
        }
        elements.push(FocusElement::YesButton);
        elements.push(FocusElement::NoButton);
        elements
    }

    fn rebuild_focusable_elements(&mut self) {
        let old_focus = self.focus;
        self.focusable_elements = Self::build_focusable_elements(&self.config, &self.options);
        if !self.focusable_elements.contains(&old_focus) {
            self.focus = self.focusable_elements[0];
        }
    }

    pub fn options(&self) -> &DeleteOptions {
        &self.options
    }

    fn focus_index(&self) -> usize {
        self.focusable_elements
            .iter()
            .position(|&e| e == self.focus)
            .unwrap_or(0)
    }

    fn focus_next(&mut self) {
        let idx = self.focus_index();
        let next_idx = (idx + 1) % self.focusable_elements.len();
        self.focus = self.focusable_elements[next_idx];
    }

    fn focus_prev(&mut self) {
        let idx = self.focus_index();
        let prev_idx = if idx == 0 {
            self.focusable_elements.len() - 1
        } else {
            idx - 1
        };
        self.focus = self.focusable_elements[prev_idx];
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<DeleteOptions> {
        match key.code {
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => DialogResult::Cancel,

            KeyCode::Char('y') | KeyCode::Char('Y') => DialogResult::Submit(self.options.clone()),

            KeyCode::Enter => match self.focus {
                FocusElement::YesButton => DialogResult::Submit(self.options.clone()),
                FocusElement::NoButton => DialogResult::Cancel,
                // Enter on checkbox toggles it (same as Space) rather than submitting
                FocusElement::WorktreeCheckbox => {
                    self.options.delete_worktree = !self.options.delete_worktree;
                    if !self.options.delete_worktree {
                        self.options.force_delete = false;
                    }
                    self.rebuild_focusable_elements();
                    DialogResult::Continue
                }
                FocusElement::ForceCheckbox => {
                    self.options.force_delete = !self.options.force_delete;
                    DialogResult::Continue
                }
                FocusElement::BranchCheckbox => {
                    self.options.delete_branch = !self.options.delete_branch;
                    DialogResult::Continue
                }
                FocusElement::SandboxCheckbox => {
                    self.options.delete_sandbox = !self.options.delete_sandbox;
                    DialogResult::Continue
                }
            },

            KeyCode::Char(' ') => {
                match self.focus {
                    FocusElement::WorktreeCheckbox => {
                        self.options.delete_worktree = !self.options.delete_worktree;
                        if !self.options.delete_worktree {
                            self.options.force_delete = false;
                        }
                        self.rebuild_focusable_elements();
                    }
                    FocusElement::ForceCheckbox => {
                        self.options.force_delete = !self.options.force_delete;
                    }
                    FocusElement::BranchCheckbox => {
                        self.options.delete_branch = !self.options.delete_branch;
                    }
                    FocusElement::SandboxCheckbox => {
                        self.options.delete_sandbox = !self.options.delete_sandbox;
                    }
                    FocusElement::YesButton | FocusElement::NoButton => {}
                }
                DialogResult::Continue
            }

            KeyCode::Tab => {
                self.focus_next();
                DialogResult::Continue
            }

            KeyCode::BackTab => {
                self.focus_prev();
                DialogResult::Continue
            }

            KeyCode::Up | KeyCode::Char('k') => {
                self.focus_prev();
                DialogResult::Continue
            }

            KeyCode::Down | KeyCode::Char('j') => {
                self.focus_next();
                DialogResult::Continue
            }

            KeyCode::Left | KeyCode::Char('h') => {
                self.focus = FocusElement::YesButton;
                DialogResult::Continue
            }

            KeyCode::Right | KeyCode::Char('l') => {
                self.focus = FocusElement::NoButton;
                DialogResult::Continue
            }

            _ => DialogResult::Continue,
        }
    }

    pub fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let has_branch = self.config.worktree_branch.is_some();
        let has_worktree_target = has_branch || self.config.has_jj_workspace;
        let has_sandbox = self.config.has_sandbox;
        let show_force = has_worktree_target && self.options.delete_worktree;
        // Count checkbox rows: worktree + branch (if there's a real git
        // branch) + force (if worktree checked) + sandbox.
        let checkbox_count = (has_worktree_target as u16)
            + (has_branch as u16)
            + (show_force as u16)
            + (has_sandbox as u16);

        let dialog_width = 55;
        let dialog_height = if checkbox_count > 0 {
            8 + checkbox_count
        } else {
            7
        };

        let dialog_area = super::centered_rect(area, dialog_width, dialog_height);

        frame.render_widget(Clear, dialog_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.error))
            .title(" Delete Session ")
            .title_style(Style::default().fg(theme.error).bold());

        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let mut constraints = vec![
            Constraint::Length(1), // message
            Constraint::Length(1), // spacer after message
        ];

        if checkbox_count > 0 {
            for _ in 0..checkbox_count {
                constraints.push(Constraint::Length(1)); // each checkbox
            }
            constraints.push(Constraint::Length(1)); // spacer after checkboxes
        }

        constraints.push(Constraint::Length(1)); // buttons
        constraints.push(Constraint::Length(1)); // spacer before hints
        constraints.push(Constraint::Length(1)); // hints

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(inner);

        let mut chunk_idx = 0;

        let message = format!("Delete \"{}\"?", self.session_title);
        frame.render_widget(
            Paragraph::new(message)
                .style(Style::default().fg(theme.text))
                .alignment(Alignment::Center),
            chunks[chunk_idx],
        );
        chunk_idx += 1;
        chunk_idx += 1; // skip spacer

        if checkbox_count > 0 {
            if has_worktree_target {
                let focused = self.focus == FocusElement::WorktreeCheckbox;
                let (label, detail): (&str, Option<&str>) = match &self.config.worktree_branch {
                    Some(branch) => ("Delete worktree", Some(branch.as_str())),
                    None => ("Delete jj workspace", None),
                };
                self.render_checkbox(
                    frame,
                    chunks[chunk_idx],
                    theme,
                    label,
                    detail,
                    self.options.delete_worktree,
                    focused,
                );
                chunk_idx += 1;

                if show_force {
                    let force_focused = self.focus == FocusElement::ForceCheckbox;
                    self.render_indented_checkbox(
                        frame,
                        chunks[chunk_idx],
                        theme,
                        "Force delete",
                        self.options.force_delete,
                        force_focused,
                    );
                    chunk_idx += 1;
                }

                if let Some(branch) = &self.config.worktree_branch {
                    let branch_focused = self.focus == FocusElement::BranchCheckbox;
                    self.render_checkbox(
                        frame,
                        chunks[chunk_idx],
                        theme,
                        "Delete branch",
                        Some(branch),
                        self.options.delete_branch,
                        branch_focused,
                    );
                    chunk_idx += 1;
                }
            }

            if has_sandbox {
                let focused = self.focus == FocusElement::SandboxCheckbox;
                self.render_checkbox(
                    frame,
                    chunks[chunk_idx],
                    theme,
                    "Delete container",
                    None,
                    self.options.delete_sandbox,
                    focused,
                );
                chunk_idx += 1;
            }

            chunk_idx += 1; // skip spacer
        }

        self.render_buttons(frame, chunks[chunk_idx], theme);
        chunk_idx += 1;
        chunk_idx += 1; // skip spacer

        self.render_hints(frame, chunks[chunk_idx], theme, checkbox_count > 0);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_checkbox(
        &self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        label: &str,
        detail: Option<&str>,
        checked: bool,
        focused: bool,
    ) {
        let line = checkbox_line(
            theme,
            label,
            detail,
            0,
            checked,
            focused,
            CheckboxStyle::delete_session(theme),
        );
        frame.render_widget(Paragraph::new(line), area);
    }

    fn render_indented_checkbox(
        &self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        label: &str,
        checked: bool,
        focused: bool,
    ) {
        let line = checkbox_line(
            theme,
            label,
            None,
            4,
            checked,
            focused,
            CheckboxStyle::delete_session(theme),
        );
        frame.render_widget(Paragraph::new(line), area);
    }

    fn render_buttons(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        render_yes_no(frame, area, theme, self.focus == FocusElement::YesButton);
    }

    fn render_hints(&self, frame: &mut Frame, area: Rect, theme: &Theme, has_checkboxes: bool) {
        let mut hints = vec![
            Span::styled("Tab", Style::default().fg(theme.hint)),
            Span::raw(" navigate  "),
        ];

        if has_checkboxes {
            hints.extend([
                Span::styled("Space", Style::default().fg(theme.hint)),
                Span::raw(" toggle  "),
            ]);
        }

        hints.extend([
            Span::styled("Enter", Style::default().fg(theme.hint)),
            Span::raw(" confirm  "),
            Span::styled("Esc", Style::default().fg(theme.hint)),
            Span::raw(" cancel"),
        ]);

        frame.render_widget(Paragraph::new(Line::from(hints)), area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn simple_dialog() -> UnifiedDeleteDialog {
        UnifiedDeleteDialog::new(
            "Test Session".to_string(),
            DeleteDialogConfig::default(),
            "default",
        )
    }

    fn full_dialog() -> UnifiedDeleteDialog {
        UnifiedDeleteDialog::new(
            "Test Session".to_string(),
            DeleteDialogConfig {
                worktree_branch: Some("feature-branch".to_string()),
                has_jj_workspace: false,
                has_sandbox: true,
                project_path: None,
            },
            "default",
        )
    }

    #[test]
    fn test_default_options() {
        let options = DeleteOptions::default();
        assert!(!options.delete_worktree);
        assert!(!options.force_delete);
        assert!(!options.delete_branch);
        assert!(!options.delete_sandbox);
    }

    #[test]
    fn test_simple_dialog_focuses_no_button() {
        let dialog = simple_dialog();
        assert_eq!(dialog.focus, FocusElement::NoButton);
    }

    #[test]
    fn test_full_dialog_focuses_first_checkbox() {
        let dialog = full_dialog();
        assert_eq!(dialog.focus, FocusElement::WorktreeCheckbox);
    }

    #[test]
    fn test_full_dialog_respects_config_defaults() {
        let dialog = full_dialog();
        assert!(
            dialog.options.delete_worktree,
            "With default config (auto_cleanup: true), delete_worktree should be true"
        );
        assert!(
            !dialog.options.delete_branch,
            "With default config (delete_branch_on_cleanup: false), delete_branch should be false"
        );
        assert!(
            dialog.options.delete_sandbox,
            "With default config (auto_cleanup: true), delete_sandbox should be true"
        );
    }

    #[test]
    fn test_tab_cycles_through_elements() {
        let mut dialog = full_dialog();
        assert_eq!(dialog.focus, FocusElement::WorktreeCheckbox);

        dialog.handle_key(key(KeyCode::Tab));
        assert_eq!(dialog.focus, FocusElement::ForceCheckbox);

        dialog.handle_key(key(KeyCode::Tab));
        assert_eq!(dialog.focus, FocusElement::BranchCheckbox);

        dialog.handle_key(key(KeyCode::Tab));
        assert_eq!(dialog.focus, FocusElement::SandboxCheckbox);

        dialog.handle_key(key(KeyCode::Tab));
        assert_eq!(dialog.focus, FocusElement::YesButton);

        dialog.handle_key(key(KeyCode::Tab));
        assert_eq!(dialog.focus, FocusElement::NoButton);

        dialog.handle_key(key(KeyCode::Tab));
        assert_eq!(dialog.focus, FocusElement::WorktreeCheckbox);
    }

    #[test]
    fn test_branch_checkbox_toggle() {
        let mut dialog = full_dialog();
        dialog.focus = FocusElement::BranchCheckbox;
        let initial = dialog.options.delete_branch;

        dialog.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(dialog.options.delete_branch, !initial);

        dialog.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(dialog.options.delete_branch, initial);
    }

    #[test]
    fn test_space_toggles_checkbox() {
        let mut dialog = full_dialog();
        let initial = dialog.options.delete_worktree;

        dialog.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(dialog.options.delete_worktree, !initial);

        dialog.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(dialog.options.delete_worktree, initial);
    }

    #[test]
    fn test_esc_cancels() {
        let mut dialog = full_dialog();
        let result = dialog.handle_key(key(KeyCode::Esc));
        assert!(matches!(result, DialogResult::Cancel));
    }

    #[test]
    fn test_n_cancels() {
        let mut dialog = full_dialog();
        let result = dialog.handle_key(key(KeyCode::Char('n')));
        assert!(matches!(result, DialogResult::Cancel));
    }

    #[test]
    fn test_y_confirms() {
        let mut dialog = full_dialog();
        let result = dialog.handle_key(key(KeyCode::Char('y')));
        assert!(matches!(result, DialogResult::Submit(_)));
    }

    #[test]
    fn test_enter_on_no_cancels() {
        let mut dialog = simple_dialog();
        let result = dialog.handle_key(key(KeyCode::Enter));
        assert!(matches!(result, DialogResult::Cancel));
    }

    #[test]
    fn test_enter_on_yes_submits() {
        let mut dialog = simple_dialog();
        dialog.focus = FocusElement::YesButton;
        let result = dialog.handle_key(key(KeyCode::Enter));
        assert!(matches!(result, DialogResult::Submit(_)));
    }

    #[test]
    fn test_left_focuses_yes() {
        let mut dialog = simple_dialog();
        dialog.handle_key(key(KeyCode::Left));
        assert_eq!(dialog.focus, FocusElement::YesButton);
    }

    #[test]
    fn test_right_focuses_no() {
        let mut dialog = simple_dialog();
        dialog.focus = FocusElement::YesButton;
        dialog.handle_key(key(KeyCode::Right));
        assert_eq!(dialog.focus, FocusElement::NoButton);
    }

    #[test]
    fn test_jj_only_dialog_defaults_delete_worktree_true() {
        // jj-only session (no git worktree) should still surface the cleanup
        // checkbox and default delete_worktree to true so the workspace is
        // removed when the session is deleted.
        use crate::session::{Instance, JjWorkspaceInfo};

        let mut inst = Instance::new("Test", "/tmp/jj-ws");
        inst.jj_workspace_info = Some(JjWorkspaceInfo {
            workspace_path: "/tmp/jj-ws".to_string(),
            main_repo_path: "/tmp/main".to_string(),
            managed_by_aoe: true,
            revision: None,
            created_at: chrono::Utc::now(),
        });

        let config = DeleteDialogConfig::from_instance(&inst);
        let dialog = UnifiedDeleteDialog::new("Test".to_string(), config, "default");

        assert!(
            dialog.options.delete_worktree,
            "jj-only session should default delete_worktree=true with auto_cleanup",
        );
        assert_eq!(
            dialog.focus,
            FocusElement::WorktreeCheckbox,
            "jj-only session should focus the worktree (workspace) checkbox",
        );
    }

    #[test]
    fn test_submit_returns_options() {
        let mut dialog = full_dialog();
        dialog.options.delete_worktree = true;
        dialog.options.force_delete = true;
        dialog.options.delete_branch = true;
        dialog.options.delete_sandbox = true;

        let result = dialog.handle_key(key(KeyCode::Char('y')));
        match result {
            DialogResult::Submit(opts) => {
                assert!(opts.delete_worktree);
                assert!(opts.force_delete);
                assert!(opts.delete_branch);
                assert!(opts.delete_sandbox);
            }
            _ => panic!("Expected Submit"),
        }
    }
}
