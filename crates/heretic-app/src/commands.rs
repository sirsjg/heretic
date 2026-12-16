//! Tauri commands — the API the interface calls.
//!
//! Every command returns `Result<_, String>` because Tauri surfaces the error
//! string directly to the caller, and the interface shows it to the user. The
//! messages are therefore written to be read by a person, not a developer.

use crate::state::AppState;
use heretic_core::config::{ProjectBinding, Settings};
use heretic_core::detect::{self, CliStatus, HostProbe, ModelHost};
use heretic_core::github::{self, Repository};
use heretic_core::model::{Epic, Project, SourceKind, Task};
use heretic_core::orchestrator::RunRecord;
use heretic_core::selection::BoardSnapshot;
use heretic_core::worktree::{self, Commit, FileChange};
use heretic_core::{Engine, FluxClient, GitHubClient, LinearClient, TaskSource};
use serde::Serialize;
use std::collections::HashSet;
use tauri::{Manager, State};

/// Label of the sign-in window, so a second attempt reuses it.
const SIGN_IN_WINDOW: &str = "flux-sign-in";

/// How long to wait for someone to finish signing in.
const SIGN_IN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

type Response<T> = Result<T, String>;

/// A task plus whether Heretic may start it, and why not.
#[derive(Serialize)]
pub struct TaskView {
    task: Task,
    ineligible: Option<&'static str>,
}

/// Everything one board screen needs, in a single round trip.
#[derive(Serialize)]
pub struct BoardView {
    project: Project,
    epics: Vec<Epic>,
    tasks: Vec<TaskView>,
    /// Task ids that could be started now, most important first.
    ready: Vec<String>,
}

#[derive(Serialize)]
pub struct ConnectionState {
    connected: bool,
    error: Option<String>,
    /// What kind of problem it is, so the interface can point at the fix rather
    /// than showing one undifferentiated red dot.
    kind: &'static str,
    /// Configuration that will bite later, even when the connection works.
    warnings: Vec<String>,
}

async fn client(state: &State<'_, AppState>) -> Response<FluxClient> {
    let settings = state.engine.settings().await;
    FluxClient::new(settings.flux).map_err(|error| error.to_string())
}

