import { useEffect, useState } from "react";
import { useStore, currentBinding } from "../lib/store";
import type {
  ConnectionState,
  GitHubConfig,
  GitHubStatus,
  Settings,
} from "../lib/types";
import { emptyGitHubConfig, emptyLinearConfig } from "../lib/types";
import { api } from "../lib/bridge";
import {
  Badge,
  Button,
  Dot,
  Field,
  Input,
  Panel,
  Select,
  Toggle,
} from "../components/ui";
import { IconFolder } from "../components/icons";
import { AccessPanel } from "./AccessPanel";

export function SettingsView() {
  const {
    settings,
    saveSettings,
    saveBinding,
    chooseFolder,
    connection,
    board,
    notify,
    reconnect,
  } = useStore();
  const binding = useStore(currentBinding);
  const [draft, setDraft] = useState<Settings | null>(settings);

  useEffect(() => setDraft(settings), [settings]);

  if (!draft) return null;

  const dirty = JSON.stringify(draft.flux) !== JSON.stringify(settings?.flux);

  return (
    <div className="flex h-full flex-col">
      <header
        data-tauri-drag-region="deep"
        className="flex h-14 shrink-0 items-center border-b px-5"
      >
        <div>
          <h1 className="text-[15px] font-semibold tracking-tight">Settings</h1>
          <p className="text-[11.5px] text-[var(--text-muted)]">
            Where the board lives, and how this project is worked.
          </p>
        </div>
      </header>

      <div className="min-h-0 flex-1 overflow-y-auto px-5 py-4">
        <div className="mx-auto flex max-w-3xl flex-col gap-4">
          <Panel
            title="Flux server"
            description="Heretic reads projects, epics and tasks from here, and writes progress back."
            actions={
              <span className="flex items-center gap-1.5 text-[11.5px] text-[var(--text-muted)]">
                <Dot tone={connection.connected ? "success" : "danger"} />
                {connection.connected ? "Connected" : "Not connected"}
              </span>
            }
          >
            <div className="grid gap-3 px-4 py-4 sm:grid-cols-2">
              <Field label="Server URL" hint="The Flux web/API address, e.g. http://localhost:3000">
                <Input
                  value={draft.flux.base_url}
                  placeholder="http://localhost:3000"
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      flux: { ...draft.flux, base_url: e.target.value },
                    })
                  }
                />
              </Field>

              <Field
                label="API key"
                hint="Flux servers are locked by default. Leave empty only if yours runs with FLUX_ALLOW_ANONYMOUS."
              >
                <Input
                  type="password"
                  value={draft.flux.api_key ?? ""}
                  placeholder="flx_…"
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      flux: { ...draft.flux, api_key: e.target.value || null },
                    })
                  }
                />
              </Field>

              <div className="flex items-end gap-2 sm:col-span-2">
                <Button
                  variant="primary"
                  disabled={!dirty}
                  onClick={async () => {
                    await saveSettings(draft);
                    await reconnect();
                  }}
                >
                  Save and reconnect
                </Button>
                <Button onClick={() => void reconnect()}>Test connection</Button>
                {connection.error && (
                  <span className="text-[11.5px]" style={{ color: "var(--danger)" }}>
                    {connection.error}
                  </span>
                )}
              </div>
            </div>
          </Panel>

          <AccessPanel
            flux={draft.flux}
            connection={connection}
            onChange={(flux) => {
              const next = { ...draft, flux };
              setDraft(next);
              void saveSettings(next);
            }}
            onRecheck={() => void reconnect()}
            onNotify={notify}
          />

          <LinearPanel
            draft={draft}
            saved={settings}
            setDraft={setDraft}
            saveSettings={saveSettings}
            reloadProjects={reconnect}
          />

          <GitHubPanel
            draft={draft}
            saved={settings}
            setDraft={setDraft}
            saveSettings={saveSettings}
            reloadProjects={reconnect}
          />

          {binding && board ? (
            <Panel
              title={`How ${board.project.name} is worked`}
              description="These settings apply to every run in this project."
            >
              <div className="grid gap-3 px-4 py-4 sm:grid-cols-2">
                <Field
                  label="Repository folder"
                  hint={
                    binding.source === "github"
                      ? "Optional. Without one, Heretic keeps its own clone."
                      : undefined
                  }
                >
                  <div className="flex gap-2">
                    <Input
                      value={binding.repo_path ?? ""}
                      placeholder="Managed by Heretic"
                      readOnly
                    />
                    <Button
                      icon={<IconFolder className="size-3.5" />}
                      onClick={() => void chooseFolder(binding.project_id)}
                    >
                      {binding.repo_path ? "Change" : "Choose"}
                    </Button>
                    {binding.source === "github" && binding.repo_path && (
                      <Button
                        onClick={() => void saveBinding({ ...binding, repo_path: null })}
                      >
                        Clear
                      </Button>
                    )}
                  </div>
                </Field>

                <Field
                  label="Base branch"
                  hint="New work forks from here. Empty means whatever the repository has checked out."
                >
                  <Input
                    value={binding.base_branch ?? ""}
                    placeholder="main"
                    onChange={(e) =>
                      void saveBinding({
                        ...binding,
                        base_branch: e.target.value || null,
                      })
                    }
                  />
                </Field>

                <Field
                  label="Where agents work"
                  hint="A worktree per task lets several agents work at once without colliding."
                >
                  <Select
                    value={binding.isolation}
                    onChange={(value) =>
                      void saveBinding({
                        ...binding,
                        isolation: value as typeof binding.isolation,
                      })
                    }
                    options={[
                      { value: "worktree", label: "A git worktree per task" },
                      { value: "in_place", label: "In the folder itself (one at a time)" },
                    ]}
                  />
                </Field>

                <Field
                  label="When a run is approved"
                  hint={
                    binding.integration === "pull_request"
                      ? "The branch is pushed and a pull request opened. Nothing is merged."
                      : "Merging requires a clean main checkout; Heretic refuses rather than risk your work."
                  }
                >
                  <Select
                    value={binding.integration}
                    disabled={binding.isolation === "in_place"}
                    onChange={(value) =>
                      void saveBinding({
                        ...binding,
                        integration: value as typeof binding.integration,
                      })
                    }
                    options={[
                      { value: "leave", label: "Leave the branch for me to review" },
                      ...(binding.source === "github"
                        ? [{ value: "pull_request", label: "Open a pull request" }]
                        : []),
                      // Nobody looks in Heretic's own clone, so nothing merges there.
                      ...(binding.repo_path
                        ? [{ value: "merge", label: "Merge it into the base branch" }]
                        : []),
                    ]}
                  />
                </Field>

                <Field
                  label="Runs at once"
                  hint={
                    binding.isolation === "in_place"
                      ? "Forced to one — agents sharing a folder would overwrite each other."
                      : "How many tasks may be worked in parallel in this project."
                  }
                >
                  <Input
                    type="number"
                    min={1}
                    max={8}
                    disabled={binding.isolation === "in_place"}
                    value={binding.isolation === "in_place" ? 1 : binding.max_parallel}
                    onChange={(e) =>
                      void saveBinding({
                        ...binding,
                        max_parallel: Math.max(1, Number(e.target.value) || 1),
                      })
                    }
                  />
                </Field>

                <Field
                  label="Send back at most"
                  hint="After this many rejected reviews the run stops and asks for a human."
                >
                  <Input
                    type="number"
                    min={0}
                    max={5}
                    value={binding.pipeline.max_revisions}
                    onChange={(e) =>
                      void saveBinding({
                        ...binding,
                        pipeline: {
                          ...binding.pipeline,
                          max_revisions: Math.max(0, Number(e.target.value) || 0),
                        },
                      })
                    }
                  />
                </Field>

                <div className="sm:col-span-2">
                  <p className="mb-2 text-[12px] font-medium">Questions</p>
                  <StageToggle
                    label="Yolo mode"
                    description={
                      binding.pipeline.yolo
                        ? "Agents never stop to ask you anything — required for fully unattended runs."
                        : "An agent that is genuinely blocked may pause its run with a question; the run waits until you answer. An unattended run can sit waiting overnight."
                    }
                    checked={binding.pipeline.yolo}
                    onChange={(yolo) =>
                      void saveBinding({
                        ...binding,
                        pipeline: { ...binding.pipeline, yolo },
                      })
                    }
                  />
                </div>

                <div className="sm:col-span-2">
                  <p className="mb-2 text-[12px] font-medium">Stages</p>
                  <div className="flex flex-col gap-2">
                    <StageToggle
                      label="Plan first"
                      description="The orchestrator writes a brief before any code is touched. Worth it when the implementer is a smaller local model."
                      checked={binding.pipeline.plan}
                      onChange={(plan) =>
                        void saveBinding({
                          ...binding,
                          pipeline: { ...binding.pipeline, plan },
                        })
                      }
                    />
                    <StageToggle
                      label="Review the diff"
                      description="Nothing is marked done until the reviewer approves it."
                      checked={binding.pipeline.review}
                      onChange={(review) =>
                        void saveBinding({
                          ...binding,
                          pipeline: { ...binding.pipeline, review },
                        })
                      }
                    />
                    <StageToggle
                      label="Update the docs"
                      description="A documentation pass after the work is approved."
                      checked={binding.pipeline.document}
                      onChange={(document) =>
                        void saveBinding({
                          ...binding,
                          pipeline: { ...binding.pipeline, document },
                        })
                      }
                    />
                  </div>
                </div>
              </div>
            </Panel>
          ) : (
            <Panel title="Project settings">
              <p className="px-4 py-4 text-[12.5px] text-[var(--text-muted)]">
                Choose a project and set its folder to configure how it is worked.
              </p>
            </Panel>
          )}
        </div>
      </div>
    </div>
  );
}

