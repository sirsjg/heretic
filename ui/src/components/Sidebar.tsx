import { useState } from "react";
import { bindingFor, useStore } from "../lib/store";
import type { ConnectionState } from "../lib/types";
import { SOURCE_LABELS, isActive } from "../lib/types";
import { AddProject } from "./AddProject";
import { Badge, Dot, cx } from "./ui";
import {
  IconBoard,
  IconModels,
  IconMoon,
  IconRefresh,
  IconSettings,
  IconSun,
} from "./icons";

export function Sidebar() {
  const state = useStore();
  const [adding, setAdding] = useState(false);
  const {
    projects,
    selectedProjectId,
    selectProject,
    screen,
    openScreen,
    settings,
    connection,
    runs,
    theme,
    toggleTheme,
    syncing,
    syncFromFlux,
  } = state;

  // Someone working only from another tracker has never set Flux up, and a
  // permanent red light about it would tell them nothing.
  const fluxUnused =
    !connection.connected &&
    !settings?.flux.api_key &&
    settings?.flux.base_url === "http://localhost:3000" &&
    Boolean(settings.github?.length || settings.linear?.api_key);

  const activeRuns = runs.filter(isActive).length;
  const waitingRuns = runs.filter((run) => run.status === "waiting").length;

  return (
    <aside
      style={{ background: "var(--surface)" }}
      className="flex w-60 shrink-0 flex-col border-r"
    >
      {adding && <AddProject onClose={() => setAdding(false)} />}
      <div
        data-tauri-drag-region="deep"
        className="titlebar-safe flex h-14 items-center px-4 pt-1"
      >
        <span className="font-brand text-[19px] font-bold tracking-wide">Heretic</span>
      </div>

      {!fluxUnused && (
        <ConnectionPill connection={connection} url={settings?.flux.base_url} />
      )}

      <nav className="flex-1 overflow-y-auto px-2 pb-2">
        <div className="flex items-center justify-between px-2 pb-1.5 pt-3">
          <p className="text-[10.5px] font-semibold uppercase tracking-wider text-[var(--text-faint)]">
            Projects
          </p>
          <button
            onClick={() => void syncFromFlux()}
            disabled={syncing}
            title="Refresh (changes normally arrive on their own)"
            className="rounded p-0.5 text-[var(--text-faint)] transition-colors hover:bg-[var(--surface-3)] hover:text-[var(--text-muted)]"
          >
            <IconRefresh className={cx("size-3", syncing && "animate-spin")} />
          </button>
        </div>

        {projects.length === 0 && (
          <p className="px-2 py-2 text-[12px] leading-snug text-[var(--text-faint)]">
            No projects yet. Add one below, or connect a Flux server in Settings.
          </p>
        )}

        {projects.map((project) => {
          const binding = bindingFor(state, project.id);
          const running = runs.some(
            (run) => run.project_id === project.id && isActive(run),
          );
          const waiting = runs.some(
            (run) => run.project_id === project.id && run.status === "waiting",
          );
          const active = project.id === selectedProjectId && screen === "board";
          return (
            <button
              key={project.id}
              onClick={() => void selectProject(project.id)}
              style={active ? { background: "var(--accent-soft)" } : undefined}
              className={cx(
                "group mb-0.5 flex w-full items-center gap-2 rounded-lg px-2 py-1.5 text-left transition-colors",
                !active && "hover:bg-[var(--surface-3)]",
              )}
            >
              <span
                className={cx(
                  "size-1.5 shrink-0 rounded-full",
                  running && "running-dot",
                )}
                style={{
                  background: waiting
                    ? "var(--warn)"
                    : binding
                      ? "var(--success)"
                      : "var(--text-faint)",
                }}
                title={
                  waiting
                    ? "A run is waiting for your answer"
                    : running
                      ? "A run is in progress"
                      : binding
                        ? "Ready to run"
                        : "No folder set"
                }
              />
              <span
                className={cx(
                  "min-w-0 flex-1 truncate text-[13px]",
                  active && "font-medium",
                )}
                style={active ? { color: "var(--accent-text)" } : undefined}
              >
                {project.name}
              </span>
              {project.source && project.source !== "flux" && (
                <Badge
                  tone="neutral"
                  title={`This project comes from ${SOURCE_LABELS[project.source]}`}
                >
                  {SOURCE_LABELS[project.source]}
                </Badge>
              )}
              {binding?.auto_run && (
                <Badge tone="accent" title="Auto-run is on for this project">
                  Auto
                </Badge>
              )}
            </button>
          );
        })}

        <button
          onClick={() => setAdding(true)}
          className="mt-1 w-full rounded-lg px-2 py-1.5 text-left text-[12.5px] text-[var(--text-muted)] transition-colors hover:bg-[var(--surface-3)] hover:text-[var(--text)]"
        >
          + Add project
        </button>
      </nav>

      <div className="border-t p-2">
        <NavItem
          icon={<IconBoard />}
          label="Runs"
          badge={
            waitingRuns > 0
              ? `${waitingRuns} waiting`
              : activeRuns > 0
                ? String(activeRuns)
                : undefined
          }
          badgeTone={waitingRuns > 0 ? "warn" : "accent"}
          active={screen === "run"}
          onClick={() => openScreen("run")}
        />
        <NavItem
          icon={<IconModels />}
          label="Models & roles"
          active={screen === "models"}
          onClick={() => openScreen("models")}
        />

        <button
          onClick={toggleTheme}
          className="mt-1 flex w-full items-center gap-2 rounded-lg px-2 py-1.5 text-[13px] text-[var(--text-muted)] transition-colors hover:bg-[var(--surface-3)]"
        >
          {theme === "dark" ? <IconSun /> : <IconMoon />}
          {theme === "dark" ? "Light theme" : "Dark theme"}
        </button>
        <NavItem
          icon={<IconSettings />}
          label="Settings"
          active={screen === "settings"}
          onClick={() => openScreen("settings")}
        />
      </div>
    </aside>
  );
}

