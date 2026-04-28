use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum JjError {
    #[error("Path is not in a jj repository")]
    NotAJjRepo,

    #[error("Workspace already exists at {}", .0.display())]
    WorkspaceAlreadyExists(PathBuf),

    #[error("Workspace not found at {}", .0.display())]
    WorkspaceNotFound(PathBuf),

    #[error("jj command failed: {0}")]
    CommandFailed(String),

    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, JjError>;
