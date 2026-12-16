//! Everything that talks to GitHub Issues.
//!
//! Two things are ever written to GitHub: a comment saying how a run ended,
//! only when `post_comments` is on, and a pull request, only when asked for. Issues are never closed or relabelled:
//! GitHub has no state between open and closed that would let a run report
//! progress without closing somebody's ticket, so status and blockers are
//! remembered on this machine instead (see [`state`]).
//!
//! The mapping: a repository that was added, or has open issues assigned to
//! you, is a project,
//! "Assigned to me" is its single epic, and each issue is a task.

mod client;
mod state;

pub(crate) use client::without_mentions;
pub use client::{cli_accounts, GitHubClient, GitHubConfig, Repository};
