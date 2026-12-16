//! REST client for GitHub Issues, presented as a [`TaskSource`].

use super::state::{IssueState, StateFile};
use crate::linear::map::parse_description;
use crate::model::{Epic, Project, SourceKind, Task, TaskComment, TaskStatus};
use crate::source::{Result, SourceError, SourceErrorKind, TaskSource};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::path::PathBuf;

/// One GitHub organisation or user whose repositories are worked, and the
/// account to do it as.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubConfig {
    /// The organisation or user login, or its github.com URL.
    #[serde(alias = "org")]
    pub owner: String,
    /// Which of the GitHub CLI's accounts to use. `None` is whichever is
    /// active, which changes when the user runs `gh auth switch`.
    pub account: Option<String>,
    /// A token to use instead of the GitHub CLI's. Left empty, `gh auth token`
    /// is asked each time, so no credential is stored in settings.
    pub token: Option<String>,
    /// Post how each run ended as a comment on its issue. Off by default:
    /// everyone watching the repository sees it, under the token's account.
    pub post_comments: bool,
    /// The REST endpoint. Only ever changed to point tests at a stub.
    pub base_url: String,
    /// Where repositories are cloned from. Only ever changed by tests.
    pub web_url: String,
    /// Repositories (`owner/name`) to show whether or not they have issues.
    pub repos: Vec<String>,
    /// Repositories to leave off the board, as `name` or `owner/name`.
    pub ignored_repos: Vec<String>,
    /// Epic ids whose tasks may run unattended. GitHub has no such flag.
    pub auto_epics: Vec<String>,
}

impl Default for GitHubConfig {
    fn default() -> Self {
        Self {
            owner: String::new(),
            account: None,
            token: None,
            post_comments: false,
            base_url: "https://api.github.com".to_string(),
            web_url: "https://github.com".to_string(),
            repos: Vec::new(),
            ignored_repos: Vec::new(),
            auto_epics: Vec::new(),
        }
    }
}

impl GitHubConfig {
    pub fn enabled(&self) -> bool {
        !self.login().is_empty()
    }

    /// Whether `full_name` (`owner/name`) belongs to this owner.
    pub fn owns(&self, full_name: &str) -> bool {
        full_name
            .split_once('/')
            .is_some_and(|(owner, _)| owner.eq_ignore_ascii_case(self.login()))
    }

    /// Put a repository on the board and keep it there.
    pub fn add_repo(&mut self, full_name: &str) {
        self.ignored_repos
            .retain(|ignored| !names(ignored, full_name));
        if !self.repos.iter().any(|r| r.eq_ignore_ascii_case(full_name)) {
            self.repos.push(full_name.to_string());
        }
    }

    /// Take a repository off the board, even if it has issues.
    pub fn remove_repo(&mut self, full_name: &str) {
        self.repos.retain(|r| !r.eq_ignore_ascii_case(full_name));
        if !self.ignores(full_name) {
            self.ignored_repos.push(full_name.to_string());
        }
    }

    fn ignores(&self, full_name: &str) -> bool {
        self.ignored_repos.iter().any(|r| names(r, full_name))
    }

    /// The bare login, whether a login or a URL was pasted.
    pub fn login(&self) -> &str {
        let owner = self.owner.trim().trim_end_matches('/');
        owner.rsplit('/').next().unwrap_or(owner)
    }

    async fn token(&self) -> Result<String> {
        if let Some(token) = filled(&self.token) {
            return Ok(token.to_string());
        }
        let account = filled(&self.account);
        let mut args = vec!["auth", "token", "--hostname", "github.com"];
        if let Some(account) = account {
            args.extend(["--user", account]);
        }
        match gh(&args).await {
            Some(output) if output.status.success() => {
                Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
            }
            _ => Err(SourceError::new(
                SourceErrorKind::Auth,
                match account {
                    Some(account) => format!(
                        "The GitHub CLI has no login for {account}: run `gh auth login`, or paste a token in Settings."
                    ),
                    None => "No GitHub credential: run `gh auth login`, or paste a token in Settings.".into(),
                },
            )),
        }
    }
}

fn filled(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(str::trim).filter(|v| !v.is_empty())
}

/// Whether a user-written `name` or `owner/name` means this repository.
fn names(written: &str, full_name: &str) -> bool {
    let written = written.trim();
    let name = full_name.rsplit('/').next().unwrap_or(full_name);
    written.eq_ignore_ascii_case(name) || written.eq_ignore_ascii_case(full_name)
}

/// Run the GitHub CLI. An app opened from the Dock does not inherit the
/// shell's PATH, so the usual install locations are tried too.
async fn gh(args: &[&str]) -> Option<std::process::Output> {
    for program in ["gh", "/opt/homebrew/bin/gh", "/usr/local/bin/gh"] {
        let output = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .await;
        if let Ok(output) = output {
            return Some(output);
        }
    }
    None
}

