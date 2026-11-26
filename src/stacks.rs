//! The stacked-branch graph domain: the `gk-parent`/`gk-parent-base` config keys, the
//! parent/depth/descendant walks over the stacked graph, and branch + worktree creation with the
//! stacked metadata. It builds on `git.rs` (the shell-out primitives) and the crate-root
//! default-branch resolver.