/// The client for one project's tracker. `source` comes from the interface
/// (which knows where a project was listed from); a saved binding is the
/// fallback, and Flux the default, so pre-existing callers keep working.
async fn source_client(
    state: &State<'_, AppState>,
    project_id: &str,
    source: Option<SourceKind>,
) -> Response<std::sync::Arc<dyn TaskSource>> {
    let settings = state.engine.settings().await;
    let kind = source
        .or_else(|| settings.binding(project_id).map(|b| b.source))
        .unwrap_or_default();
    Engine::source_for(&settings, kind).map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn get_settings(state: State<'_, AppState>) -> Response<Settings> {
    Ok(state.engine.settings().await)
}

#[tauri::command]
pub async fn save_settings(state: State<'_, AppState>, settings: Settings) -> Response<()> {
    state
        .store
        .save(&settings)
        .map_err(|error| error.to_string())?;
    state.engine.set_settings(settings).await;
    Ok(())
}

/// Insert or update one project's binding, leaving the rest of the settings alone.
#[tauri::command]
pub async fn save_binding(state: State<'_, AppState>, binding: ProjectBinding) -> Response<()> {
    let mut settings = state.engine.settings().await;
    settings.upsert_binding(binding);
    state
        .store
        .save(&settings)
        .map_err(|error| error.to_string())?;
    state.engine.set_settings(settings).await;
    Ok(())
}

#[tauri::command]
pub async fn test_connection(state: State<'_, AppState>) -> Response<ConnectionState> {
    let settings = state.engine.settings().await;
    let warnings = settings.flux.access_warnings();

    let client = match client(&state).await {
        Ok(client) => client,
        Err(error) => {
            return Ok(ConnectionState {
                connected: false,
                error: Some(error),
                kind: "unreachable",
                warnings,
            })
        }
    };

    // Listing projects exercises the whole path: the proxy, then Flux's own key.
    match client.list_projects().await {
        Ok(_) => {
            // Success is not proof of authentication. A server that requires a
            // key still answers a keyless GET with the public projects — an
            // empty list for a private board, which looks exactly like a
            // connected server with nothing on it.
            if let Ok(status) = client.auth_status().await {
                if status.needs_key() {
                    let base = settings.flux.normalised_base();
                    return Ok(ConnectionState {
                        connected: false,
                        error: Some(format!(
                            "This Flux server requires an API key, and none was accepted — so only \
public projects are visible. Create a key at {base}/auth and paste it above."
                        )),
                        kind: "flux_auth",
                        warnings,
                    });
                }
            }

            Ok(ConnectionState {
                connected: true,
                error: None,
                kind: "ok",
                warnings,
            })
        }
        Err(error) => {
            let (kind, message) = if error.is_proxy_challenge() {
                ("proxy_challenge", error.to_string())
            } else if error.is_auth() {
                (
                    "flux_auth",
                    "Flux rejected the API key. Check it in Settings.".to_string(),
                )
            } else {
                ("unreachable", error.to_string())
            };

            Ok(ConnectionState {
                connected: false,
                error: Some(message),
                kind,
                warnings,
            })
        }
    }
}

/// Projects from every configured tracker, each stamped with its source.
///
/// One tracker failing must not blank the other's board, so failures are only
/// fatal when nothing could be listed at all; the per-tracker connection tests
/// in Settings are where a broken credential gets diagnosed.
#[tauri::command]
pub async fn list_projects(state: State<'_, AppState>) -> Response<Vec<Project>> {
    let settings = state.engine.settings().await;

    let mut projects: Vec<Project> = Vec::new();
    let mut failures: Vec<String> = Vec::new();

    match client(&state).await {
        Ok(flux) => match flux.list_projects().await {
            Ok(mut listed) => projects.append(&mut listed),
            Err(error) => failures.push(error.to_string()),
        },
        Err(error) => failures.push(error),
    }

    let others = [
        (settings.linear_enabled(), SourceKind::Linear),
        (settings.github_enabled(), SourceKind::GitHub),
    ];
    for (_, kind) in others.into_iter().filter(|(enabled, _)| *enabled) {
        match Engine::source_for(&settings, kind) {
            Ok(source) => match source.list_projects().await {
                Ok(mut listed) => projects.append(&mut listed),
                Err(error) => failures.push(error.to_string()),
            },
            Err(error) => failures.push(error.to_string()),
        }
    }

    if projects.is_empty() {
        if let Some(failure) = failures.into_iter().next() {
            return Err(failure);
        }
    }
    Ok(projects)
}

#[tauri::command]
pub async fn get_board(
    state: State<'_, AppState>,
    project_id: String,
    source: Option<SourceKind>,
) -> Response<BoardView> {
    let client = source_client(&state, &project_id, source).await?;

    let (project, epics, tasks) = tokio::try_join!(
        client.get_project(&project_id),
        client.list_epics(&project_id),
        client.list_tasks(&project_id),
    )
    .map_err(|error| error.to_string())?;

    let running: HashSet<String> = state.engine.running_task_ids().await;
    let board = BoardSnapshot {
        epics: &epics,
        tasks: &tasks,
    };

    let ready: Vec<String> = board
        .candidates(&running)
        .into_iter()
        .map(|candidate| candidate.task.id)
        .collect();

    let views = tasks
        .iter()
        .map(|task| TaskView {
            task: task.clone(),
            ineligible: board.eligibility(task, &running).map(|why| why.describe()),
        })
        .collect();

    Ok(BoardView {
        project,
        epics,
        tasks: views,
        ready,
    })
}

/// Flip an epic's Auto switch.
///
/// On Flux this writes to the server, so the change is visible on the board
/// and to anything else watching it. Linear and GitHub have no such field, so the flag is
/// Heretic's own, kept in settings alongside the connection.
#[tauri::command]
pub async fn set_epic_auto(
    state: State<'_, AppState>,
    epic_id: String,
    auto: bool,
    source: Option<SourceKind>,
) -> Response<()> {
    match source.unwrap_or_default() {
        SourceKind::Flux => client(&state)
            .await?
            .set_epic_auto(&epic_id, auto)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string()),
        kind @ (SourceKind::Linear | SourceKind::GitHub) => {
            let mut settings = state.engine.settings().await;
            let auto_epics = if kind == SourceKind::Linear {
                &mut settings
                    .linear
                    .get_or_insert_with(Default::default)
                    .auto_epics
            } else {
                &mut settings
                    .github_for(&epic_id)
                    .ok_or("That GitHub owner is no longer connected.")?
                    .auto_epics
            };
            auto_epics.retain(|id| id != &epic_id);
            if auto {
                auto_epics.push(epic_id);
            }
            state
                .store
                .save(&settings)
                .map_err(|error| error.to_string())?;
            state.engine.set_settings(settings).await;
            Ok(())
        }
    }
}

