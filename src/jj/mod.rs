//! Jujutsu workspace operations module.
//!
//! Mirrors the structure of `crate::git` for jj. jj uses the term
//! "workspace" for additional working copies attached to the same repo;
//! each workspace has its own working-copy commit (`@`), so we don't need
//! to track a bookmark per workspace the way the git module tracks a branch.

pub mod diff;
pub mod error;
mod workspace;

pub use workspace::{JjWorkspace, JjWorkspaceEntry};
