import { useEffect, useMemo, useState } from "react";
import { api } from "../lib/bridge";
import { useStore } from "../lib/store";
import type { Repository } from "../lib/types";
import { Badge, Button, Input, Spinner } from "./ui";
import { IconClose } from "./icons";

const SHOWN = 100;

/** Pick a GitHub repository to show in the sidebar. No local copy is needed. */
export function AddProject({ onClose }: { onClose: () => void }) {
  const { projects, settings, addProject, openScreen } = useStore();
  const [repositories, setRepositories] = useState<Repository[] | null>(null);
  const [problems, setProblems] = useState<string[]>([]);
  const [query, setQuery] = useState("");
  const [adding, setAdding] = useState<string | null>(null);
  const connected = (settings?.github?.length ?? 0) > 0;

  useEffect(() => {
    if (!connected) return;
    let stale = false;
    api
      .listGitHubRepositories()
      .then((listed) => {
        if (stale) return;
        setRepositories(listed.repositories);
        setProblems(listed.problems);
      })
      .catch((error: unknown) => {
        if (stale) return;
        setRepositories([]);
        setProblems([String(error)]);
      });
    return () => {
      stale = true;
    };
  }, [connected]);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => event.key === "Escape" && onClose();
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  const wanted = query.trim().toLowerCase();
  const matches = useMemo(() => {
    const present = new Set(projects.map((project) => project.id));
    return (repositories ?? []).filter(
      (repo) =>
        !present.has(repo.full_name) &&
        `${repo.full_name} ${repo.description ?? ""}`.toLowerCase().includes(wanted),
    );
  }, [repositories, projects, wanted]);
  // A repository the listing missed can still be added by its full name.
  const typed =
    /^[\w.-]+\/[\w.-]+$/.test(query.trim()) &&
    !matches.some((repo) => repo.full_name.toLowerCase() === wanted)
      ? query.trim()
      : null;

  async function add(fullName: string) {
    setAdding(fullName);
    if (await addProject(fullName)) onClose();
    else setAdding(null);
  }

  return (
    <div
      className="fixed inset-0 z-50 grid place-items-start justify-center pt-24"
      style={{ background: "rgb(0 0 0 / 0.45)" }}
      onMouseDown={(event) => event.target === event.currentTarget && onClose()}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-label="Add project"
        className="flex max-h-[70vh] w-[34rem] max-w-[92vw] flex-col rounded-xl border shadow-xl"
        style={{ background: "var(--surface)" }}
      >
        <header className="flex items-center justify-between px-4 pb-2 pt-3">
          <h2 className="text-[13.5px] font-semibold">Add project</h2>
          <button onClick={onClose} aria-label="Close" className="text-[var(--text-faint)]">
            <IconClose className="size-4" />
          </button>
        </header>

        {!connected ? (
          <div className="px-4 pb-4 text-[12.5px] text-[var(--text-muted)]">
            <p className="mb-3">Connect a GitHub organisation or account first.</p>
            <Button
              variant="primary"
              onClick={() => {
                openScreen("settings");
                onClose();
              }}
            >
              Open Settings
            </Button>
          </div>
        ) : (
          <>
            <div className="px-4 pb-3">
              <Input
                autoFocus
                value={query}
                placeholder="Search, or type owner/name"
                onChange={(event) => setQuery(event.target.value)}
              />
              {problems.map((problem) => (
                <p key={problem} className="mt-2 text-[11.5px]" style={{ color: "var(--danger)" }}>
                  {problem}
                </p>
              ))}
            </div>

            <ul className="min-h-0 flex-1 overflow-y-auto border-t">
              {typed && (
                <Row
                  name={typed}
                  busy={adding === typed}
                  disabled={adding !== null}
                  onAdd={() => void add(typed)}
                />
              )}
              {matches.slice(0, SHOWN).map((repo) => (
                <Row
                  key={repo.full_name}
                  name={repo.full_name}
                  description={repo.description}
                  isPublic={!repo.private}
                  busy={adding === repo.full_name}
                  disabled={adding !== null}
                  onAdd={() => void add(repo.full_name)}
                />
              ))}
              {matches.length > SHOWN && (
                <li className="px-4 py-2.5 text-[11.5px] text-[var(--text-faint)]">
                  {matches.length - SHOWN} more — keep typing to narrow it down.
                </li>
              )}
              {repositories === null && (
                <li className="grid place-items-center py-6">
                  <Spinner className="size-4 text-[var(--text-faint)]" />
                </li>
              )}
              {repositories !== null && matches.length === 0 && !typed && (
                <li className="px-4 py-4 text-[12px] text-[var(--text-faint)]">
                  Nothing left to add that matches.
                </li>
              )}
            </ul>
          </>
        )}
      </div>
    </div>
  );
}

function Row({
  name,
  description,
  isPublic,
  busy,
  disabled,
  onAdd,
}: {
  name: string;
  description?: string | null;
  isPublic?: boolean;
  busy: boolean;
  disabled: boolean;
  onAdd: () => void;
}) {
  return (
    <li className="flex items-center gap-3 border-b px-4 py-2 last:border-b-0">
      <div className="min-w-0 flex-1">
        <p className="flex items-center gap-2 text-[12.5px]">
          <span className="truncate">{name}</span>
          {isPublic && <Badge>public</Badge>}
        </p>
        {description && (
          <p className="truncate text-[11.5px] text-[var(--text-muted)]">{description}</p>
        )}
      </div>
      <Button size="sm" disabled={disabled} onClick={onAdd}>
        {busy ? "Adding…" : "Add"}
      </Button>
    </li>
  );
}