/// Exercise the Linear connection: one authenticated whoami round trip.
#[tauri::command]
pub async fn test_linear_connection(state: State<'_, AppState>) -> Response<ConnectionState> {
    let settings = state.engine.settings().await;

    if !settings.linear_enabled() {
        return Ok(ConnectionState {
            connected: false,
            error: Some("No Linear API key is set.".into()),
            kind: "unconfigured",
            warnings: Vec::new(),
        });
    }

    let client = match LinearClient::new(settings.linear.clone().unwrap_or_default()) {
        Ok(client) => client,
        Err(error) => {
            return Ok(ConnectionState {
                connected: false,
                error: Some(error.to_string()),
                kind: "unreachable",
                warnings: Vec::new(),
            })
        }
    };

    match client.viewer_name().await {
        Ok(_) => Ok(ConnectionState {
            connected: true,
            error: None,
            kind: "ok",
            warnings: Vec::new(),
        }),
        Err(error) => Ok(ConnectionState {
            connected: false,
            error: Some(error.to_string()),
            kind: if error.is_auth() {
                "linear_auth"
            } else {
                "unreachable"
            },
            warnings: Vec::new(),
        }),
    }
}

/// How one GitHub connection is doing.
#[derive(Serialize)]
pub struct GitHubStatus {
    owner: String,
    /// Open issues assigned to the account, when it could be asked.
    issues: Option<usize>,
    error: Option<String>,
}

/// Exercise every GitHub connection by reading what it is there to read.
#[tauri::command]
pub async fn test_github_connections(state: State<'_, AppState>) -> Response<Vec<GitHubStatus>> {
    let settings = state.engine.settings().await;
    if !settings.github_enabled() {
        return Ok(Vec::new());
    }
    let client = GitHubClient::new(settings.github).map_err(|error| error.to_string())?;
    Ok(client
        .check()
        .await
        .into_iter()
        .map(|(owner, result)| GitHubStatus {
            owner,
            issues: result.as_ref().ok().copied(),
            error: result.err().map(|error| error.to_string()),
        })
        .collect())
}

/// The accounts the GitHub CLI can act as, the active one first.
#[tauri::command]
pub async fn github_accounts() -> Response<Vec<String>> {
    Ok(github::cli_accounts().await)
}

/// Repositories that could be added as projects.
#[derive(Serialize)]
pub struct RepositoryList {
    repositories: Vec<Repository>,
    /// Why any connection could not be listed.
    problems: Vec<String>,
}

#[tauri::command]
pub async fn list_github_repositories(state: State<'_, AppState>) -> Response<RepositoryList> {
    let settings = state.engine.settings().await;
    let client = GitHubClient::new(settings.github).map_err(|error| error.to_string())?;
    let (repositories, problems) = client.repositories().await;
    Ok(RepositoryList {
        repositories,
        problems,
    })
}

