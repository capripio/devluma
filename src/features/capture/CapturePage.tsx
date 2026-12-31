import { useEffect, useRef, useState } from "react";
import { isActive, useOperationOutcome, useOperations } from "../../app/operations";
import { Button } from "../../components/Button";
import { CopyButton } from "../../components/CopyButton";
import { ErrorPanel } from "../../components/ErrorPanel";
import { PageHeader } from "../../components/PageHeader";
import { ipc } from "../../lib/ipc";
import { toAppError, type AppError } from "../../lib/ipc/errors";
import type { CaptureEntry, CaptureStatus } from "../../types/dto";

const POLL_MS = 1000;
const RUNS_SHOWN = 30;
const KINDS = {
  dump: "Dumps",
  query: "Queries",
  log: "Log entries",
  view: "Views",
  job: "Jobs",
  request: "Responses",
} as const;
type Kind = keyof typeof KINDS;
const ALL_KINDS = Object.keys(KINDS) as Kind[];

/** Follows the captured entries: only new ones are fetched each time. */
function useCapture() {
  const [status, setStatus] = useState<Omit<CaptureStatus, "entries" | "goneUntil"> | null>(null);
  const [entries, setEntries] = useState<CaptureEntry[]>([]);
  const [error, setError] = useState<AppError | null>(null);
  const last = useRef(0);

  useEffect(() => {
    let stopped = false;
    let timer: number | undefined;
    const poll = async () => {
      if (!document.hidden || last.current === 0) {
        try {
          const s = await ipc.getCapture(last.current);
          if (stopped) return;
          last.current = Math.max(last.current, s.goneUntil, s.entries.at(-1)?.id ?? 0);
          setStatus({ on: s.on, phpVersions: s.phpVersions });
          setEntries((old) => {
            const kept = old.filter((e) => e.id > s.goneUntil);
            return s.entries.length === 0 && kept.length === old.length ? old : [...kept, ...s.entries];
          });
          setError(null);
        } catch (e) {
          if (stopped) return;
          setError(toAppError(e));
        }
      }
      if (!stopped) timer = window.setTimeout(() => void poll(), POLL_MS);
    };
    void poll();
    return () => {
      stopped = true;
      window.clearTimeout(timer);
    };
  }, []);

  return { status, entries, error, clearEntries: () => setEntries([]) };
}

interface RunGroup {
  id: string;
  label: string;
  kind: string;
  entries: CaptureEntry[];
}

/** Newest request, command or job first; what happened inside one stays in order. */
function groupByRun(entries: CaptureEntry[]): RunGroup[] {
  const groups = new Map<string, RunGroup>();
  for (const e of entries) {
    const g = groups.get(e.run.id);
    if (g) g.entries.push(e);
    else groups.set(e.run.id, { id: e.run.id, label: e.run.label, kind: e.run.kind, entries: [e] });
  }
  return [...groups.values()].reverse();
}

