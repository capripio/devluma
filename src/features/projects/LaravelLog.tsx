import { useEffect, useState } from "react";
import { Button } from "../../components/Button";
import { ConfirmChangeDialog } from "../../components/ConfirmChangeDialog";
import { ErrorPanel } from "../../components/ErrorPanel";
import { formatBytes } from "../../lib/format";
import { ipc } from "../../lib/ipc";
import { useAsync } from "../../lib/useAsync";
import type { ProjectView } from "../../types/dto";

const REFRESH_MS = 5000;
const PAGE = 50;
const SEVERE = new Set(["emergency", "alert", "critical", "error"]);

/** The project's own Laravel log: newest file, newest entry first. */
export function LaravelLog({ project }: { project: ProjectView }) {
  const [open, setOpen] = useState(false);
  return (
    <details className="text-sm" onToggle={(e) => setOpen(e.currentTarget.open)}>
      <summary className="cursor-pointer font-semibold">Laravel log</summary>
      {open && <Entries project={project} />}
    </details>
  );
}

function Entries({ project }: { project: ProjectView }) {
  const log = useAsync(() => ipc.getLaravelLog(project.id));
  const [level, setLevel] = useState("");
  const [search, setSearch] = useState("");
  const [shown, setShown] = useState(PAGE);
  const [clearing, setClearing] = useState(false);
  const { refresh } = log;

  useEffect(() => {
    const timer = window.setInterval(() => {
      if (!document.hidden) refresh();
    }, REFRESH_MS);
    return () => window.clearInterval(timer);
  }, [refresh]);

  if (log.status === "error") return <ErrorPanel error={log.error} onRetry={log.reload} />;
  if (log.status !== "success") return <p role="status">Reading the log…</p>;
  const { file, path, sizeBytes, truncated, entries } = log.data;
  if (!file || !path) {
    return <p className="mt-2 text-fg-muted">Nothing has been logged yet (storage\logs is empty).</p>;
  }

  const levels = [...new Set(entries.map((e) => e.level))].sort();
  const needle = search.trim().toLowerCase();
  const matches = entries.filter(
    (e) =>
      (!level || e.level === level) &&
      (!needle || e.message.toLowerCase().includes(needle) || e.details.toLowerCase().includes(needle)),
  );

  return (
    <div className="mt-2 flex flex-col gap-3">
      <p className="text-fg-muted">
        <span className="font-mono text-xs">{file}</span>, {formatBytes(sizeBytes)}, the newest log file.
        {truncated && " Only its latest entries are shown."} Secrets Devluma recognises are hidden.
      </p>
      <div className="flex flex-wrap items-end gap-3">
        <label className="flex flex-col gap-1">
          Level
          <select
            value={level}
            onChange={(e) => setLevel(e.target.value)}
            className="rounded border border-border bg-surface px-2 py-1"
          >
            <option value="">All levels</option>
            {levels.map((l) => (
              <option key={l}>{l}</option>
            ))}
          </select>
        </label>
        <label className="flex flex-col gap-1">
          Search
          <input
            type="search"
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            className="rounded border border-border bg-surface px-2 py-1"
          />
        </label>
        <Button disabled={sizeBytes === 0} onClick={() => setClearing(true)}>
          Clear log
        </Button>
      </div>
      {matches.length === 0 ? (
        <p className="text-fg-muted">{entries.length === 0 ? "The log is empty." : "No entries match."}</p>
      ) : (
        <ul aria-label="Log entries" className="divide-y divide-border rounded-md border border-border">
          {matches.slice(0, shown).map((e, i) => (
            // Counted from the oldest, so new entries don't move an open one.
            <li key={`${e.time}-${matches.length - i}`} className="px-3 py-2">
              <p className="flex flex-wrap gap-x-3 text-xs">
                <span className={`font-semibold ${SEVERE.has(e.level) ? "text-danger" : "text-fg-muted"}`}>
                  {e.level}
                </span>
                <span className="text-fg-muted">{e.time}</span>
                <span className="text-fg-muted">{e.environment}</span>
              </p>
              <p className="break-words">{e.message}</p>
              {e.details && (
                <details>
                  <summary className="cursor-pointer text-xs text-fg-muted">Details</summary>
                  <pre className="max-h-72 overflow-auto font-mono text-xs whitespace-pre-wrap">
                    {e.details}
                  </pre>
                </details>
              )}
            </li>
          ))}
        </ul>
      )}
      {matches.length > shown && (
        <Button className="self-start" onClick={() => setShown(shown + PAGE)}>
          Show more ({matches.length - shown} left)
        </Button>
      )}
      {clearing && (
        <ConfirmChangeDialog
          open
          destructive
          onOpenChange={(o) => !o && setClearing(false)}
          title="Clear this log?"
          target={path}
          impact="Everything in this file is deleted, including entries not shown here. No copy is kept. Other log files don't change."
          confirmLabel="Clear log"
          onConfirm={async () => {
            await ipc.clearLaravelLog(project.id, file);
            refresh();
          }}
        />
      )}
    </div>
  );
}