/// Put a repository in the sidebar. Returns its project id.
#[tauri::command]
pub async fn add_github_project(state: State<'_, AppState>, full_name: String) -> Response<String> {
    let client = GitHubClient::new(state.engine.settings().await.github)
        .map_err(|error| error.to_string())?;
    let id = client
        .repository(full_name.trim())
        .await
        .map_err(|error| format!("Could not add {}: {error}", full_name.trim()))?
        .full_name;

    // Read again: looking the repository up took a round trip.
    let mut settings = state.engine.settings().await;
    settings
        .github_for(&id)
        .ok_or("That GitHub owner is no longer connected.")?
        .add_repo(&id);
    persist(&state, settings).await?;
    Ok(id)
}

/// Take a repository out of the sidebar, even if it has issues waiting.
#[tauri::command]
pub async fn remove_github_project(state: State<'_, AppState>, project_id: String) -> Response<()> {
    let mut settings = state.engine.settings().await;
    settings
        .github_for(&project_id)
        .ok_or("That GitHub owner is no longer connected.")?
        .remove_repo(&project_id);
    persist(&state, settings).await
}

async fn persist(state: &State<'_, AppState>, settings: Settings) -> Response<()> {
    state
        .store
        .save(&settings)
        .map_err(|error| error.to_string())?;
    state.engine.set_settings(settings).await;
    Ok(())
}

/// Check a chosen folder before it is saved, and return the checkout's top.
///
/// A folder that merely contains repositories, or a clone of the wrong one, is
/// otherwise only discovered when a run fails.
#[tauri::command]
pub async fn check_folder(
    state: State<'_, AppState>,
    project_id: String,
    path: String,
) -> Response<String> {
    let top = worktree::top_level(std::path::Path::new(&path))
        .await
        .map_err(|_| {
            format!("{path} is not a git repository. Choose the repository's own folder.")
        })?;
    let mut settings = state.engine.settings().await;
    if settings.github_for(&project_id).is_some() {
        let client = GitHubClient::new(settings.github).map_err(|error| error.to_string())?;
        let remote = client
            .remote_in(&top, &project_id)
            .await
            .map_err(|error| error.to_string())?;
        if remote.is_none() {
            return Err(format!("{} is not a clone of {project_id}.", top.display()));
        }
    }
    Ok(top.display().to_string())
}

