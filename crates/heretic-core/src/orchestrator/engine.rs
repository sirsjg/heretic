//! The engine: real implementations of the run traits, the run registry, and the
//! loop that picks up auto-enabled work.

use super::pipeline::{execute_run, RunConfig};
use super::types::{
    AgentExecutor, BoardError, Landing, PendingQuestion, RunFeedItem, RunProgress, RunRecord,
    RunResult, RunStage, RunStatus, Workspace,
};
use crate::config::{Integration, Isolation, ModelProfile, ProjectBinding, Role, Settings};
use crate::flux::{FluxClient, FluxError};
use crate::github::GitHubClient;
use crate::history::RunHistory;
use crate::linear::LinearClient;
use crate::model::{SourceKind, Task};
use crate::paths;
use crate::prompt::{parse_verdict, TaskContext, Verdict};
use crate::runner::{build_command, run_agent, AgentEvent, AgentOutcome, CancelToken};
use crate::selection::BoardSnapshot;
use crate::source::{SourceBoard, SourceError, TaskSource};
use crate::worktree::{self, ChangeSummary, Commit, FileChange, Worktree};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, RwLock};

/// Split `#12 — Title` as the GitHub source writes it.
fn split_issue_title(task_title: &str) -> (Option<&str>, &str) {
    match task_title.split_once(" — ") {
        Some((number, title)) if number.starts_with('#') => (Some(number), title),
        _ => (None, task_title),
    }
}

/// The last thing an agent in `role` said. Not every backend repeats its
/// closing message as a result, so its prose counts too.
fn last_words(run: &RunRecord, role: Role) -> Option<&str> {
    words(run, role).next()
}

/// Everything an agent in `role` said, latest first.
fn words(run: &RunRecord, role: Role) -> impl Iterator<Item = &str> {
    run.feed
        .iter()
        .rev()
        .filter(move |item| item.role == Some(role))
        .filter_map(|item| match &item.event {
            AgentEvent::Result {
                text: Some(text),
                is_error: false,
                ..
            }
            | AgentEvent::Text { text } => Some(text.trim()).filter(|text| !text.is_empty()),
            _ => None,
        })
}

/// What a run continuing from `run` should be told.
fn resume_notes(run: &RunRecord) -> String {
    run.review_notes
        .clone()
        .or_else(|| {
            // Only a finished review: one cut short has said what it is about
            // to look at, not what is wrong.
            words(run, Role::Reviewer)
                .find(|text| parse_verdict(text) == Verdict::ChangesRequested)
                .map(str::to_string)
        })
        .unwrap_or_else(|| {
            "The previous attempt stopped before its review was settled. Its work so far is on this \
branch: check it against the task, then finish it."
                .to_string()
        })
}

/// Mentions the issue without a closing keyword: whether merging finishes the
/// ticket is for its owner to say.
fn pull_request_body(number: Option<&str>, run: &RunRecord) -> String {
    let mut body = String::new();
    if let Some(number) = number {
        body.push_str(&format!("For {number}.\n\n"));
    }
    if !run.before_merge.is_empty() {
        let steps = crate::prompt::checklist(&run.before_merge);
        body.push_str(&format!(
            "## Before merging\n\n{}\n",
            crate::github::without_mentions(&steps)
        ));
    }
    let said = last_words(run, Role::Implementer);
    if let Some(said) = said.filter(|said| !said.is_empty()) {
        let said: String = said.chars().take(50_000).collect();
        body.push_str(&format!("{}\n\n", crate::github::without_mentions(&said)));
    }
    let reviewed = match run.status {
        RunStatus::Succeeded => "",
        _ => " The run did not finish cleanly, so check it with extra care.",
    };
    body.push_str(&format!(
        "---\n<sub>Written by an AI agent through Heretic ({}).{reviewed}</sub>\n",
        run.agent.as_deref().unwrap_or("unknown agent")
    ));
    body
}

impl From<worktree::GitError> for BoardError {
    fn from(error: worktree::GitError) -> Self {
        BoardError(error.to_string())
    }
}

// --- Real trait implementations ---------------------------------------------

/// A checkout on disk — either a dedicated worktree or the project directory itself.
struct GitWorkspace {
    /// Where agents run.
    path: PathBuf,
    /// The project's main checkout, used for merging.
    repo_path: PathBuf,
    base_branch: String,
    /// What the run's changes are measured against.
    diff_base: String,
    branch: Option<String>,
    integration: Integration,
}

#[async_trait::async_trait]
impl Workspace for GitWorkspace {
    fn path(&self) -> &Path {
        &self.path
    }

    async fn summarise(&self) -> Result<ChangeSummary, BoardError> {
        Ok(worktree::summarise_changes(&self.path, &self.diff_base).await?)
    }

    async fn diff(&self) -> Result<String, BoardError> {
        // 200 KB is enough for a task-sized change and still fits a review prompt.
        Ok(worktree::full_diff(&self.path, &self.diff_base, 200_000).await?)
    }

    async fn commit(&self, message: &str) -> Result<bool, BoardError> {
        // In-place runs are left uncommitted: the user is working in that
        // checkout and it is not ours to write history into.
        if self.branch.is_none() {
            return Ok(false);
        }
        Ok(worktree::commit_all(&self.path, message).await?)
    }

    fn merges(&self) -> bool {
        self.branch.is_some() && self.integration == Integration::Merge
    }

    async fn integrate(&self) -> Result<(), BoardError> {
        let (Some(branch), Integration::Merge) = (self.branch.as_deref(), self.integration) else {
            return Ok(());
        };
        worktree::merge_branch(&self.repo_path, branch, &self.base_branch).await?;
        Ok(())
    }
}

/// Spawns real agent CLIs.
struct CliExecutor;

#[async_trait::async_trait]
impl AgentExecutor for CliExecutor {
    async fn execute(
        &self,
        profile: &ModelProfile,
        _role: Role,
        prompt: &str,
        working_dir: &Path,
        cancel: CancelToken,
        sink: mpsc::Sender<AgentEvent>,
    ) -> std::io::Result<AgentOutcome> {
        let command = build_command(profile, prompt);
        let timeout = profile.timeout_secs.map(Duration::from_secs);
        run_agent(command, prompt, working_dir, timeout, cancel, sink).await
    }
}

