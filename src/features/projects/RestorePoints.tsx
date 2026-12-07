import { History, Plus, RotateCcw, Trash2 } from "lucide-react";
import { useEffect, useState, type FormEvent } from "react";
import { isActive, useOnOperationsSettled, useOperations } from "../../app/operations";
import { Button } from "../../components/Button";
import { ConfirmChangeDialog } from "../../components/ConfirmChangeDialog";
import { ErrorPanel } from "../../components/ErrorPanel";
import { LoadingState } from "../../components/LoadingState";
import { ipc } from "../../lib/ipc";
import { formatBytes } from "../../lib/format";
import { toAppError, type AppError } from "../../lib/ipc/errors";
import { useAsync } from "../../lib/useAsync";
import type { ProjectView, RestorePoint, RestorePointPreview } from "../../types/dto";

/** Operations that change a project's restore points (ADR 0022). */
const RESTORE_POINT_OPERATIONS = new Set([
  "create_restore_point",
  "restore_restore_point",
  "delete_restore_point",
]);

const ACTIVITY: Record<string, string> = {
  create_restore_point: "Making a restore point",
  restore_restore_point: "Restoring",
};

const input = "rounded-md border border-border bg-surface px-2 py-1.5";

/** Database key for the form: `<service id>/<database>`. */
const dbKey = (serviceId: string, database: string) => `${serviceId}/${database}`;

function databasesLabel(point: RestorePoint): string {
  if (point.databases.length === 0) return "Files only";
  const names = point.databases.map((d) => `${d.databaseName} (${d.serviceName})`).join(", ");
  return `Files and ${point.databases.length === 1 ? "database" : "databases"} ${names}`;
}

/**
 * Restore points for one project: a copy of its folder plus the databases chosen with it,
 * restored together (ADR 0022).
 */