export function CapturePage() {
  const { status, entries, error, clearEntries } = useCapture();
  const { operations } = useOperations();
  const [kinds, setKinds] = useState<ReadonlySet<Kind>>(new Set(ALL_KINDS));
  const [search, setSearch] = useState("");
  const [latestOnly, setLatestOnly] = useState(false);
  const [note, setNote] = useState<{ ok: boolean; message: string } | null>(null);
  const [actionError, setActionError] = useState<AppError | null>(null);
  const [starting, setStarting] = useState(false);
  const watch = useOperationOutcome((o) => {
    setNote(o);
    setStarting(false);
  });
  const running = operations.find((o) => o.operationType === "set_capture" && isActive(o));
  const busy = starting || running !== undefined;
  const on = status?.on ?? false;

  const toggle = async () => {
    setActionError(null);
    setNote(null);
    setStarting(true);
    try {
      const { operationId } = await ipc.setCapture(!on);
      watch({
        operationId,
        pending: "",
        succeeded: on ? "Capture is off." : "Capture is on.",
        failed: "Capture couldn't be changed:",
      });
    } catch (e) {
      setActionError(toAppError(e));
      setStarting(false);
    }
  };
  const clear = () =>
    ipc.clearCapture().then(clearEntries, (e: unknown) => {
      setActionError(toAppError(e));
    });

  const needle = search.trim().toLowerCase();
  const matches = entries.filter(
    (e) =>
      kinds.has(e.kind) &&
      (!needle ||
        [e.text, e.details, e.title, e.file ?? "", e.run.label].some((t) =>
          t.toLowerCase().includes(needle),
        )),
  );
  const runs = groupByRun(matches);
  const shown = runs.slice(0, latestOnly ? 1 : RUNS_SHOWN);

  return (
    <>
      <PageHeader
        title="Dumps & Queries"
        description="What your PHP projects dump(), and Laravel's queries, log entries, views and jobs."
      />
      {error && <ErrorPanel error={error} />}
      {status && (
        <section
          aria-label="Capture"
          className="flex flex-col gap-3 rounded-md border border-border p-4 text-sm"
        >
          <div className="flex flex-wrap items-start justify-between gap-3">
            <div>
              <h2 className="font-semibold">Capture is {on ? "on" : "off"}</h2>
              <p className="max-w-prose text-pretty text-fg-muted">
                {on
                  ? `Covers PHP ${status.phpVersions.join(", ")}: sites, scheduled jobs and terminals opened from Devluma. Open a page to see it here.`
                  : "Turning it on restarts PHP for your sites. Your projects and php.ini don't change, and dumps still show in the page."}
              </p>
            </div>
            <Button
              variant={on ? "secondary" : "primary"}
              pending={busy}
              disabled={busy}
              onClick={() => void toggle()}
            >
              {on ? "Turn off" : "Turn on"}
            </Button>
          </div>
          {running?.phase && (
            <p role="status" className="text-xs text-fg-muted">
              {running.phase}…
            </p>
          )}
          {note && (
            <p role={note.ok ? "status" : "alert"} className={note.ok ? "text-success" : "text-danger"}>
              {note.message}
            </p>
          )}
          {actionError && <ErrorPanel error={actionError} />}
          <p className="text-xs text-pretty text-fg-muted">
            Entries can contain private data, such as query values. They&apos;re kept in memory only: at most
            the newest 5,000, until you clear them or close Devluma. Capture turns itself off when Devluma
            closes. Sites on FrankenPHP and PHP 8.0 aren&apos;t covered.
          </p>
        </section>
      )}

      {entries.length > 0 && (
        <>
          <div className="flex flex-wrap items-end gap-x-4 gap-y-2 text-sm">
            <fieldset className="flex flex-wrap gap-x-3 gap-y-1">
              <legend className="sr-only">Show</legend>
              {ALL_KINDS.map((k) => (
                <label key={k} className="flex items-center gap-1">
                  <input
                    type="checkbox"
                    checked={kinds.has(k)}
                    onChange={() => {
                      const next = new Set(kinds);
                      if (!next.delete(k)) next.add(k);
                      setKinds(next);
                    }}
                  />
                  {KINDS[k]}
                </label>
              ))}
            </fieldset>
            <label className="flex items-center gap-2">
              Search
              <input
                type="search"
                value={search}
                onChange={(e) => setSearch(e.target.value)}
                className="rounded border border-border bg-surface px-2 py-1"
              />
            </label>
            <label className="flex items-center gap-1">
              <input type="checkbox" checked={latestOnly} onChange={(e) => setLatestOnly(e.target.checked)} />
              Latest request only
            </label>
            <Button onClick={() => void clear()}>Clear</Button>
          </div>
          {shown.length === 0 && <p className="text-sm text-fg-muted">No entries match.</p>}
          {shown.map((r) => (
            <Run key={r.id} run={r} />
          ))}
          {!latestOnly && runs.length > shown.length && (
            <p className="text-sm text-fg-muted">
              {runs.length - shown.length} older requests and commands aren&apos;t shown. Search to find them.
            </p>
          )}
        </>
      )}
      {on && entries.length === 0 && (
        <p role="status" className="text-sm text-fg-muted">
          Waiting for a request or command…
        </p>
      )}
    </>
  );
}

function Run({ run }: { run: RunGroup }) {
  const queries = run.entries.filter((e) => e.kind === "query");
  const queryMs = queries.reduce((sum, e) => sum + (e.ms ?? 0), 0);
  const first = run.entries[0];
  return (
    <section aria-label={run.label} className="rounded-md border border-border text-sm">
      <h2 className="flex flex-wrap items-baseline justify-between gap-x-3 border-b border-border bg-surface-raised px-3 py-2">
        <span className="font-mono text-xs break-all">{run.label}</span>
        <span className="text-xs text-fg-muted">
          {first && new Date(first.at * 1000).toLocaleTimeString()}
          {queries.length > 0 &&
            ` · ${queries.length} ${queries.length === 1 ? "query" : "queries"}, ${queryMs.toFixed(1)} ms`}
        </span>
      </h2>
      <ol className="divide-y divide-border">
        {run.entries.map((e) => (
          <Entry key={e.id} entry={e} />
        ))}
      </ol>
    </section>
  );
}

const NAMES: Record<Kind, string> = {
  dump: "Dump",
  query: "Query",
  log: "Log",
  view: "View",
  job: "Job",
  request: "Response",
};

function Entry({ entry: e }: { entry: CaptureEntry }) {
  const place = e.file ? `${e.file}${e.line ? `:${e.line}` : ""}` : null;
  return (
    <li className="flex flex-col gap-1 px-3 py-2">
      <p className="flex flex-wrap items-center gap-x-3 text-xs text-fg-muted">
        <span className="font-semibold text-fg">{NAMES[e.kind]}</span>
        {e.title && <span>{e.title}</span>}
        {e.ms !== null && <span>{e.ms.toFixed(1)} ms</span>}
        {place && (
          <span className="flex items-center gap-1 font-mono break-all">
            {place}
            <CopyButton value={place} label="file and line" />
          </span>
        )}
      </p>
      {e.kind !== "request" && (
        <pre className="max-h-80 overflow-auto font-mono text-xs break-words whitespace-pre-wrap">
          {e.text}
        </pre>
      )}
      {e.details && (
        <details>
          <summary className="cursor-pointer text-xs text-fg-muted">
            {e.kind === "query" ? "Values" : "Details"}
          </summary>
          <pre className="max-h-60 overflow-auto font-mono text-xs whitespace-pre-wrap">{e.details}</pre>
        </details>
      )}
    </li>
  );
}