function NavItem({
  icon,
  label,
  badge,
  badgeTone = "accent",
  active,
  onClick,
}: {
  icon: React.ReactNode;
  label: string;
  badge?: string;
  badgeTone?: "accent" | "warn";
  active: boolean;
  onClick: () => void;
}) {
  return (
    <button
      onClick={onClick}
      style={active ? { background: "var(--accent-soft)", color: "var(--accent-text)" } : undefined}
      className={cx(
        "flex w-full items-center gap-2 rounded-lg px-2 py-1.5 text-[13px] transition-colors",
        !active && "text-[var(--text-muted)] hover:bg-[var(--surface-3)]",
      )}
    >
      {icon}
      <span className="flex-1 text-left">{label}</span>
      {badge && <Badge tone={badgeTone}>{badge}</Badge>}
    </button>
  );
}

function ConnectionPill({
  connection,
  url,
}: {
  connection: ConnectionState;
  url?: string;
}) {
  const host = url?.replace(/^https?:\/\//, "") ?? "not configured";
  // Naming the layer matters: a proxy challenge is fixed under Access, an
  // unreachable server is not.
  const label = connection.connected
    ? "Flux connected"
    : connection.kind === "proxy_challenge"
      ? "Blocked by the proxy"
      : connection.kind === "flux_auth"
        ? "Flux rejected the key"
        : "Flux unreachable";
  return (
    <div className="mx-2 mb-1 flex items-center gap-2 rounded-lg px-2 py-1.5" style={{ background: "var(--surface-2)" }}>
      <Dot tone={connection.connected ? "success" : "danger"} pulse={connection.connected} />
      <div className="min-w-0 flex-1">
        <p className="truncate text-[11.5px] font-medium leading-tight">{label}</p>
        <p className="truncate text-[10.5px] leading-tight text-[var(--text-faint)]" title={connection.error ?? host}>
          {connection.error ?? host}
        </p>
      </div>
    </div>
  );
}