export function RestorePoints({ project: p }: { project: ProjectView }) {
  const points = useAsync(() => ipc.listRestorePoints(p.id));
  const [creating, setCreating] = useState(false);
  const [restoring, setRestoring] = useState<RestorePoint | null>(null);
  const [deleting, setDeleting] = useState<RestorePoint | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const { operations } = useOperations();
  useOnOperationsSettled(
    (op) => RESTORE_POINT_OPERATIONS.has(op.operationType) && op.targetId === p.id,
    points.refresh,
  );
  // The latest restore point operation for this project: running, or how it ended.
  const latest = operations
    .filter((op) => RESTORE_POINT_OPERATIONS.has(op.operationType) && op.targetId === p.id)
    .sort((a, b) => b.startedAt.localeCompare(a.startedAt))[0];
  const busy = latest !== undefined && isActive(latest);

  return (
    <section aria-labelledby="restore-points-heading" className="flex max-w-3xl flex-col gap-3 text-sm">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h2
          id="restore-points-heading"
          className="flex items-center gap-2 font-display text-base font-semibold"
        >
          <History aria-hidden className="size-4" />
          Restore points
        </h2>
        {!creating && (
          <Button onClick={() => setCreating(true)} disabled={busy}>
            <Plus aria-hidden className="size-4" />
            Create restore point
          </Button>
        )}
      </div>
      <p className="text-fg-muted">
        A restore point saves this project&apos;s folder and the databases you choose, so you can go back to
        exactly that state later.
      </p>

      {creating && (
        <CreateRestorePointForm
          project={p}
          onDone={(started) => {
            setCreating(false);
            if (started) setNote(null);
          }}
        />
      )}

      <div aria-live="polite" className="flex flex-col gap-1">
        {latest && isActive(latest) && (
          <p role="status" className="text-fg-muted">
            {ACTIVITY[latest.operationType] ?? "Working"}
            {latest.phase ? `: ${latest.phase}` : "…"}
            {latest.current !== undefined && latest.total !== undefined
              ? ` (${latest.current} of ${latest.total} files)`
              : ""}
          </p>
        )}
        {latest?.status === "failed" && latest.safeMessage && (
          <p className="text-danger">{latest.safeMessage}</p>
        )}
        {latest?.status === "succeeded" && latest.operationType === "restore_restore_point" && (
          <p className="text-fg-muted">
            Restored. The folder as it was before is kept next to the project folder (
            <span className="font-mono">{p.rootPath}.before-restore-…</span>).
          </p>
        )}
        {note && <p className="text-fg-muted">{note}</p>}
      </div>

      {points.status === "pending" && <LoadingState label="Loading restore points…" shape="inline" />}
      {points.status === "error" && <ErrorPanel error={points.error} onRetry={points.reload} />}
      {points.status === "success" &&
        (points.data.length === 0 ? (
          <p className="text-fg-muted">No restore points yet.</p>
        ) : (
          <ul
            aria-label={`Restore points of ${p.name}`}
            className="flex flex-col divide-y divide-border rounded-md border border-border"
          >
            {points.data.map((rp) => (
              <li key={rp.id} className="flex flex-wrap items-center justify-between gap-3 p-3">
                <div className="flex min-w-0 flex-col gap-0.5">
                  <span className="font-medium">{rp.name}</span>
                  <span className="text-xs text-fg-muted">
                    {new Date(rp.createdAt).toLocaleString()} · {formatBytes(rp.sizeBytes)} ·{" "}
                    {databasesLabel(rp)}
                    {rp.skippedDependencies && " · without node_modules and vendor"}
                  </span>
                  {!rp.filesPresent && (
                    <span className="text-xs text-warning">Its files are missing ({rp.path}).</span>
                  )}
                </div>
                <div className="flex gap-2">
                  <Button
                    onClick={() => setRestoring(rp)}
                    disabled={busy || !rp.filesPresent}
                    aria-label={`Restore ${rp.name}`}
                  >
                    <RotateCcw aria-hidden className="size-4" />
                    Restore
                  </Button>
                  <Button onClick={() => setDeleting(rp)} disabled={busy} aria-label={`Delete ${rp.name}`}>
                    <Trash2 aria-hidden className="size-4" />
                    Delete
                  </Button>
                </div>
              </li>
            ))}
          </ul>
        ))}

      {restoring && <RestoreRestorePointDialog point={restoring} onClose={() => setRestoring(null)} />}
      {deleting && (
        <ConfirmChangeDialog
          open
          destructive
          onOpenChange={(o) => !o && setDeleting(null)}
          title={`Delete the restore point "${deleting.name}"?`}
          target={deleting.path}
          impact={`Its copy of the project folder${
            deleting.databases.length > 0 ? " and its database backups are" : " is"
          } deleted. The project itself and its databases don't change.`}
          confirmLabel="Delete restore point"
          onConfirm={async () => {
            await ipc.deleteRestorePoint(deleting.id);
            setNote(`Deleted the restore point "${deleting.name}".`);
            points.refresh();
          }}
        />
      )}
    </section>
  );
}