/**
 * The Linear connection. One personal API key covers a whole workspace; its
 * teams appear in the sidebar as projects alongside Flux's.
 */
function LinearPanel({
  draft,
  saved,
  setDraft,
  saveSettings,
  reloadProjects,
}: {
  draft: Settings;
  saved: Settings | null;
  setDraft: (next: Settings) => void;
  saveSettings: (next: Settings) => Promise<void>;
  reloadProjects: () => Promise<void>;
}) {
  const [status, setStatus] = useState<ConnectionState | null>(null);
  const [testing, setTesting] = useState(false);

  const linear = draft.linear ?? emptyLinearConfig();
  const configured = Boolean(linear.api_key);
  const dirty =
    JSON.stringify(draft.linear ?? null) !== JSON.stringify(saved?.linear ?? null);

  async function test() {
    setTesting(true);
    try {
      setStatus(await api.testLinearConnection());
    } finally {
      setTesting(false);
    }
  }

  return (
    <Panel
      title="Linear"
      description="Optional. Connect a workspace and its teams appear as projects, their issues as tasks."
      actions={
        status ? (
          <span className="flex items-center gap-1.5 text-[11.5px] text-[var(--text-muted)]">
            <Dot tone={status.connected ? "success" : "danger"} />
            {status.connected ? "Connected" : "Not connected"}
          </span>
        ) : undefined
      }
    >
      <div className="grid gap-3 px-4 py-4 sm:grid-cols-2">
        <Field
          label="API key"
          hint="A personal API key from Linear's Settings → Security & access. Leave empty to disconnect."
        >
          <Input
            type="password"
            value={linear.api_key ?? ""}
            placeholder="lin_api_…"
            onChange={(e) =>
              setDraft({
                ...draft,
                linear: { ...linear, api_key: e.target.value || null },
              })
            }
          />
        </Field>

        <div className="flex items-end gap-2">
          <Button
            variant="primary"
            disabled={!dirty}
            onClick={async () => {
              await saveSettings(draft);
              await test();
              await reloadProjects();
            }}
          >
            Save
          </Button>
          <Button disabled={!configured || testing} onClick={() => void test()}>
            Test connection
          </Button>
        </div>

        {status?.error && (
          <span className="text-[11.5px] sm:col-span-2" style={{ color: "var(--danger)" }}>
            {status.error}
          </span>
        )}

        <p className="text-[11.5px] leading-snug text-[var(--text-muted)] sm:col-span-2">
          Linear has no Auto flag of its own, so the switch on a Linear epic is
          Heretic's — stored here in settings, not visible in Linear. Blocked
          tasks are recorded as a comment and moved back to the backlog.
        </p>
      </div>
    </Panel>
  );
}

