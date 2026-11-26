//! The stacked-branch graph domain: the `gk-parent`/`gk-parent-base` config keys, the
//! parent/depth/descendant walks over the stacked graph, and branch + worktree creation with the
//! stacked metadata. It builds on `git.rs` (the shell-out primitives) and the crate-root
//! default-branch resolver.

use std::fmt;

/// Errors reported by the branch helpers: no worktree for the branch, an empty branch name, or a
/// `gk-parent` cycle in the stacked-branch chain.
#[derive(Debug)]
pub enum GitKeeperError {
    /// The requested branch has no matching gk-managed worktree.
    NotFound(String),
    /// The user provided no branch name (an empty or whitespace-only trimmed input).
    Empty(String),
    /// A branch's `gk-parent` chain contains a cycle.
    Cycle(String),
}

impl fmt::Display for GitKeeperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GitKeeperError::NotFound(msg) => write!(f, "{}", msg),
            GitKeeperError::Empty(msg) => write!(f, "{}", msg),
            GitKeeperError::Cycle(msg) => write!(f, "{}", msg),
        }
    }
}