function CreateRestorePointForm({
  project: p,
  onDone,
}: {
  project: ProjectView;
  onDone: (started: boolean) => void;
}) {
  const options = useAsync(() => ipc.listRestorePointDatabases(p.id));
  const [name, setName] = useState("");
  const [skipDependencies, setSkipDependencies] = useState(true);
  const [chosen, setChosen] = useState<Set<string>>(new Set());
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<AppError | null>(null);

  const toggle = (key: string, on: boolean) => {
    const next = new Set(chosen);
    if (on) next.add(key);
    else next.delete(key);
    setChosen(next);
  };

  const submit = (e: FormEvent) => {
    e.preventDefault();
    if (options.status !== "success") return;
    setBusy(true);
    setError(null);
    const databases = options.data.flatMap((o) =>
      o.databases
        .filter((d) => chosen.has(dbKey(o.serviceId, d)))
        .map((database) => ({ serviceId: o.serviceId, database })),
    );
    ipc.createRestorePoint({ projectId: p.id, name, databases, skipDependencies }).then(
      () => onDone(true),
      (err: unknown) => {
        setError(toAppError(err));
        setBusy(false);
      },
    );
  };

  return (
    <form
      onSubmit={submit}
      aria-label="Create restore point"
      className="flex flex-col gap-4 rounded-md border border-border p-4"
    >
      <label className="flex flex-col gap-1">
        <span className="text-fg-muted">Name (optional)</span>
        <input
          value={name}
          maxLength={80}
          placeholder="Before upgrading Laravel"
          onChange={(e) => setName(e.target.value)}
          className={`${input} max-w-md`}
        />
      </label>

      <fieldset className="flex flex-col gap-2">
        <legend className="text-fg-muted">Databases to include</legend>
        {options.status === "pending" && <LoadingState label="Loading databases…" shape="inline" />}
        {options.status === "error" && <ErrorPanel error={options.error} onRetry={options.reload} />}
        {options.status === "success" && options.data.length === 0 && (
          <p className="text-fg-muted">No database servers yet; only the project folder is saved.</p>
        )}
        {options.status === "success" &&
          options.data.map((o) => (
            <div key={o.serviceId} role="group" aria-label={o.serviceName} className="flex flex-col gap-1">
              <span className="font-medium">
                {o.serviceName}
                {o.usedByProject && (
                  <span className="font-normal text-fg-muted"> (used by this project)</span>
                )}
              </span>
              {o.unavailable && <span className="text-fg-muted">{o.unavailable}</span>}
              {!o.unavailable && o.databases.length === 0 && (
                <span className="text-fg-muted">No databases on this server.</span>
              )}
              <div className="flex flex-wrap gap-x-4 gap-y-1">
                {o.databases.map((d) => (
                  <label key={d} className="flex items-center gap-2 font-mono">
                    <input
                      type="checkbox"
                      checked={chosen.has(dbKey(o.serviceId, d))}
                      onChange={(e) => toggle(dbKey(o.serviceId, d), e.target.checked)}
                      className="accent-accent"
                    />
                    {d}
                  </label>
                ))}
              </div>
            </div>
          ))}
      </fieldset>

      <label className="flex items-start gap-2">
        <input
          type="checkbox"
          checked={skipDependencies}
          onChange={(e) => setSkipDependencies(e.target.checked)}
          className="mt-0.5 accent-accent"
        />
        <span>
          Leave out node_modules and vendor
          <span className="block text-fg-muted">
            Smaller and faster. Restoring keeps the current ones; run composer install or npm install
            afterwards if your lock files changed.
          </span>
        </span>
      </label>

      <p className="text-fg-muted">
        The project folder <span className="font-mono">{p.rootPath}</span> is copied into Devluma&apos;s
        backups folder.
      </p>
      <div className="flex flex-wrap gap-2">
        <Button type="submit" variant="primary" disabled={busy || options.status !== "success"}>
          {busy ? "Starting…" : "Create restore point"}
        </Button>
        <Button type="button" onClick={() => onDone(false)} disabled={busy}>
          Cancel
        </Button>
      </div>
      {error && <ErrorPanel error={error} />}
    </form>
  );
}

function RestoreRestorePointDialog({ point, onClose }: { point: RestorePoint; onClose: () => void }) {
  const [preview, setPreview] = useState<{ plan?: RestorePointPreview; error?: AppError } | null>(null);
  const [confirmed, setConfirmed] = useState(false);
  useEffect(() => {
    let live = true;
    ipc.previewRestorePoint(point.id).then(
      (plan) => {
        if (live) setPreview({ plan });
      },
      (e: unknown) => {
        if (live) setPreview({ error: toAppError(e) });
      },
    );
    return () => {
      live = false;
    };
  }, [point.id]);
  const plan = preview?.plan;

  return (
    <ConfirmChangeDialog
      open
      destructive
      onOpenChange={(o) => !o && onClose()}
      title={`Restore "${point.name}"?`}
      target={plan?.projectFolder ?? point.path}
      impact={
        <div className="flex flex-col gap-3">
          {!preview && <p role="status">Checking what this restore would change…</p>}
          {preview?.error && <ErrorPanel error={preview.error} />}
          {plan && (
            <ol aria-label="Restore steps" className="list-inside list-decimal space-y-1">
              {plan.effects.map((e) => (
                <li key={e}>{e}</li>
              ))}
            </ol>
          )}
          {plan?.blocked && <p className="text-warning">{plan.blocked}</p>}
          {plan && !plan.blocked && (
            <label className="flex items-start gap-2 font-medium">
              <input type="checkbox" checked={confirmed} onChange={(e) => setConfirmed(e.target.checked)} />I
              understand the project folder and the databases above go back to this restore point.
            </label>
          )}
        </div>
      }
      rollback="The current folder is kept next to the project folder, and each database is backed up automatically before it's replaced."
      confirmLabel="Restore"
      confirmDisabled={!plan || plan.blocked !== null || !confirmed}
      onConfirm={async () => {
        await ipc.restoreRestorePoint(point.id, true);
      }}
    />
  );
}