/**
 * The GitHub connections: one per organisation or user, each worked as the
 * account chosen for it. Progress stays on this machine; the only things ever
 * written back are run outcomes and pull requests.
 */
function GitHubPanel({
  draft,
  saved,
  setDraft,
  saveSettings,
  reloadProjects,
}: Parameters<typeof LinearPanel>[0]) {
  const [statuses, setStatuses] = useState<GitHubStatus[]>([]);
  const [problem, setProblem] = useState<string | null>(null);
  const [testing, setTesting] = useState(false);
  const [accounts, setAccounts] = useState<string[]>([]);

  useEffect(() => {
    api.githubAccounts().then(setAccounts, () => setAccounts([]));
  }, []);

  const connections = draft.github ?? [];
  const dirty = JSON.stringify(connections) !== JSON.stringify(saved?.github ?? []);
  const logins = connections.map((c) => loginOf(c.owner));
  const incomplete = logins.some((login) => !login);
  const repeated = logins.find((login, i) => login && logins.indexOf(login) !== i);

  function change(index: number, patch: Partial<GitHubConfig>) {
    setDraft({
      ...draft,
      github: connections.map((c, i) => (i === index ? { ...c, ...patch } : c)),
    });
  }

  async function test() {
    setTesting(true);
    setProblem(null);
    try {
      setStatuses(await api.testGitHubConnections());
    } catch (error) {
      setProblem(String(error));
    } finally {
      setTesting(false);
    }
  }

  return (
    <Panel
      title="GitHub"
      description="Optional. Connect any number of organisations or users, each with the account to use for it."
    >
      <div className="flex flex-col gap-3 px-4 py-4">
        {connections.map((connection, index) => {
          const login = loginOf(connection.owner);
          const status = statuses.find((s) => s.owner.toLowerCase() === login);
          const known = accounts.map((name) => ({ value: name, label: name }));
          // An account that has since been logged out must still show as chosen.
          if (connection.account && !accounts.includes(connection.account)) {
            known.push({
              value: connection.account,
              label: `${connection.account} (not logged in)`,
            });
          }
          return (
            <div
              key={index}
              className="grid gap-3 rounded-lg border px-3 py-3 sm:grid-cols-2"
            >
              <Field label="Organisation or user" hint="Its name or URL.">
                <Input
                  value={connection.owner}
                  placeholder="https://github.com/your-org"
                  onChange={(e) => change(index, { owner: e.target.value })}
                />
              </Field>

              <Field
                label="GitHub account"
                hint="From the GitHub CLI. Run gh auth login to add another."
              >
                <Select
                  value={connection.account ?? ""}
                  onChange={(account) => change(index, { account: account || null })}
                  disabled={Boolean(connection.token)}
                  options={[{ value: "", label: "Whichever is active" }, ...known]}
                />
              </Field>

              <Field label="Token" hint="Only if you would rather not use the GitHub CLI.">
                <Input
                  type="password"
                  value={connection.token ?? ""}
                  placeholder="Using the account above"
                  onChange={(e) => change(index, { token: e.target.value || null })}
                />
              </Field>

              <Field
                label="Ignored repositories"
                hint="Comma-separated. Never shown, even with issues assigned to you."
              >
                <Input
                  value={connection.ignored_repos.join(",")}
                  placeholder="issue-tracker"
                  onChange={(e) =>
                    change(index, {
                      ignored_repos: e.target.value ? e.target.value.split(",") : [],
                    })
                  }
                />
              </Field>

              <div className="sm:col-span-2">
                <StageToggle
                  label="Comment on issues"
                  description="Post how each run ended on the GitHub issue, under this account. Everyone watching the repository is notified."
                  checked={connection.post_comments}
                  onChange={(post_comments) => change(index, { post_comments })}
                />
              </div>

              <div className="flex items-center justify-between gap-3 sm:col-span-2">
                <span className="flex min-w-0 items-center gap-1.5 text-[11.5px] text-[var(--text-muted)]">
                  {status && (
                    <>
                      <Dot tone={status.error ? "danger" : "success"} />
                      {status.error ?? `Connected · ${status.issues ?? 0} assigned to you`}
                    </>
                  )}
                </span>
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() =>
                    setDraft({
                      ...draft,
                      github: connections.filter((_, i) => i !== index),
                    })
                  }
                >
                  Disconnect
                </Button>
              </div>
            </div>
          );
        })}

        <div className="flex flex-wrap items-center gap-2">
          <Button
            onClick={() =>
              setDraft({
                ...draft,
                github: [...connections, emptyGitHubConfig(accounts[0] ?? null)],
              })
            }
          >
            Add organisation or account
          </Button>
          <Button
            variant="primary"
            disabled={!dirty || incomplete || Boolean(repeated)}
            onClick={async () => {
              await saveSettings(draft);
              await test();
              await reloadProjects();
            }}
          >
            Save
          </Button>
          <Button
            disabled={dirty || connections.length === 0 || testing}
            onClick={() => void test()}
          >
            Test connections
          </Button>
          {(repeated || problem) && (
            <span className="text-[11.5px]" style={{ color: "var(--danger)" }}>
              {repeated ? `${repeated} is listed twice.` : problem}
            </span>
          )}
        </div>

        <p className="text-[11.5px] leading-snug text-[var(--text-muted)]">
          Add repositories from the sidebar. Any with open issues assigned to you
          appear on their own. Heretic never relabels or closes an issue.
        </p>
      </div>
    </Panel>
  );
}

/** The bare login, whether a login or a URL was typed; matches the backend. */
function loginOf(owner: string): string {
  return (owner.trim().replace(/\/+$/, "").split("/").pop() ?? "").toLowerCase();
}

function StageToggle({
  label,
  description,
  checked,
  onChange,
}: {
  label: string;
  description: string;
  checked: boolean;
  onChange: (next: boolean) => void;
}) {
  return (
    <div
      className="flex items-start gap-3 rounded-lg border px-3 py-2.5"
      style={{ background: "var(--surface-2)" }}
    >
      <Toggle checked={checked} onChange={onChange} label={label} />
      <div className="min-w-0">
        <p className="text-[12.5px] font-medium">
          {label}{" "}
          {!checked && <Badge tone="neutral">off</Badge>}
        </p>
        <p className="text-[11.5px] leading-snug text-[var(--text-muted)]">
          {description}
        </p>
      </div>
    </div>
  );
}