/// Push a finished run's branch and open a pull request for it.
#[tauri::command]
pub async fn open_pull_request(state: State<'_, AppState>, run_id: String) -> Response<String> {
    state
        .engine
        .open_pull_request(&run_id)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn list_runs(state: State<'_, AppState>) -> Response<Vec<RunRecord>> {
    Ok(state.engine.runs().await)
}

#[tauri::command]
pub async fn start_task(
    state: State<'_, AppState>,
    project_id: String,
    task_id: String,
) -> Response<String> {
    state
        .engine
        .start_task(&project_id, &task_id)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn stop_run(state: State<'_, AppState>, run_id: String) -> Response<bool> {
    Ok(state.engine.stop_run(&run_id).await)
}

/// Answer the question a paused run is waiting on. Returns false when the run
/// is no longer waiting — stopped, finished, or already answered.
#[tauri::command]
pub async fn answer_question(
    state: State<'_, AppState>,
    run_id: String,
    answer: String,
) -> Response<bool> {
    Ok(state.engine.answer_question(&run_id, answer).await)
}

#[tauri::command]
pub async fn dismiss_run(state: State<'_, AppState>, run_id: String) -> Response<bool> {
    Ok(state.engine.dismiss_run(&run_id).await)
}

/// Merge a finished run's branch into the branch it came from, then remove its
/// worktree.
#[tauri::command]
pub async fn integrate_run(state: State<'_, AppState>, run_id: String) -> Response<()> {
    state
        .engine
        .integrate_run(&run_id)
        .await
        .map_err(|error| error.to_string())
}

/// Throw a finished run's work away: worktree removed, branch deleted.
#[tauri::command]
pub async fn discard_run_work(state: State<'_, AppState>, run_id: String) -> Response<()> {
    state
        .engine
        .discard_run_work(&run_id)
        .await
        .map_err(|error| error.to_string())
}

// --- Reading a run's work ----------------------------------------------------

/// Every file a run touched, with its line counts — the list behind the
/// Changes tab.
#[tauri::command]
pub async fn run_changed_files(
    state: State<'_, AppState>,
    run_id: String,
) -> Response<Vec<FileChange>> {
    state
        .engine
        .run_changed_files(&run_id)
        .await
        .map_err(|error| error.to_string())
}

/// One file's diff, as a unified patch.
#[tauri::command]
pub async fn run_file_diff(
    state: State<'_, AppState>,
    run_id: String,
    path: String,
) -> Response<String> {
    state
        .engine
        .run_file_diff(&run_id, &path)
        .await
        .map_err(|error| error.to_string())
}

/// The commits a run put on its branch, newest first.
#[tauri::command]
pub async fn run_commits(state: State<'_, AppState>, run_id: String) -> Response<Vec<Commit>> {
    state
        .engine
        .run_commits(&run_id)
        .await
        .map_err(|error| error.to_string())
}

/// The patch one of those commits introduced.
#[tauri::command]
pub async fn run_commit_diff(
    state: State<'_, AppState>,
    run_id: String,
    sha: String,
) -> Response<String> {
    state
        .engine
        .run_commit_diff(&run_id, &sha)
        .await
        .map_err(|error| error.to_string())
}

/// Start whatever auto-enabled work is ready right now.
#[tauri::command]
pub async fn tick_auto(state: State<'_, AppState>) -> Response<Vec<String>> {
    Ok(state.engine.tick_auto().await)
}

// --- Signing in through an identity proxy ------------------------------------

/// Open a real browser window at the Flux server so the user can complete their
/// provider's OAuth flow, then lift the resulting session cookie out of the
/// webview and keep it.
///
/// This is the convenience path. A proxy session expires, which is fine while
/// someone is watching but not for unattended runs — those want a service token
/// under Settings → Access instead.
#[tauri::command]
pub async fn flux_sign_in(app: tauri::AppHandle, state: State<'_, AppState>) -> Response<String> {
    let settings = state.engine.settings().await;
    let base = settings.flux.normalised_base();

    let url = tauri::Url::parse(&base).map_err(|_| format!("{base} is not a valid URL."))?;

    // Reuse the window if a previous attempt left one open.
    if let Some(existing) = app.get_webview_window(SIGN_IN_WINDOW) {
        let _ = existing.close();
    }

    let window = tauri::WebviewWindowBuilder::new(
        &app,
        SIGN_IN_WINDOW,
        tauri::WebviewUrl::External(url.clone()),
    )
    .title("Sign in to Flux")
    .inner_size(520.0, 720.0)
    .build()
    .map_err(|error| format!("Could not open a sign-in window: {error}"))?;

    // Poll until the cookies we hold are good enough to reach the Flux API.
    let deadline = std::time::Instant::now() + SIGN_IN_TIMEOUT;
    loop {
        if std::time::Instant::now() > deadline {
            let _ = window.close();
            return Err("Sign-in timed out.".into());
        }

        // The user closing the window is a cancellation, not a failure to report.
        if app.get_webview_window(SIGN_IN_WINDOW).is_none() {
            return Err("Sign-in was cancelled.".into());
        }

        if let Some(cookie) = collect_cookies(&window, &url) {
            let mut candidate = settings.flux.clone();
            candidate.cookie = Some(cookie.clone());

            if let Ok(client) = FluxClient::new(candidate.clone()) {
                if client.list_projects().await.is_ok() {
                    let mut saved = state.engine.settings().await;
                    saved.flux.cookie = Some(cookie);
                    state.store.save(&saved).map_err(|e| e.to_string())?;
                    state.engine.set_settings(saved).await;

                    let _ = window.close();
                    return Ok("Signed in.".to_string());
                }
            }
        }

        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    }
}

/// Forget the stored session cookie.
#[tauri::command]
pub async fn flux_sign_out(state: State<'_, AppState>) -> Response<()> {
    let mut settings = state.engine.settings().await;
    settings.flux.cookie = None;
    state.store.save(&settings).map_err(|e| e.to_string())?;
    state.engine.set_settings(settings).await;
    Ok(())
}

/// Every cookie the webview holds for the Flux origin, as a `Cookie` header value.
///
/// Proxy session cookies have no standard name, so we take them all rather than
/// guessing at `CF_Authorization`, `_oauth2_proxy`, `authelia_session` and the rest.
fn collect_cookies(window: &tauri::WebviewWindow, url: &tauri::Url) -> Option<String> {
    let cookies = window.cookies_for_url(url.clone()).ok()?;
    let pairs: Vec<String> = cookies
        .iter()
        .map(|cookie| format!("{}={}", cookie.name(), cookie.value()))
        .collect();

    (!pairs.is_empty()).then(|| pairs.join("; "))
}

// --- Discovering what is available to run ------------------------------------

/// Everything Heretic can find: agent CLIs on this machine, and the models
/// each configured host is holding.
#[derive(Serialize)]
pub struct Environment {
    clis: Vec<CliStatus>,
    hosts: Vec<HostProbe>,
    /// Which platform this is, so the interface can leave room for macOS
    /// window controls.
    os: &'static str,
}

/// Scan for agent CLIs and model hosts.
///
/// Hosts are probed concurrently: a machine that is asleep should not hold up
/// the ones that are awake.
#[tauri::command]
pub async fn detect_environment(state: State<'_, AppState>) -> Response<Environment> {
    let settings = state.engine.settings().await;
    let (clis, hosts) = tokio::join!(detect::probe_clis(), detect::probe_hosts(&settings.hosts));

    Ok(Environment {
        clis,
        hosts,
        os: std::env::consts::OS,
    })
}

/// Look at one address without saving it, so a host can be checked before it is
/// added.
#[tauri::command]
pub async fn probe_host(name: String, base_url: String) -> Response<HostProbe> {
    let host = ModelHost {
        id: "probe".into(),
        name,
        base_url,
    };
    Ok(detect::probe_host(&host).await)
}

/// Add or update a model host.
#[tauri::command]
pub async fn save_host(state: State<'_, AppState>, host: ModelHost) -> Response<()> {
    let mut settings = state.engine.settings().await;
    // Store the address in a canonical form so `/v1` pasted by hand does not
    // become `/v1/v1` later.
    let host = ModelHost {
        base_url: detect::normalise_host_base(&host.base_url),
        ..host
    };
    settings.upsert_host(host);
    state.store.save(&settings).map_err(|e| e.to_string())?;
    state.engine.set_settings(settings).await;
    Ok(())
}

#[tauri::command]
pub async fn remove_host(state: State<'_, AppState>, host_id: String) -> Response<()> {
    let mut settings = state.engine.settings().await;
    settings.remove_host(&host_id);
    state.store.save(&settings).map_err(|e| e.to_string())?;
    state.engine.set_settings(settings).await;
    Ok(())
}

/// Which platform this is. Called once at startup, so the interface can leave
/// room for the macOS window controls.
#[tauri::command]
pub fn platform() -> &'static str {
    std::env::consts::OS
}

/// The OpenAI-compatible base a runner should use for a host.
#[tauri::command]
pub fn openai_base(base_url: String) -> String {
    detect::openai_base(&base_url)
}