/// The github.com accounts the GitHub CLI is logged in to, active one first.
pub async fn cli_accounts() -> Vec<String> {
    match gh(&["auth", "status", "--json", "hosts"]).await {
        // It exits non-zero when any one login has expired; the rest are good.
        Some(output) => parse_accounts(&output.stdout),
        None => Vec::new(),
    }
}

fn parse_accounts(json: &[u8]) -> Vec<String> {
    #[derive(Deserialize)]
    struct Status {
        hosts: std::collections::HashMap<String, Vec<Login>>,
    }
    #[derive(Deserialize)]
    struct Login {
        login: String,
        #[serde(default)]
        active: bool,
    }
    let mut logins = serde_json::from_slice::<Status>(json)
        .ok()
        .and_then(|mut status| status.hosts.remove("github.com"))
        .unwrap_or_default();
    logins.sort_by_key(|login| !login.active);
    logins.into_iter().map(|login| login.login).collect()
}

/// Environment that makes one git command authenticate as `token`.
///
/// Passed this way rather than in the URL or arguments so the token is never
/// written to `.git/config` or visible in a process listing. The empty helper
/// drops the user's own, which would answer as whichever account they last
/// used. Remotes reached over SSH are unaffected.
fn git_env(token: &str) -> Vec<(String, String)> {
    const HELPER: &str = "credential.https://github.com.helper";
    const ANSWER: &str = r#"!f() { test "$1" = get && echo username=x-access-token && echo "password=$HERETIC_GIT_TOKEN"; }; f"#;
    [
        ("HERETIC_GIT_TOKEN", token),
        ("GIT_CONFIG_COUNT", "2"),
        ("GIT_CONFIG_KEY_0", HELPER),
        ("GIT_CONFIG_VALUE_0", ""),
        ("GIT_CONFIG_KEY_1", HELPER),
        ("GIT_CONFIG_VALUE_1", ANSWER),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .to_vec()
}

const PAGE_SIZE: usize = 100;
/// A ceiling on a runaway listing, far past any one person's assignments.
const MAX_PAGES: usize = 10;

/// Labels that mean a human has parked the issue.
const PARKED_LABELS: [&str; 2] = ["on hold", "blocked"];

/// A repository that could be added as a project.
#[derive(Debug, Clone, serde::Serialize, Deserialize)]
pub struct Repository {
    pub full_name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub archived: bool,
}

/// Every configured GitHub connection, presented as one source. A repository
/// belongs to the connection for its owner.
#[derive(Debug, Clone)]
pub struct GitHubClient {
    connections: Vec<GitHubConfig>,
    state: StateFile,
    http: reqwest::Client,
}

impl GitHubClient {
    pub fn new(connections: Vec<GitHubConfig>) -> Result<Self> {
        Self::with_state_file(
            connections,
            crate::paths::data_dir().join("github-state.json"),
        )
    }

    pub fn with_state_file(
        mut connections: Vec<GitHubConfig>,
        state_file: PathBuf,
    ) -> Result<Self> {
        connections.retain(GitHubConfig::enabled);
        if connections.is_empty() {
            return Err(SourceError::new(
                SourceErrorKind::Unconfigured,
                "GitHub is not connected — add an organisation or account in Settings.",
            ));
        }
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            // GitHub refuses requests without one.
            .user_agent("heretic")
            .build()
            .map_err(|e| SourceError::new(SourceErrorKind::Transport, e.to_string()))?;
        Ok(Self {
            connections,
            state: StateFile::new(state_file),
            http,
        })
    }

    fn connection(&self, repo: &str) -> Result<&GitHubConfig> {
        self.connections
            .iter()
            .find(|c| c.owns(repo))
            .ok_or_else(|| {
                let owner = repo.split('/').next().unwrap_or(repo);
                SourceError::new(
                    SourceErrorKind::Unconfigured,
                    format!("{owner} is not connected — add it under GitHub in Settings."),
                )
            })
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        connection: &GitHubConfig,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T> {
        let request = self.http.get(url(connection, path)).query(query);
        self.send(connection, request).await
    }

    async fn post<T: serde::de::DeserializeOwned>(
        &self,
        connection: &GitHubConfig,
        path: &str,
        body: serde_json::Value,
    ) -> Result<T> {
        let request = self.http.post(url(connection, path)).json(&body);
        self.send(connection, request).await
    }

    async fn send<T: serde::de::DeserializeOwned>(
        &self,
        connection: &GitHubConfig,
        request: reqwest::RequestBuilder,
    ) -> Result<T> {
        let transport = |e: reqwest::Error| {
            SourceError::new(
                SourceErrorKind::Transport,
                format!("GitHub request failed: {e}"),
            )
        };
        let response = request
            .bearer_auth(connection.token().await?)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .send()
            .await
            .map_err(transport)?;

        let status = response.status();
        let body = response.text().await.map_err(transport)?;

        if !status.is_success() {
            let detail = serde_json::from_str::<ApiError>(&body)
                .map(ApiError::describe)
                .unwrap_or_default();
            // 403 covers rate limits and SSO as well as permissions, so
            // GitHub's own wording is passed on rather than guessed at.
            let kind = match status.as_u16() {
                401 | 403 => SourceErrorKind::Auth,
                404 => SourceErrorKind::NotFound,
                _ => SourceErrorKind::Api,
            };
            return Err(SourceError::new(
                kind,
                format!("GitHub answered {}: {detail}", status.as_u16()),
            ));
        }

        serde_json::from_str(&body).map_err(|e| {
            SourceError::new(
                SourceErrorKind::Decode,
                format!("GitHub returned a response Heretic could not parse: {e}"),
            )
        })
    }

    async fn pages<T: serde::de::DeserializeOwned>(
        &self,
        connection: &GitHubConfig,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Vec<T>> {
        let size = PAGE_SIZE.to_string();
        let mut all = Vec::new();
        for page in 1..=MAX_PAGES {
            let page = page.to_string();
            let mut query = query.to_vec();
            query.extend([("per_page", size.as_str()), ("page", page.as_str())]);
            let batch: Vec<T> = self.get(connection, path, &query).await?;
            let last = batch.len() < PAGE_SIZE;
            all.extend(batch);
            if last {
                break;
            }
        }
        Ok(all)
    }

    /// Every open issue assigned to the connection's user, in any of the
    /// owner's repositories that is not ignored.
    ///
    /// Asked of the user rather than the owner, because the organisation
    /// listing does not exist for repositories owned by a person.
    async fn assigned_issues(&self, connection: &GitHubConfig) -> Result<Vec<RawIssue>> {
        let mut issues: Vec<RawIssue> = self
            .pages(
                connection,
                "/issues",
                &[("filter", "assigned"), ("state", "open")],
            )
            .await?;
        issues.retain(|issue| {
            // This endpoint reports pull requests as issues too.
            issue.pull_request.is_none()
                && issue.repository.as_ref().is_some_and(|r| {
                    connection.owns(&r.full_name) && !connection.ignores(&r.full_name)
                })
        });
        Ok(issues)
    }

    /// Try each connection: how many issues it is watching, or what is wrong.
    pub async fn check(&self) -> Vec<(String, Result<usize>)> {
        let mut results = Vec::new();
        for connection in &self.connections {
            let count = self.assigned_issues(connection).await.map(|i| i.len());
            results.push((connection.login().to_string(), count));
        }
        results
    }

    /// Every repository that could be added, and what stopped any connection
    /// from answering.
    pub async fn repositories(&self) -> (Vec<Repository>, Vec<String>) {
        let mut repositories = Vec::new();
        let mut problems = Vec::new();
        for connection in &self.connections {
            match self
                .pages::<Repository>(connection, "/user/repos", &[("sort", "pushed")])
                .await
            {
                Ok(listed) => repositories.extend(
                    listed
                        .into_iter()
                        .filter(|r| connection.owns(&r.full_name) && !r.archived),
                ),
                Err(error) => problems.push(format!("{}: {error}", connection.login())),
            }
        }
        (repositories, problems)
    }

    /// Look one repository up, which also settles how its name is spelled.
    pub async fn repository(&self, full_name: &str) -> Result<Repository> {
        check_repo_name(full_name)?;
        let connection = self.connection(full_name)?;
        self.get(connection, &format!("/repos/{full_name}"), &[])
            .await
    }

    pub fn clone_url(&self, repo: &str) -> Result<String> {
        check_repo_name(repo)?;
        let web = self.connection(repo)?.web_url.trim_end_matches('/');
        Ok(format!("{web}/{repo}.git"))
    }

    /// Which remote of a local checkout is this repository.
    pub async fn remote_in(
        &self,
        checkout: &std::path::Path,
        repo: &str,
    ) -> Result<Option<String>> {
        let web = &self.connection(repo)?.web_url;
        Ok(crate::worktree::remote_for(checkout, repo, web).await)
    }

    /// What git needs to reach this repository as the right account.
    pub async fn git_env(&self, repo: &str) -> Result<Vec<(String, String)>> {
        Ok(git_env(&self.connection(repo)?.token().await?))
    }

    /// The token agents should use for `gh`, when this repository is worked as
    /// a particular one of the CLI's accounts. A pasted token is not handed
    /// over: agents have the CLI's logins anyway, but not that.
    pub async fn agent_token(&self, repo: &str) -> Result<Option<String>> {
        let connection = self.connection(repo)?;
        if filled(&connection.token).is_some() || filled(&connection.account).is_none() {
            return Ok(None);
        }
        connection.token().await.map(Some)
    }

    /// Open a pull request for a pushed branch, or find the one already open.
    pub async fn open_pull_request(
        &self,
        repo: &str,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<String> {
        check_repo_name(repo)?;
        let connection = self.connection(repo)?;
        let path = format!("/repos/{repo}/pulls");
        let owner = repo.split('/').next().unwrap_or_default();
        let existing: Vec<RawPull> = self
            .get(
                connection,
                &path,
                &[("state", "open"), ("head", &format!("{owner}:{head}"))],
            )
            .await?;
        if let Some(pull) = existing.into_iter().find(|p| p.head.name == head) {
            return Ok(pull.html_url);
        }
        let pull: RawPull = self
            .post(
                connection,
                &path,
                serde_json::json!({ "title": title, "head": head, "base": base, "body": body }),
            )
            .await?;
        Ok(pull.html_url)
    }

    fn epic(&self, repo: &str) -> Epic {
        Epic {
            id: repo.to_string(),
            title: "Assigned to me".into(),
            status: "in_progress".into(),
            notes: String::new(),
            auto: self
                .connection(repo)
                .is_ok_and(|c| c.auto_epics.iter().any(|id| id == repo)),
            depends_on: Vec::new(),
            project_id: repo.to_string(),
        }
    }

    fn record(&self, task_id: &str, change: impl FnOnce(&mut IssueState)) -> Result<()> {
        self.state.update(task_id, change).map_err(state_error)
    }
}

fn url(connection: &GitHubConfig, path: &str) -> String {
    format!("{}{path}", connection.base_url.trim_end_matches('/'))
}

/// Refuse anything but `owner/name`: these end up in URLs and in paths.
fn check_repo_name(full_name: &str) -> Result<()> {
    let part = |p: &str| {
        !p.is_empty()
            && !p.starts_with(['.', '-'])
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    // A leading dot is legal in a repository name (`.github`), never a login.
    let name = |p: &str| part(p.strip_prefix('.').unwrap_or(p));
    match full_name.split_once('/') {
        Some((owner, repo)) if part(owner) && name(repo) => Ok(()),
        _ => Err(SourceError::new(
            SourceErrorKind::NotFound,
            format!("\"{full_name}\" is not a repository name — write it as owner/name."),
        )),
    }
}

fn state_error(error: std::io::Error) -> SourceError {
    SourceError::new(
        SourceErrorKind::Api,
        format!("Could not use Heretic's local record of GitHub issues: {error}"),
    )
}

fn project(repo: &str) -> Project {
    Project {
        id: repo.to_string(),
        name: repo.rsplit('/').next().unwrap_or(repo).to_string(),
        description: None,
        visibility: None,
        source: SourceKind::GitHub,
    }
}

/// Split `owner/repo/123`. Ids are safe as both branch names and paths, which
/// is what the worktree code needs of them.
fn parse_task_id(id: &str) -> Result<(&str, u64)> {
    id.rsplit_once('/')
        .filter(|(repo, _)| repo.split('/').count() == 2 && !repo.contains(".."))
        .and_then(|(repo, number)| Some((repo, number.parse().ok()?)))
        .ok_or_else(|| {
            SourceError::new(
                SourceErrorKind::NotFound,
                format!("{id} is not a GitHub issue."),
            )
        })
}

fn task_from_issue(issue: RawIssue, repo: &str, local: Option<&IssueState>) -> Task {
    let sections = parse_description(issue.body.as_deref().unwrap_or(""));
    let parked = issue
        .labels
        .iter()
        .any(|l| PARKED_LABELS.contains(&l.name.to_lowercase().as_str()));

    let status = if issue.state == "closed" {
        TaskStatus::Done
    } else {
        local
            .and_then(|l| l.effective_status(issue.updated_at.as_deref()))
            .unwrap_or(if parked {
                TaskStatus::Planning
            } else {
                TaskStatus::Todo
            })
    };
    let worker = local
        .filter(|_| status == TaskStatus::InProgress)
        .and_then(|l| l.worker.clone());

    Task {
        id: format!("{repo}/{}", issue.number),
        title: format!("#{} — {}", issue.number, issue.title),
        status: status.as_str().to_string(),
        notes: (!sections.notes.is_empty()).then_some(sections.notes),
        depends_on: Vec::new(),
        project_id: repo.to_string(),
        epic_id: Some(repo.to_string()),
        blocked: false,
        blocked_reason: local.and_then(|l| l.blocked_reason.clone()),
        archived: false,
        priority: None,
        acceptance_criteria: sections.acceptance_criteria,
        guardrails: sections.guardrails,
        comments: local.map(|l| l.comments.clone()).unwrap_or_default(),
        blob_ids: Vec::new(),
        workers: worker.into_iter().collect(),
        agent: None,
        created_at: issue.created_at,
        updated_at: issue.updated_at,
    }
}

#[async_trait::async_trait]
impl TaskSource for GitHubClient {
    fn kind(&self) -> SourceKind {
        SourceKind::GitHub
    }

    /// Repositories added by hand, and any with issues waiting. One connection
    /// failing must not hide the others' projects, so it is only an error when
    /// there is nothing at all to show.
    async fn list_projects(&self) -> Result<Vec<Project>> {
        let mut repos: BTreeSet<String> = BTreeSet::new();
        let mut failure = None;
        for connection in &self.connections {
            let added = connection
                .repos
                .iter()
                .filter(|r| connection.owns(r) && !connection.ignores(r));
            repos.extend(added.cloned());
            match self.assigned_issues(connection).await {
                Ok(issues) => repos.extend(
                    issues
                        .into_iter()
                        .filter_map(|issue| issue.repository.map(|r| r.full_name)),
                ),
                Err(error) => {
                    tracing::warn!(owner = connection.login(), %error, "could not list issues");
                    failure = Some(error);
                }
            }
        }
        match failure {
            Some(error) if repos.is_empty() => Err(error),
            _ => Ok(repos.iter().map(|repo| project(repo)).collect()),
        }
    }

    async fn get_project(&self, project_id: &str) -> Result<Project> {
        Ok(project(project_id))
    }

    async fn list_epics(&self, project_id: &str) -> Result<Vec<Epic>> {
        Ok(vec![self.epic(project_id)])
    }

    async fn get_epic(&self, epic_id: &str) -> Result<Epic> {
        Ok(self.epic(epic_id))
    }

    /// Kept in Heretic's settings by the command layer, as for Linear.
    async fn set_epic_auto(&self, _epic_id: &str, _auto: bool) -> Result<()> {
        Err(SourceError::new(
            SourceErrorKind::Api,
            "GitHub has no auto flag of its own — Heretic stores it in settings.",
        ))
    }

    async fn list_tasks(&self, project_id: &str) -> Result<Vec<Task>> {
        let issues = self.assigned_issues(self.connection(project_id)?).await?;
        let local = self.state.load().map_err(state_error)?;
        Ok(issues
            .into_iter()
            .filter(|i| {
                i.repository
                    .as_ref()
                    .is_some_and(|r| r.full_name == project_id)
            })
            .map(|issue| {
                let id = format!("{project_id}/{}", issue.number);
                task_from_issue(issue, project_id, local.get(&id))
            })
            .collect())
    }

    /// Unlike the listing, this carries the issue's discussion: it is what a
    /// run is started from, and tickets are often only specified in comments.
    async fn get_task(&self, task_id: &str) -> Result<Task> {
        let (repo, number) = parse_task_id(task_id)?;
        let connection = self.connection(repo)?;
        let path = format!("/repos/{repo}/issues/{number}");
        let issue: RawIssue = self.get(connection, &path, &[]).await?;
        let mut comments: Vec<TaskComment> = self
            .pages::<RawComment>(connection, &format!("{path}/comments"), &[])
            .await?
            .into_iter()
            .map(|c| TaskComment {
                id: c.id.to_string(),
                body: c.body.unwrap_or_default(),
                author: c.user.map(|u| u.login),
                agent_name: None,
                created_at: c.created_at,
            })
            .collect();

        let local = self.state.load().map_err(state_error)?;
        let mut task = task_from_issue(issue, repo, local.get(task_id));
        comments.append(&mut task.comments);
        task.comments = comments;
        Ok(task)
    }

    async fn move_status(
        &self,
        task_id: &str,
        status: TaskStatus,
        agent_name: Option<&str>,
    ) -> Result<()> {
        self.record(task_id, |s| s.set_status(status, agent_name))
    }

    async fn comment(&self, task_id: &str, body: &str, agent_name: Option<&str>) -> Result<()> {
        let (repo, number) = parse_task_id(task_id)?;
        let connection = self.connection(repo)?;
        let mut problem = None;
        if connection.post_comments {
            let path = format!("/repos/{repo}/issues/{number}/comments");
            let body = serde_json::json!({ "body": public_comment(body, agent_name) });
            match self
                .post::<serde_json::Value>(connection, &path, body)
                .await
            {
                // It comes back with the issue's discussion from now on.
                Ok(_) => return Ok(()),
                Err(error) => problem = Some(error),
            }
        }
        self.record(task_id, |s| {
            s.comments.push(TaskComment {
                id: uuid::Uuid::new_v4().to_string(),
                body: body.to_string(),
                author: None,
                agent_name: Some(agent_name.unwrap_or("Heretic").to_string()),
                created_at: Some(chrono::Utc::now().to_rfc3339()),
            })
        })?;
        problem.map_or(Ok(()), Err)
    }

    async fn set_blocked_reason(&self, task_id: &str, reason: Option<&str>) -> Result<()> {
        self.record(task_id, |s| s.blocked_reason = reason.map(str::to_string))
    }
}

/// GitHub refuses a longer comment (65,536), and the footer needs room.
const COMMENT_LIMIT: usize = 60_000;

/// A run's outcome as other people will read it: it lands under a person's
/// account, so it has to say that a person did not write it.
fn public_comment(body: &str, agent_name: Option<&str>) -> String {
    let mut text = without_mentions(body.trim());
    if text.chars().count() > COMMENT_LIMIT {
        text = text.chars().take(COMMENT_LIMIT).collect();
        text.push_str("\n\n…");
    }
    format!(
        "{text}\n\n---\n<sub>Posted automatically by Heretic ({}). Any code changes are on a local branch until someone pushes them.</sub>",
        agent_name.unwrap_or("no agent ran")
    )
}

/// Stop an agent's prose notifying people. Code is left alone: GitHub does not
/// read mentions there, and commands must survive being copied.
pub(crate) fn without_mentions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_code = false;
    let mut previous = ' ';
    for ch in text.chars() {
        if ch == '`' && previous != '`' {
            in_code = !in_code;
        }
        out.push(ch);
        if ch == '@' && !in_code {
            out.push('\u{200b}');
        }
        previous = ch;
    }
    out
}

// --- Raw REST shapes ----------------------------------------------------------

#[derive(Deserialize)]
struct ApiError {
    #[serde(default)]
    message: String,
    /// What a "Validation Failed" was actually about.
    #[serde(default)]
    errors: Vec<serde_json::Value>,
}

impl ApiError {
    fn describe(self) -> String {
        let details = self
            .errors
            .iter()
            .filter_map(|e| e.get("message").unwrap_or(e).as_str());
        std::iter::once(self.message.as_str())
            .chain(details)
            .collect::<Vec<_>>()
            .join(" — ")
    }
}

#[derive(Deserialize)]
struct RawPull {
    html_url: String,
    head: RawHead,
}

#[derive(Deserialize)]
struct RawHead {
    #[serde(rename = "ref")]
    name: String,
}

#[derive(Debug, Deserialize)]
struct RawIssue {
    number: u64,
    title: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    labels: Vec<RawLabel>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    /// Present on the cross-repository listing only.
    #[serde(default)]
    repository: Option<RawRepository>,
    /// Present when the "issue" is really a pull request.
    #[serde(default)]
    pull_request: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct RawLabel {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct RawRepository {
    full_name: String,
}

#[derive(Debug, Deserialize)]
struct RawComment {
    id: u64,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    user: Option<RawUser>,
    #[serde(default)]
    created_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawUser {
    login: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::BoardSnapshot;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const REPO: &str = "acme/tracker";

    /// A stub GitHub that remembers the request lines it was sent.
    async fn stub() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buffer = vec![0u8; 8192];
                let n = socket.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..n]).to_string();
                let line = request.lines().next().unwrap_or_default().to_string();
                let body = if line.starts_with("POST") && line.contains("/pulls") {
                    r#"{"html_url":"https://example.test/pull/1","head":{"ref":"heretic/x"}}"#
                } else if line.starts_with("POST") {
                    r#"{"id":10}"#
                } else if line.contains("/comments") {
                    r#"[{"id":9,"body":"Also on mobile","user":{"login":"jo"}}]"#
                } else if line.contains("/pulls") {
                    "[]"
                } else if line.contains(" /issues?") {
                    r###"[
                    {"number":7,"title":"Fix prices","state":"open","body":"Wrong\n## Acceptance criteria\n- Right","labels":[],"updated_at":"2020-01-01T00:00:00Z","repository":{"full_name":"acme/tracker"}},
                    {"number":8,"title":"Parked","state":"open","body":null,"labels":[{"name":"On Hold"}],"repository":{"full_name":"acme/tracker"}},
                    {"number":9,"title":"A PR","state":"open","labels":[],"repository":{"full_name":"acme/tracker"},"pull_request":{}},
                    {"number":1,"title":"Elsewhere","state":"open","labels":[],"repository":{"full_name":"other/thing"}}]"###
                } else {
                    r#"{"number":7,"title":"Fix prices","state":"open","labels":[]}"#
                };
                log.lock().unwrap().push(line);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        (base, seen)
    }

    fn client(base_url: String) -> GitHubClient {
        let file = std::env::temp_dir()
            .join(format!("heretic-github-{}", uuid::Uuid::new_v4()))
            .join("state.json");
        let config = GitHubConfig {
            owner: "https://github.com/acme/".into(),
            token: Some("test".into()),
            base_url,
            auto_epics: vec![REPO.into()],
            ..Default::default()
        };
        GitHubClient::with_state_file(vec![config], file).unwrap()
    }

    async fn ready(client: &GitHubClient) -> Vec<String> {
        let epics = client.list_epics(REPO).await.unwrap();
        let tasks = client.list_tasks(REPO).await.unwrap();
        BoardSnapshot {
            epics: &epics,
            tasks: &tasks,
        }
        .candidates(&HashSet::new())
        .into_iter()
        .map(|c| c.task.id)
        .collect()
    }

    #[tokio::test]
    async fn assigned_issues_become_tasks_and_pull_requests_do_not() {
        let (base, seen) = stub().await;
        let client = client(base);

        let projects = client.list_projects().await.unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].id, REPO);

        let tasks = client.list_tasks(REPO).await.unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].id, "acme/tracker/7");
        assert_eq!(tasks[0].acceptance_criteria, ["Right"]);
        // Parked by a human, so never offered to the auto loop.
        assert_eq!(ready(&client).await, ["acme/tracker/7"]);

        let line = seen.lock().unwrap()[0].clone();
        assert!(line.starts_with("GET /issues?"), "{line}");
        assert!(line.contains("filter=assigned") && line.contains("state=open"));
    }

    #[tokio::test]
    async fn an_ignored_repository_is_left_off_the_board() {
        let (base, _) = stub().await;
        let mut client = client(base);
        for (ignored, projects) in [("Tracker", 0), ("acme/tracker", 0), ("track", 1)] {
            client.connections[0].ignored_repos = vec![ignored.into()];
            let listed = client.list_projects().await.unwrap();
            assert_eq!(listed.len(), projects, "{ignored}");
        }
    }

    #[tokio::test]
    async fn each_owner_is_worked_through_its_own_connection() {
        let (first, seen_first) = stub().await;
        let (second, seen_second) = stub().await;
        let mut client = client(first);
        client.connections.push(GitHubConfig {
            owner: "other".into(),
            token: Some("second".into()),
            base_url: second,
            ..Default::default()
        });

        let ids: Vec<String> = client
            .list_projects()
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(ids, [REPO, "other/thing"]);

        seen_first.lock().unwrap().clear();
        seen_second.lock().unwrap().clear();
        assert_eq!(client.list_tasks("other/thing").await.unwrap().len(), 1);
        assert!(seen_first.lock().unwrap().is_empty());
        assert_eq!(seen_second.lock().unwrap().len(), 1);

        let error = client.list_tasks("stranger/repo").await.unwrap_err();
        assert!(error.message.contains("stranger is not connected"));
    }

    #[tokio::test]
    async fn one_broken_connection_does_not_hide_the_rest() {
        let (base, _) = stub().await;
        let mut client = client(base);
        client.connections.push(GitHubConfig {
            owner: "down".into(),
            token: Some("t".into()),
            base_url: "http://127.0.0.1:1".into(),
            repos: vec!["down/added".into()],
            ..Default::default()
        });
        // Including what was added by hand to the broken one.
        assert_eq!(client.list_projects().await.unwrap().len(), 2);
        client.connections.remove(0);
        client.connections[0].repos.clear();
        assert!(client.list_projects().await.is_err());
    }

    #[test]
    fn adding_and_removing_a_repository_undo_each_other() {
        let mut config = GitHubConfig {
            owner: "acme".into(),
            ignored_repos: vec!["tracker".into()],
            ..Default::default()
        };
        config.add_repo(REPO);
        config.add_repo("Acme/Tracker");
        assert_eq!(config.repos, [REPO]);
        assert!(!config.ignores(REPO));
        config.remove_repo(REPO);
        assert!(config.repos.is_empty() && config.ignores(REPO));
    }

    #[tokio::test]
    async fn a_pull_request_is_opened_for_a_pushed_branch() {
        let (base, seen) = stub().await;
        let url = client(base)
            .open_pull_request(REPO, "heretic/x", "main", "Fix", "For #7")
            .await
            .unwrap();
        assert_eq!(url, "https://example.test/pull/1");
        assert!(seen.lock().unwrap()[1].starts_with("POST /repos/acme/tracker/pulls "));
    }

    #[test]
    fn only_repository_names_reach_a_url_or_a_path() {
        for good in ["a/b", "some-org/x_y.z", "acme/.github"] {
            assert!(check_repo_name(good).is_ok(), "{good}");
        }
        for bad in ["a", "a/b/c", "../b", "a/..", "a/b?x", "-a/b", "a/", "a/-b"] {
            assert!(check_repo_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_active_cli_account_is_listed_first() {
        let json = br#"{"hosts":{"github.com":[{"login":"work","active":false},{"login":"home","active":true}],"ghe.test":[{"login":"x","active":true}]}}"#;
        assert_eq!(parse_accounts(json), ["home", "work"]);
        assert!(parse_accounts(b"unknown flag: --json").is_empty());
    }

    #[tokio::test]
    async fn a_run_is_started_with_the_discussion() {
        let (base, _) = stub().await;
        let task = client(base).get_task("acme/tracker/7").await.unwrap();
        assert_eq!(task.project_id, REPO);
        assert_eq!(task.comments[0].body, "Also on mobile");
    }

    #[tokio::test]
    async fn nothing_is_written_to_github_unless_asked() {
        let (base, seen) = stub().await;
        let client = client(base);
        let id = "acme/tracker/7";

        client
            .move_status(id, TaskStatus::InProgress, Some("Claude"))
            .await
            .unwrap();
        client.comment(id, "Tried", None).await.unwrap();
        client
            .move_status(id, TaskStatus::Todo, None)
            .await
            .unwrap();
        client
            .set_blocked_reason(id, Some("tests failed"))
            .await
            .unwrap();

        // Writing told GitHub nothing at all.
        assert!(seen.lock().unwrap().is_empty());

        assert!(ready(&client).await.is_empty());
        let task = client.get_task(id).await.unwrap();
        assert_eq!(task.blocked_reason.as_deref(), Some("tests failed"));
        assert_eq!(task.comments.last().unwrap().body, "Tried");

        assert!(seen.lock().unwrap().iter().all(|l| l.starts_with("GET ")));
    }

    #[tokio::test]
    async fn an_outcome_is_posted_once_when_asked() {
        let (base, seen) = stub().await;
        let mut client = client(base);
        client.connections[0].post_comments = true;
        let id = "acme/tracker/7";

        client
            .move_status(id, TaskStatus::InProgress, None)
            .await
            .unwrap();
        client.comment(id, "Done", Some("Claude")).await.unwrap();
        client
            .move_status(id, TaskStatus::Done, None)
            .await
            .unwrap();
        client.set_blocked_reason(id, Some("x")).await.unwrap();

        // Status and blockers still never leave this machine.
        let sent = seen.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].starts_with("POST /repos/acme/tracker/issues/7/comments "));
        // GitHub has it now, so a second copy would only repeat it.
        assert!(client.state.load().unwrap()[id].comments.is_empty());
    }

    #[tokio::test]
    async fn a_comment_that_cannot_be_posted_is_kept_and_reported() {
        let mut client = client("http://127.0.0.1:1".into());
        client.connections[0].post_comments = true;
        let id = "acme/tracker/7";
        assert!(client.comment(id, "Done", None).await.is_err());
        assert_eq!(client.state.load().unwrap()[id].comments[0].body, "Done");
    }

    #[test]
    fn a_public_comment_says_what_it_is_and_pings_nobody() {
        let text = public_comment("Ask @jo, run `npm i @types/node`\n```\na@b\n```\n@x", None);
        assert!(text.contains("Posted automatically by Heretic"));
        assert!(!text.contains("@jo") && !text.contains("@x"));
        assert!(text.contains("@types/node") && text.contains("a@b"));
    }

    #[tokio::test]
    async fn an_unreadable_record_stops_the_board_rather_than_losing_blockers() {
        let (base, _) = stub().await;
        let client = client(base);
        client
            .set_blocked_reason("acme/tracker/7", Some("no"))
            .await
            .unwrap();
        let path = std::env::temp_dir().join(format!("heretic-bad-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, "{ nope").unwrap();
        let broken = GitHubClient::with_state_file(client.connections.clone(), path).unwrap();
        assert!(broken.list_tasks(REPO).await.is_err());
    }

    #[test]
    fn only_issue_shaped_ids_are_accepted() {
        assert_eq!(parse_task_id("a/b/12").unwrap(), ("a/b", 12));
        for bad in ["b/12", "a/b/c", "../b/1", "a/b/c/1", ""] {
            assert!(parse_task_id(bad).is_err(), "{bad}");
        }
    }
}