// --- Engine ------------------------------------------------------------------

/// What the UI listens to.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EngineEvent {
    /// A run's summary changed — created, stage moved, or finished.
    ///
    /// Boxed: this is much larger than the output events that dominate the
    /// channel, and every broadcast pays for the largest variant.
    RunUpdated { run: Box<RunRecord> },
    /// An agent produced output.
    RunOutput { run_id: String, item: RunFeedItem },
    /// Something worth telling the user that is not tied to one run.
    Notice { level: String, message: String },
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("no project binding is configured for {0} — choose a folder for it first")]
    NotBound(String),

    #[error("{0}")]
    Source(#[from] SourceError),

    #[error("{0}")]
    Git(#[from] worktree::GitError),

    #[error("no model is assigned to the {0} role")]
    NoProfile(&'static str),

    #[error("this task is already running")]
    AlreadyRunning,

    #[error("this run left nothing on a branch to land")]
    NothingToLand,

    #[error("this run's work is no longer on disk")]
    WorkGone,

    #[error("{0}")]
    Refused(String),
}

/// Settle a run that was still in flight when Heretic last closed.
///
/// Its agent died with the process, so nothing is coming to finish it — but the
/// worktree it was working in is still on disk. If the run had a branch, the
/// record is left offering the same merge-or-discard choice a finished run
/// gets: that decision is the only route back to the leftover checkout, and
/// without it the worktree is stranded with nothing in the interface pointing
/// at it. What is on the branch may well be half a task, which is why this
/// asks for attention rather than reporting a failure.
///
/// Returns whether anything changed.
fn interrupt(run: &mut RunRecord) -> bool {
    if !run.is_active() {
        return false;
    }

    run.status = RunStatus::NeedsAttention;
    run.result = Some(RunResult::NeedsAttention {
        reason: "Heretic closed while this run was working".into(),
    });
    // A question the run was paused on died with the process; nothing can
    // answer it now.
    run.question = None;
    run.finished_at = Some(chrono::Utc::now().to_rfc3339());
    if run.branch.is_some() && run.landing == Landing::Nothing {
        run.landing = Landing::OnBranch;
    }

    true
}

/// How much of a diff to hand the interface. Past this nobody is reading it
/// line by line, and the renderer would spend longer on it than the agent did.
const DIFF_LIMIT: usize = 400_000;

/// How far back to read a branch's history. A task-sized run makes a handful of
/// commits; this only bites on a branch that has been worked for weeks.
const COMMIT_LIMIT: usize = 200;

/// Owns settings, the Flux connection and every run in flight.
pub struct Engine {
    settings: Arc<RwLock<Settings>>,
    runs: Arc<RwLock<HashMap<String, RunRecord>>>,
    cancels: Arc<RwLock<HashMap<String, CancelToken>>>,
    /// Where a paused run's answer is delivered, per run in flight.
    answers: Arc<RwLock<HashMap<String, mpsc::Sender<String>>>>,
    events: broadcast::Sender<EngineEvent>,
    history: RunHistory,
    /// One lock per checkout, so two runs starting together do not both clone
    /// it or fetch into it at once.
    checkouts: tokio::sync::Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
}

impl Engine {
    /// An engine that forgets its runs when the process ends.
    pub fn new(settings: Settings) -> Self {
        Self::with_history(settings, RunHistory::disabled())
    }

    /// An engine that starts from the runs already in `history`, and journals
    /// everything after that back to it.
    pub fn with_history(settings: Settings, history: RunHistory) -> Self {
        let (events, _) = broadcast::channel(1024);

        let mut runs = HashMap::new();
        for mut run in history.load() {
            if interrupt(&mut run) {
                history.record(&run);
            }
            runs.insert(run.id.clone(), run);
        }

        Self {
            settings: Arc::new(RwLock::new(settings)),
            runs: Arc::new(RwLock::new(runs)),
            cancels: Arc::new(RwLock::new(HashMap::new())),
            answers: Arc::new(RwLock::new(HashMap::new())),
            events,
            history,
            checkouts: Default::default(),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.events.subscribe()
    }

    pub async fn settings(&self) -> Settings {
        self.settings.read().await.clone()
    }

    pub async fn set_settings(&self, settings: Settings) {
        *self.settings.write().await = settings;
    }

    pub async fn flux_client(&self) -> Result<FluxClient, FluxError> {
        FluxClient::new(self.settings.read().await.flux.clone())
    }

    /// Build the client for one tracker from the given settings.
    pub fn source_for(
        settings: &Settings,
        kind: SourceKind,
    ) -> Result<Arc<dyn TaskSource>, SourceError> {
        match kind {
            SourceKind::Flux => Ok(Arc::new(
                FluxClient::new(settings.flux.clone()).map_err(SourceError::from)?,
            )),
            SourceKind::Linear => {
                let config = settings.linear.clone().unwrap_or_default();
                Ok(Arc::new(LinearClient::new(config)?))
            }
            SourceKind::GitHub => Ok(Arc::new(GitHubClient::new(settings.github.clone())?)),
        }
    }

    /// Every run, newest first.
    pub async fn runs(&self) -> Vec<RunRecord> {
        let mut runs: Vec<RunRecord> = self.runs.read().await.values().cloned().collect();
        runs.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        runs
    }

    pub async fn run(&self, run_id: &str) -> Option<RunRecord> {
        self.runs.read().await.get(run_id).cloned()
    }

    /// Task ids currently being worked.
    pub async fn running_task_ids(&self) -> HashSet<String> {
        self.runs
            .read()
            .await
            .values()
            .filter(|run| run.is_active())
            .map(|run| run.task_id.clone())
            .collect()
    }

    async fn active_runs_for_project(&self, project_id: &str) -> usize {
        self.runs
            .read()
            .await
            .values()
            .filter(|run| run.is_active() && run.project_id == project_id)
            .count()
    }

    /// Ask a run to stop. The agent is signalled; the run finishes as cancelled.
    pub async fn stop_run(&self, run_id: &str) -> bool {
        match self.cancels.read().await.get(run_id) {
            Some(cancel) => {
                cancel.cancel();
                true
            }
            None => false,
        }
    }

    /// Discard a finished run from the list. Active runs are kept — stop them first.
    pub async fn dismiss_run(&self, run_id: &str) -> bool {
        let removed = {
            let mut runs = self.runs.write().await;
            match runs.get(run_id) {
                Some(run) if !run.is_active() => runs.remove(run_id).is_some(),
                _ => false,
            }
        };
        if removed {
            self.cancels.write().await.remove(run_id);
            self.answers.write().await.remove(run_id);
            self.history.forget(run_id);
        }
        removed
    }

    /// Answer the question a run is paused on. Returns false when the run is
    /// not actually waiting — the question may have been answered elsewhere, or
    /// the run stopped in the meantime.
    pub async fn answer_question(&self, run_id: &str, answer: String) -> bool {
        let waiting = self
            .run(run_id)
            .await
            .is_some_and(|run| run.status == RunStatus::Waiting);
        if !waiting {
            return false;
        }
        match self.answers.read().await.get(run_id) {
            // try_send: a second submission racing the first must be refused,
            // not queued — a queued answer would satisfy the next question
            // without the user ever seeing it. It also keeps this command from
            // blocking the UI on a full channel.
            Some(sender) => sender.try_send(answer).is_ok(),
            None => false,
        }
    }

    fn emit(&self, event: EngineEvent) {
        let _ = self.events.send(event);
    }

    async fn publish(&self, run: &RunRecord) {
        self.emit(EngineEvent::RunUpdated {
            run: Box::new(run.clone()),
        });
    }

    /// Start one task, whether or not its epic has auto enabled — this is the
    /// path a user takes by pressing Run on the board.
    pub async fn start_task(
        self: &Arc<Self>,
        project_id: &str,
        task_id: &str,
    ) -> Result<String, EngineError> {
        if self.running_task_ids().await.contains(task_id) {
            return Err(EngineError::AlreadyRunning);
        }

        let settings = self.settings.read().await.clone();
        let binding = settings
            .working_binding(project_id)
            .ok_or_else(|| EngineError::NotBound(project_id.to_string()))?;

        let source = Self::source_for(&settings, binding.source)?;
        let task = source.get_task(task_id).await?;
        let project = source.get_project(project_id).await?;

        let (epic_title, epic_notes) = match task.epic_id.as_deref().filter(|id| !id.is_empty()) {
            Some(epic_id) => match source.get_epic(epic_id).await {
                Ok(epic) => (epic.title, epic.notes),
                Err(_) => (String::new(), String::new()),
            },
            None => (String::new(), String::new()),
        };

        // Bind roles now so a mid-run settings change cannot alter this run.
        let mut profiles: BTreeMap<Role, ModelProfile> = BTreeMap::new();
        for role in Role::ALL {
            if let Some(profile) = settings.resolve_profile(project_id, role) {
                profiles.insert(role, profile.clone());
            }
        }
        if !profiles.contains_key(&Role::Implementer) {
            return Err(EngineError::NoProfile("Implementer"));
        }

        // Give agents the account this repository is worked as, not whichever
        // one the GitHub CLI happens to have active.
        let github = match binding.source {
            SourceKind::GitHub => Some(GitHubClient::new(settings.github.clone())?),
            _ => None,
        };
        if let Some(github) = &github {
            if let Some(token) = github.agent_token(project_id).await? {
                for profile in profiles.values_mut() {
                    profile
                        .env
                        .entry("GH_TOKEN".into())
                        .or_insert_with(|| token.clone());
                }
            }
        }

        // An undecided earlier run left work on this task's branch; carry on
        // from it instead of having an agent puzzle over it, or redo it.
        let previous = self
            .runs()
            .await
            .into_iter()
            .find(|run| run.project_id == project_id && run.task_id == task_id)
            .filter(|run| run.landing == Landing::OnBranch);

        let run_id = uuid::Uuid::new_v4().to_string();
        let context = TaskContext {
            task: task.clone(),
            epic_title: epic_title.clone(),
            epic_notes,
            project_name: project.name.clone(),
        };

        let record = RunRecord {
            id: run_id.clone(),
            project_id: project_id.to_string(),
            project_name: project.name,
            task_id: task_id.to_string(),
            task_title: task.title.clone(),
            epic_title,
            status: RunStatus::Queued,
            stage: RunStage::Preparing,
            agent: profiles
                .get(&Role::Implementer)
                .map(|p| p.agent_name(Role::Implementer)),
            started_at: chrono::Utc::now().to_rfc3339(),
            finished_at: None,
            revisions: 0,
            branch: None,
            base_branch: None,
            fork_point: None,
            repo_path: None,
            managed_clone: false,
            pr_url: None,
            review_notes: None,
            before_merge: Vec::new(),
            worktree_path: None,
            question: None,
            landing: Landing::Nothing,
            changes: ChangeSummary::default(),
            result: None,
            stats: Vec::new(),
            feed: Vec::new(),
        };

        self.runs
            .write()
            .await
            .insert(run_id.clone(), record.clone());
        self.history.record(&record);
        let cancel = CancelToken::new();
        self.cancels
            .write()
            .await
            .insert(run_id.clone(), cancel.clone());
        // One slot: the pipeline only ever wants one pending answer, and a
        // second slot is exactly where a duplicate submission would hide.
        let (answer_tx, answer_rx) = mpsc::channel(1);
        self.answers.write().await.insert(run_id.clone(), answer_tx);
        self.publish(&record).await;

        let engine = Arc::clone(self);
        let config = RunConfig {
            pipeline: binding.pipeline.clone(),
            profiles,
            resume: previous
                .as_ref()
                .filter(|run| run.status != RunStatus::Succeeded)
                .map(resume_notes),
        };
        let run_id_for_task = run_id.clone();
        tokio::spawn(async move {
            engine
                .drive_run(
                    run_id_for_task,
                    context,
                    binding,
                    config,
                    source,
                    github,
                    previous.map(|run| run.id),
                    cancel,
                    answer_rx,
                )
                .await;
        });

        Ok(run_id)
    }

    /// Prepare the workspace, run the pipeline, and record the outcome.
    #[allow(clippy::too_many_arguments)]
    async fn drive_run(
        self: Arc<Self>,
        run_id: String,
        context: TaskContext,
        binding: ProjectBinding,
        config: RunConfig,
        source: Arc<dyn TaskSource>,
        github: Option<GitHubClient>,
        previous: Option<String>,
        cancel: CancelToken,
        answers: mpsc::Receiver<String>,
    ) {
        let task_id = context.task.id.clone();
        let task_title = context.task.title.clone();

        // --- Workspace ---
        // A first run may be cloning for minutes, so it can be stopped here too.
        let prepared = tokio::select! {
            prepared = self.prepare_workspace(&run_id, &binding, &context.task, github.as_ref()) => prepared,
            _ = cancel.cancelled() => {
                self.conclude(&run_id, RunResult::Cancelled, 0, ChangeSummary::default())
                    .await;
                let _ = source
                    .set_blocked_reason(&task_id, Some("Heretic: stopped by request"))
                    .await;
                return;
            }
        };
        let workspace = match prepared {
            Ok(workspace) => workspace,
            Err(error) => {
                self.conclude(
                    &run_id,
                    RunResult::Failed {
                        stage: RunStage::Preparing,
                        reason: error.to_string(),
                    },
                    0,
                    ChangeSummary::default(),
                )
                .await;
                // The task was never claimed, so only the blocker needs recording.
                let _ = source
                    .set_blocked_reason(&task_id, Some(&format!("Heretic: {error}")))
                    .await;
                return;
            }
        };

        self.update(&run_id, |run| {
            run.status = RunStatus::Running;
            run.stage = RunStage::Preparing;
            run.branch = workspace.branch.clone();
            run.base_branch = Some(workspace.base_branch.clone());
            run.fork_point = workspace
                .branch
                .is_some()
                .then(|| workspace.diff_base.clone());
            run.worktree_path = Some(workspace.path.display().to_string());
            run.repo_path = Some(workspace.repo_path.display().to_string());
            run.managed_clone = binding.folder().is_none();
        })
        .await;

        // This run has the branch now; two runs must not both offer to land it.
        if let Some(previous) = previous {
            self.update(&previous, |run| run.landing = Landing::Continued)
                .await;
        }

        // --- Progress relay ---
        let (tx, mut rx) = mpsc::channel::<RunProgress>(512);
        let engine = Arc::clone(&self);
        let relay_run_id = run_id.clone();
        let relay = tokio::spawn(async move {
            while let Some(progress) = rx.recv().await {
                engine.apply_progress(&relay_run_id, progress).await;
            }
        });

        let board = SourceBoard(source);
        let executor = CliExecutor;
        let outcome = execute_run(
            context, config, &board, &workspace, &executor, cancel, tx, answers,
        )
        .await;
        let _ = relay.await;

        // A run's outcome going unreported must not itself go unreported.
        if let Some(error) = &outcome.comment_error {
            let message = format!("Could not comment on the ticket: {error}");
            let note = RunProgress::Note {
                message: message.clone(),
            };
            self.apply_progress(&run_id, note).await;
            self.emit(EngineEvent::Notice {
                level: "error".into(),
                message,
            });
        }

        // Tidy up the worktree once the work has been merged; otherwise leave it
        // so the user can inspect what happened.
        let merged = outcome.result.succeeded()
            && workspace.integration == Integration::Merge
            && workspace.branch.is_some();
        if merged {
            let _ = worktree::remove_worktree(&workspace.repo_path, &workspace.path).await;
        }

        if !outcome.result.succeeded() && workspace.branch.is_some() {
            let title = split_issue_title(&task_title).1;
            if let Err(error) = worktree::save_unfinished(&workspace.path, title).await {
                self.prepare_note(
                    &run_id,
                    format!("Could not commit the unfinished work: {error}"),
                )
                .await;
            }
        }

        let landing = if merged {
            Landing::Merged
        } else if workspace.branch.is_some() && !outcome.changes.is_empty() {
            // The work is committed on its own branch and needs a decision.
            Landing::OnBranch
        } else {
            Landing::Nothing
        };

        self.update(&run_id, |run| {
            run.landing = landing;
            run.review_notes = outcome.review_notes;
            run.before_merge = outcome.before_merge;
        })
        .await;
        let open_pr = outcome.result.succeeded()
            && landing == Landing::OnBranch
            && workspace.integration == Integration::PullRequest;
        self.conclude(&run_id, outcome.result, outcome.revisions, outcome.changes)
            .await;

        if open_pr {
            // Failing leaves the work on its branch, with the button to retry.
            if let Err(error) = self.open_pull_request(&run_id).await {
                let message = format!("Could not open a pull request for {task_title}: {error}");
                self.prepare_note(&run_id, message.clone()).await;
                self.emit(EngineEvent::Notice {
                    level: "error".into(),
                    message,
                });
            }
        }
    }

    async fn prepare_workspace(
        &self,
        run_id: &str,
        binding: &ProjectBinding,
        task: &Task,
        github: Option<&GitHubClient>,
    ) -> Result<GitWorkspace, EngineError> {
        let repo_path = match (binding.folder(), github) {
            (Some(folder), _) => folder.to_path_buf(),
            (None, Some(_)) => paths::clone_dir(&binding.project_id),
            (None, None) => return Err(EngineError::NotBound(binding.project_id.clone())),
        };
        let lock = {
            let mut checkouts = self.checkouts.lock().await;
            Arc::clone(checkouts.entry(repo_path.clone()).or_default())
        };
        let _held = lock.lock().await;

        let env = match github {
            Some(github) => github.git_env(&binding.project_id).await?,
            None => Vec::new(),
        };
        let managed = binding.folder().is_none();
        if let (true, Some(github)) = (managed, github) {
            if !repo_path.exists() {
                self.prepare_note(run_id, format!("Cloning {}", binding.project_id))
                    .await;
            }
            let url = github.clone_url(&binding.project_id)?;
            worktree::ensure_clone(&url, &repo_path, &env).await?;
        }

        if !worktree::is_repository(&repo_path).await {
            return Err(EngineError::Git(worktree::GitError::NotARepository {
                path: repo_path.display().to_string(),
            }));
        }

        let base_branch = match binding.base_branch.clone() {
            Some(branch) if !branch.trim().is_empty() => branch,
            _ => worktree::current_branch(&repo_path).await?,
        };

        match binding.effective_isolation() {
            Isolation::InPlace => Ok(GitWorkspace {
                path: repo_path.clone(),
                repo_path,
                diff_base: base_branch.clone(),
                base_branch,
                branch: None,
                integration: Integration::Leave,
            }),
            Isolation::Worktree => {
                let root = paths::worktree_root(&binding.project_id);
                let Worktree {
                    path,
                    branch,
                    base_branch,
                    fork_point,
                    note,
                } = worktree::create_worktree(
                    &repo_path,
                    &root,
                    &task.id,
                    &task.title,
                    Some(&base_branch),
                    github.is_some(),
                    &env,
                )
                .await?;

                if let Some(text) = note {
                    self.prepare_note(run_id, text).await;
                }

                Ok(GitWorkspace {
                    path,
                    repo_path,
                    base_branch,
                    diff_base: fork_point,
                    branch: Some(branch),
                    integration: binding.effective_integration(),
                })
            }
        }
    }

    async fn prepare_note(&self, run_id: &str, text: String) {
        let item = RunFeedItem {
            stage: RunStage::Preparing,
            role: None,
            event: AgentEvent::Raw { text },
        };
        self.push_feed(run_id, item).await;
    }

    async fn apply_progress(&self, run_id: &str, progress: RunProgress) {
        match progress {
            RunProgress::StageStarted { stage, agent, .. } => {
                self.update(run_id, |run| {
                    run.stage = stage;
                    if let Some(agent) = agent.clone() {
                        run.agent = Some(agent);
                    }
                })
                .await;
            }
            RunProgress::Output(item) => self.push_feed(run_id, item).await,
            RunProgress::RevisionRequested { attempt, .. } => {
                self.update(run_id, |run| run.revisions = attempt).await;
            }
            RunProgress::QuestionAsked {
                stage,
                role,
                question,
            } => {
                self.update(run_id, |run| {
                    run.status = RunStatus::Waiting;
                    run.question = Some(PendingQuestion {
                        stage,
                        role,
                        question: question.clone(),
                    });
                })
                .await;
                self.push_feed(
                    run_id,
                    RunFeedItem {
                        stage,
                        role,
                        event: AgentEvent::Question { text: question },
                    },
                )
                .await;
            }
            RunProgress::QuestionAnswered { stage, answer } => {
                self.update(run_id, |run| {
                    run.status = RunStatus::Running;
                    run.question = None;
                })
                .await;
                self.push_feed(
                    run_id,
                    RunFeedItem {
                        stage,
                        // The answer is the user's, not an agent's.
                        role: None,
                        event: AgentEvent::Answer { text: answer },
                    },
                )
                .await;
            }
            RunProgress::Command { stage, command } => {
                self.push_feed(
                    run_id,
                    RunFeedItem {
                        stage,
                        role: None,
                        event: AgentEvent::Raw {
                            text: format!("$ {command}"),
                        },
                    },
                )
                .await;
            }
            RunProgress::Prompt { stage, role, text } => {
                self.push_feed(
                    run_id,
                    RunFeedItem {
                        stage,
                        role,
                        event: AgentEvent::Prompt { text },
                    },
                )
                .await;
            }
            RunProgress::Note { message } => {
                let stage = self
                    .run(run_id)
                    .await
                    .map(|r| r.stage)
                    .unwrap_or(RunStage::Preparing);
                self.push_feed(
                    run_id,
                    RunFeedItem {
                        stage,
                        role: None,
                        event: AgentEvent::Raw { text: message },
                    },
                )
                .await;
            }
            RunProgress::StageStats(stats) => {
                self.update(run_id, |run| run.stats.push(stats)).await;
            }
            RunProgress::StageFinished { .. } => {}
        }
    }

    /// Record one entry in a run's feed and push it to the UI.
    async fn push_feed(&self, run_id: &str, item: RunFeedItem) {
        {
            let mut runs = self.runs.write().await;
            if let Some(run) = runs.get_mut(run_id) {
                run.push_feed(item.clone());
            }
        }
        // The journal takes every event, including the ones the in-memory feed
        // has had to drop off the front.
        self.history.feed(run_id, &item);
        self.emit(EngineEvent::RunOutput {
            run_id: run_id.to_string(),
            item,
        });
    }

    async fn update(&self, run_id: &str, mutate: impl FnOnce(&mut RunRecord)) {
        let updated = {
            let mut runs = self.runs.write().await;
            match runs.get_mut(run_id) {
                Some(run) => {
                    mutate(run);
                    Some(run.clone())
                }
                None => None,
            }
        };
        if let Some(run) = updated {
            self.history.record(&run);
            self.publish(&run).await;
        }
    }

    async fn conclude(
        &self,
        run_id: &str,
        result: RunResult,
        revisions: u32,
        changes: ChangeSummary,
    ) {
        let status = match &result {
            RunResult::Completed => RunStatus::Succeeded,
            RunResult::Failed { .. } => RunStatus::Failed,
            RunResult::Cancelled => RunStatus::Cancelled,
            RunResult::NeedsAttention { .. } => RunStatus::NeedsAttention,
        };

        self.update(run_id, |run| {
            run.status = status;
            run.result = Some(result);
            run.revisions = revisions;
            run.changes = changes;
            // A run stopped mid-question must not keep offering the answer box.
            run.question = None;
            run.finished_at = Some(chrono::Utc::now().to_rfc3339());
        })
        .await;

        self.cancels.write().await.remove(run_id);
        self.answers.write().await.remove(run_id);
    }

    /// Merge a finished run's branch into the branch it came from, then remove
    /// its worktree.
    ///
    /// This is what a project set to leave branches alone needs afterwards:
    /// the work is committed but nothing has decided its fate.
    pub async fn integrate_run(&self, run_id: &str) -> Result<(), EngineError> {
        let (run, _, repo) = self.run_with_binding(run_id).await?;
        if run.managed_clone {
            return Err(EngineError::Refused(
                "This project has no folder to merge into; open a pull request instead.".into(),
            ));
        }

        let (Some(branch), Some(base)) = (run.branch.as_deref(), run.base_branch.as_deref()) else {
            return Err(EngineError::NothingToLand);
        };

        worktree::merge_branch(&repo, branch, base).await?;

        if let Some(path) = run.worktree_path.as_deref() {
            let _ = worktree::remove_worktree(&repo, std::path::Path::new(path)).await;
        }

        self.update(run_id, |run| run.landing = Landing::Merged)
            .await;
        Ok(())
    }

    /// Push a finished run's branch and open a pull request for it, returning
    /// the pull request's address.
    pub async fn open_pull_request(&self, run_id: &str) -> Result<String, EngineError> {
        let (run, binding, repo) = self.run_with_binding(run_id).await?;
        if let Some(url) = run.pr_url {
            return Ok(url);
        }
        let (Landing::OnBranch, Some(branch), Some(base)) = (
            run.landing,
            run.branch.as_deref(),
            run.base_branch.as_deref(),
        ) else {
            return Err(EngineError::NothingToLand);
        };
        if binding.source != SourceKind::GitHub {
            return Err(EngineError::Refused(
                "Only GitHub projects can open a pull request.".into(),
            ));
        }

        let github = GitHubClient::new(self.settings.read().await.github.clone())?;
        let remote = github
            .remote_in(&repo, &run.project_id)
            .await?
            .ok_or_else(|| {
                EngineError::Refused(format!(
                    "No remote in {} points at {}.",
                    repo.display(),
                    run.project_id
                ))
            })?;
        let env = github.git_env(&run.project_id).await?;

        let (number, title) = split_issue_title(&run.task_title);
        let checkout = run.worktree_path.as_deref().map(Path::new);
        if let Some(path) = checkout.filter(|path| path.is_dir()) {
            // A run that needed attention may have stopped before committing.
            worktree::commit_all(path, title).await?;
        }
        let base = worktree::publish_branch(
            &repo,
            &remote,
            branch,
            base,
            run.fork_point.as_deref(),
            &env,
        )
        .await?;
        let body = pull_request_body(number, &run);
        let url = github
            .open_pull_request(&run.project_id, branch, &base, title, &body)
            .await?;

        if let Some(path) = checkout {
            let _ = worktree::remove_worktree(&repo, path).await;
        }
        self.update(run_id, |run| {
            run.landing = Landing::PullRequest;
            run.pr_url = Some(url.clone());
        })
        .await;
        Ok(url)
    }

    /// Throw a run's work away: remove its worktree and delete its branch.
    pub async fn discard_run_work(&self, run_id: &str) -> Result<(), EngineError> {
        let (run, _, repo) = self.run_with_binding(run_id).await?;
        let Some(branch) = run.branch.as_deref() else {
            return Err(EngineError::NothingToLand);
        };

        // The worktree has the branch checked out, so it has to go first.
        if let Some(path) = run.worktree_path.as_deref() {
            worktree::remove_worktree(&repo, std::path::Path::new(path)).await?;
        }
        worktree::delete_branch(&repo, branch).await?;

        self.update(run_id, |run| run.landing = Landing::Discarded)
            .await;
        Ok(())
    }

    // --- Reading what a run did ---------------------------------------------

    /// Every file a run touched, with its line counts.
    pub async fn run_changed_files(&self, run_id: &str) -> Result<Vec<FileChange>, EngineError> {
        let scope = self.run_scope(run_id).await?;
        Ok(worktree::changed_files(&scope).await?)
    }

    /// One file's diff, as a unified patch.
    pub async fn run_file_diff(&self, run_id: &str, path: &str) -> Result<String, EngineError> {
        let scope = self.run_scope(run_id).await?;
        Ok(worktree::file_diff(&scope, path, DIFF_LIMIT).await?)
    }

    /// The commits a run put on its branch, newest first.
    pub async fn run_commits(&self, run_id: &str) -> Result<Vec<Commit>, EngineError> {
        let scope = self.run_scope(run_id).await?;
        Ok(worktree::commits(&scope, COMMIT_LIMIT).await?)
    }

    /// The patch one of those commits introduced.
    pub async fn run_commit_diff(&self, run_id: &str, sha: &str) -> Result<String, EngineError> {
        let scope = self.run_scope(run_id).await?;
        Ok(worktree::commit_diff(&scope.dir, sha, DIFF_LIMIT).await?)
    }

    /// Where a run's work can be read from.
    ///
    /// While the worktree is on disk that is the truth, and it includes work the
    /// agent has not committed yet. Once a merge has removed the worktree the
    /// branch is still in the project's own checkout, and reading from there
    /// keeps a finished run's diff and history browsable rather than blank.
    async fn run_scope(&self, run_id: &str) -> Result<worktree::DiffScope, EngineError> {
        let (run, binding, repo) = self.run_with_binding(run_id).await?;

        if run.landing == Landing::Discarded {
            return Err(EngineError::WorkGone);
        }

        let base = run
            .fork_point
            .clone()
            .or_else(|| run.base_branch.clone())
            .or_else(|| binding.base_branch.clone())
            .unwrap_or_else(|| "HEAD".to_string());

        if let Some(path) = run.worktree_path.as_deref() {
            let path = PathBuf::from(path);
            if path.is_dir() {
                return Ok(worktree::DiffScope::working_tree(path, base));
            }
        }

        match run.branch.as_deref() {
            Some(branch) if worktree::has_revision(&repo, branch).await => {
                Ok(worktree::DiffScope::branch(repo, base, branch))
            }
            // An in-place run has no branch of its own: it worked in the
            // project's checkout, and that is where its changes still are.
            None => Ok(worktree::DiffScope::working_tree(repo, base)),
            Some(_) => Err(EngineError::WorkGone),
        }
    }

    async fn run_with_binding(
        &self,
        run_id: &str,
    ) -> Result<(RunRecord, ProjectBinding, PathBuf), EngineError> {
        let run = self
            .run(run_id)
            .await
            .ok_or_else(|| EngineError::NotBound(run_id.to_string()))?;
        let binding = self
            .settings
            .read()
            .await
            .working_binding(&run.project_id)
            .ok_or_else(|| EngineError::NotBound(run.project_id.clone()))?;
        let repo = match (&run.repo_path, binding.folder()) {
            (Some(path), _) => PathBuf::from(path),
            (None, Some(folder)) => folder.to_path_buf(),
            (None, None) => return Err(EngineError::WorkGone),
        };
        Ok((run, binding, repo))
    }

    /// Look at every auto-enabled project and start whatever work is ready,
    /// respecting each project's parallelism. Returns the run ids started.
    pub async fn tick_auto(self: &Arc<Self>) -> Vec<String> {
        let settings = self.settings.read().await.clone();

        // One client per tracker, shared across that tracker's bindings.
        let mut sources: HashMap<SourceKind, Arc<dyn TaskSource>> = HashMap::new();
        let mut started = Vec::new();

        for binding in settings.bindings.iter().filter(|b| b.auto_run) {
            let source = match sources.get(&binding.source) {
                Some(source) => Arc::clone(source),
                None => match Self::source_for(&settings, binding.source) {
                    Ok(source) => {
                        sources.insert(binding.source, Arc::clone(&source));
                        source
                    }
                    // An unconfigured or misconfigured tracker skips its own
                    // bindings without holding up the others.
                    Err(_) => continue,
                },
            };

            let capacity = binding
                .effective_parallelism()
                .saturating_sub(self.active_runs_for_project(&binding.project_id).await as u32);
            if capacity == 0 {
                continue;
            }

            let epics = match source.list_epics(&binding.project_id).await {
                Ok(epics) => epics,
                Err(error) => {
                    // Say why. "Could not read the board" on its own leaves the
                    // user guessing between a proxy challenge, a bad key and a
                    // server that is simply down.
                    self.emit(EngineEvent::Notice {
                        level: "warn".into(),
                        message: format!("Could not read the board: {error}"),
                    });
                    continue;
                }
            };
            let tasks = match source.list_tasks(&binding.project_id).await {
                Ok(tasks) => tasks,
                Err(error) => {
                    self.emit(EngineEvent::Notice {
                        level: "warn".into(),
                        message: format!("Could not read the board: {error}"),
                    });
                    continue;
                }
            };

            let board = BoardSnapshot {
                epics: &epics,
                tasks: &tasks,
            };
            let running = self.running_task_ids().await;

            for candidate in board
                .candidates(&running)
                .into_iter()
                .take(capacity as usize)
            {
                match self
                    .start_task(&binding.project_id, &candidate.task.id)
                    .await
                {
                    Ok(run_id) => started.push(run_id),
                    Err(EngineError::AlreadyRunning) => {}
                    Err(error) => self.emit(EngineEvent::Notice {
                        level: "error".into(),
                        message: format!("Could not start {}: {error}", candidate.task.title),
                    }),
                }
            }
        }

        started
    }

    /// Poll for auto-enabled work on an interval, forever.
    ///
    /// Returns the loop as a future rather than spawning it, so the caller
    /// decides which runtime owns it — a desktop shell's setup hook does not
    /// necessarily run inside one.
    pub async fn auto_loop(self: Arc<Self>, interval: Duration) {
        loop {
            tokio::time::sleep(interval).await;
            self.tick_auto().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "heretic-engine-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A run as it would have been journalled mid-flight.
    fn a_run_in_flight(id: &str) -> RunRecord {
        RunRecord {
            id: id.into(),
            project_id: "proj1".into(),
            project_name: "Heretic".into(),
            task_id: "task1".into(),
            task_title: "Persist run history".into(),
            epic_title: "Storage".into(),
            status: RunStatus::Running,
            stage: RunStage::Implementing,
            agent: Some("Claude Code · Implementer".into()),
            started_at: "2026-08-24T10:00:00Z".into(),
            finished_at: None,
            revisions: 0,
            branch: Some("heretic/task1".into()),
            base_branch: Some("main".into()),
            fork_point: None,
            repo_path: None,
            managed_clone: false,
            pr_url: None,
            review_notes: None,
            before_merge: Vec::new(),
            worktree_path: Some("/tmp/worktree".into()),
            question: None,
            landing: Landing::Nothing,
            changes: ChangeSummary::default(),
            result: None,
            stats: Vec::new(),
            feed: Vec::new(),
        }
    }

    #[test]
    fn a_pull_request_names_its_ticket_without_closing_it() {
        let mut run = a_run_in_flight("run-1");
        run.status = RunStatus::NeedsAttention;
        run.feed.push(RunFeedItem {
            stage: RunStage::Implementing,
            role: Some(Role::Implementer),
            event: AgentEvent::Result {
                text: Some("Fixed it, thanks @jo".into()),
                is_error: false,
                duration_ms: None,
                cost_usd: None,
                usage: None,
                model_usage: Vec::new(),
            },
        });
        let (number, title) = split_issue_title("#12 — Fix — the thing");
        assert_eq!(title, "Fix — the thing");
        let body = pull_request_body(number, &run);
        assert!(body.starts_with("For #12.\n\nFixed it"));
        run.before_merge = vec!["Run the audit on DEV".into()];
        let listed = pull_request_body(number, &run);
        assert!(listed.contains("## Before merging\n\n- [ ] Run the audit on DEV\n"));
        assert!(!body.contains("@jo"));
        assert!(body.contains("did not finish cleanly"));
        assert_eq!(split_issue_title("Plain — title").0, None);
    }

    #[test]
    fn a_continued_run_is_told_what_was_left() {
        let mut run = a_run_in_flight("run-1");
        assert!(resume_notes(&run).contains("stopped before its review"));
        // As Codex reports it: prose, and no closing result.
        run.feed.push(RunFeedItem {
            stage: RunStage::Reviewing,
            role: Some(Role::Reviewer),
            event: AgentEvent::Text {
                text: "Fix the race.\nVERDICT: CHANGES_REQUESTED".into(),
            },
        });
        // A second review, interrupted as it began.
        run.feed.push(RunFeedItem {
            stage: RunStage::Reviewing,
            role: Some(Role::Reviewer),
            event: AgentEvent::Text {
                text: "I'll trace the paths first.".into(),
            },
        });
        assert!(resume_notes(&run).starts_with("Fix the race."));
        run.review_notes = Some("Kept notes".into());
        assert_eq!(resume_notes(&run), "Kept notes");
    }

    #[tokio::test]
    async fn runs_come_back_after_a_restart() {
        let dir = TempDir::new("restart");
        let run = a_run_in_flight("run-1");

        {
            let history = RunHistory::new(&dir.0);
            history.record(&run);
            history.feed(
                &run.id,
                &RunFeedItem {
                    stage: RunStage::Implementing,
                    role: Some(Role::Implementer),
                    event: AgentEvent::Text {
                        text: "editing store.rs".into(),
                    },
                },
            );
        }

        let engine =
            Engine::with_history(Settings::with_starter_profiles(), RunHistory::new(&dir.0));
        let runs = engine.runs().await;

        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, "run-1");
        assert_eq!(runs[0].task_title, "Persist run history");
        assert_eq!(runs[0].feed.len(), 1);
    }

    #[tokio::test]
    async fn a_run_cut_short_by_a_restart_asks_for_attention() {
        let dir = TempDir::new("interrupted");

        let history = RunHistory::new(&dir.0);
        history.record(&a_run_in_flight("run-1"));

        let engine =
            Engine::with_history(Settings::with_starter_profiles(), RunHistory::new(&dir.0));
        let runs = engine.runs().await;

        assert_eq!(runs[0].status, RunStatus::NeedsAttention);
        assert!(matches!(
            runs[0].result,
            Some(RunResult::NeedsAttention { .. })
        ));
        assert!(runs[0].finished_at.is_some());
        // Its worktree is still on disk, so the record has to offer the way out.
        assert_eq!(runs[0].landing, Landing::OnBranch);

        // And the verdict was written down, so the next start agrees with it
        // rather than deciding all over again.
        let reloaded = RunHistory::new(&dir.0).load();
        assert_eq!(reloaded[0].status, RunStatus::NeedsAttention);
        assert_eq!(reloaded[0].finished_at, runs[0].finished_at);
    }

    #[tokio::test]
    async fn a_run_waiting_on_a_question_is_interrupted_like_any_other() {
        let dir = TempDir::new("waiting");

        let mut run = a_run_in_flight("run-1");
        run.status = RunStatus::Waiting;
        run.question = Some(PendingQuestion {
            stage: RunStage::Implementing,
            role: Some(Role::Implementer),
            question: "Which port?".into(),
        });
        RunHistory::new(&dir.0).record(&run);

        let engine =
            Engine::with_history(Settings::with_starter_profiles(), RunHistory::new(&dir.0));
        let runs = engine.runs().await;

        // The agent that asked died with the process; the question with it.
        assert_eq!(runs[0].status, RunStatus::NeedsAttention);
        assert!(runs[0].question.is_none());

        // And nothing is listening, so an answer is refused rather than lost.
        assert!(!engine.answer_question("run-1", "3000".into()).await);
    }

    #[tokio::test]
    async fn an_answer_for_a_run_that_is_not_waiting_is_refused() {
        let engine = Engine::new(Settings::with_starter_profiles());
        assert!(!engine.answer_question("no-such-run", "hello".into()).await);
    }

    #[tokio::test]
    async fn a_run_that_finished_before_the_restart_is_left_alone() {
        let dir = TempDir::new("finished");

        let mut run = a_run_in_flight("run-1");
        run.status = RunStatus::Succeeded;
        run.result = Some(RunResult::Completed);
        run.finished_at = Some("2026-08-24T10:30:00Z".into());
        run.landing = Landing::Merged;
        RunHistory::new(&dir.0).record(&run);

        let engine =
            Engine::with_history(Settings::with_starter_profiles(), RunHistory::new(&dir.0));
        let runs = engine.runs().await;

        assert_eq!(runs[0].status, RunStatus::Succeeded);
        assert_eq!(runs[0].landing, Landing::Merged);
        assert_eq!(runs[0].finished_at.as_deref(), Some("2026-08-24T10:30:00Z"));
    }

    #[tokio::test]
    async fn dismissing_a_run_forgets_it_for_good() {
        let dir = TempDir::new("dismiss");

        let mut run = a_run_in_flight("run-1");
        run.status = RunStatus::Succeeded;
        run.result = Some(RunResult::Completed);
        RunHistory::new(&dir.0).record(&run);

        let engine =
            Engine::with_history(Settings::with_starter_profiles(), RunHistory::new(&dir.0));
        assert!(engine.dismiss_run("run-1").await);
        assert!(engine.runs().await.is_empty());

        let restarted =
            Engine::with_history(Settings::with_starter_profiles(), RunHistory::new(&dir.0));
        assert!(restarted.runs().await.is_empty());
    }

    #[tokio::test]
    async fn an_engine_without_history_starts_empty_and_writes_nothing() {
        let dir = TempDir::new("disabled");
        RunHistory::new(&dir.0).record(&a_run_in_flight("run-1"));

        let engine = Engine::new(Settings::with_starter_profiles());
        assert!(engine.runs().await.is_empty());
    }
}
