//! What Heretic remembers about GitHub issues: the status and blockers GitHub
//! has no place for, and any comments that were not posted there.

use crate::model::{TaskComment, TaskStatus};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// Serialises read-modify-write cycles; clients are rebuilt per request, so
/// the lock cannot live on one of them.
static LOCK: Mutex<()> = Mutex::new(());

/// Identifies this process, so a claim left by one that died can be told apart
/// from a run that is really in flight.
fn session() -> &'static str {
    static SESSION: OnceLock<String> = OnceLock::new();
    SESSION.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct IssueState {
    pub status: Option<TaskStatus>,
    /// When `status` was recorded, RFC 3339.
    pub status_at: Option<String>,
    session: String,
    pub worker: Option<String>,
    pub blocked_reason: Option<String>,
    pub comments: Vec<TaskComment>,
}

impl IssueState {
    pub fn set_status(&mut self, status: TaskStatus, worker: Option<&str>) {
        self.status = Some(status);
        self.status_at = Some(chrono::Utc::now().to_rfc3339());
        self.session = session().to_string();
        self.worker = (status == TaskStatus::InProgress)
            .then(|| worker.map(str::to_string))
            .flatten();
    }

    /// The column an open issue belongs in, given when GitHub last changed it.
    ///
    /// Both overrides land in Planning: a person can still press Run, but the
    /// auto loop leaves the task alone.
    pub fn effective_status(&self, updated_at: Option<&str>) -> Option<TaskStatus> {
        match self.status? {
            // Claimed by a process that has since gone away.
            TaskStatus::InProgress if self.session != session() => Some(TaskStatus::Planning),
            // Someone touched the issue after Heretic finished with it.
            TaskStatus::Done if is_later(updated_at, self.status_at.as_deref()) => {
                Some(TaskStatus::Planning)
            }
            status => Some(status),
        }
    }
}

/// Whether `a` is later than `b` by more than Heretic's own comment, or a
/// clock that disagrees with GitHub's, could account for.
fn is_later(a: Option<&str>, b: Option<&str>) -> bool {
    let slack = chrono::Duration::minutes(1);
    let parse = |v: Option<&str>| v.and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok());
    matches!((parse(a), parse(b)), (Some(a), Some(b)) if a > b + slack)
}

#[derive(Debug, Clone)]
pub(super) struct StateFile {
    path: PathBuf,
}

impl StateFile {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// An unreadable file is an error, not an empty one: forgetting a blocker
    /// would let the auto loop retry the work it was stopping.
    pub fn load(&self) -> std::io::Result<BTreeMap<String, IssueState>> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str(&text).map_err(std::io::Error::other),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(error) => Err(error),
        }
    }

    pub fn update(&self, id: &str, change: impl FnOnce(&mut IssueState)) -> std::io::Result<()> {
        let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut all = self.load()?;
        change(all.entry(id.to_string()).or_default());

        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temp = self.path.with_extension("json.tmp");
        std::fs::write(&temp, serde_json::to_string_pretty(&all)?)?;
        std::fs::rename(&temp, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claim_from_a_dead_process_is_not_still_in_progress() {
        let mut state = IssueState::default();
        state.set_status(TaskStatus::InProgress, Some("Claude"));
        assert_eq!(state.effective_status(None), Some(TaskStatus::InProgress));
        state.session = "another process".into();
        assert_eq!(state.effective_status(None), Some(TaskStatus::Planning));
    }

    #[test]
    fn a_finished_issue_resurfaces_when_github_changes_it() {
        let mut state = IssueState::default();
        state.set_status(TaskStatus::Done, None);
        assert_eq!(
            state.effective_status(Some("2020-01-01T00:00:00Z")),
            Some(TaskStatus::Done)
        );
        assert_eq!(
            state.effective_status(Some("2999-01-01T00:00:00Z")),
            Some(TaskStatus::Planning)
        );
    }
}
