import { GitBranch, Plus, Trash2 } from "lucide-react";
import { useEffect, useId, useState, type FormEvent } from "react";
import { Link, useNavigate } from "react-router";
import { isActive, useOnOperationsSettled, useOperations } from "../../app/operations";
import { Button } from "../../components/Button";
import { ConfirmChangeDialog } from "../../components/ConfirmChangeDialog";
import { ErrorPanel } from "../../components/ErrorPanel";
import { ipc } from "../../lib/ipc";
import { toAppError, type AppError } from "../../lib/ipc/errors";
import { useAsync } from "../../lib/useAsync";
import type {
  ProjectView,
  WorktreeDatabase,
  WorktreeOverview,
  WorktreePlan,
  WorktreeRemoval,
  WorktreeRequest,
  WorktreeView,
} from "../../types/dto";

const OPERATIONS = new Set(["setup_worktree", "remove_worktree"]);
const input = "rounded-md border border-border bg-surface px-2 py-1.5";

const DATABASES: { value: WorktreeDatabase; label: string }[] = [
  { value: "shared", label: "Use the project's database" },
  { value: "copy", label: "Copy it" },
  { value: "fresh", label: "New, empty database" },
];

/** Git worktrees of a project, each with its own folder and site (ADR 0037). */
export function Worktrees({ project: p, onChanged }: { project: ProjectView; onChanged: () => void }) {
  const overview = useAsync(() => ipc.listWorktrees(p.id));
  const [form, setForm] = useState<{ path: string | null } | null>(null);
  const [removing, setRemoving] = useState<{ id: string; name: string } | null>(null);
  const { operations } = useOperations();
  const data = overview.status === "success" ? overview.data : null;
  const owner = data?.parentId ?? p.id;
  useOnOperationsSettled(
    (op) => OPERATIONS.has(op.operationType) && op.targetId === owner,
    () => {
      overview.refresh();
      onChanged();
    },
  );
  const latest = operations
    .filter((op) => OPERATIONS.has(op.operationType) && op.targetId === owner)
    .sort((a, b) => b.startedAt.localeCompare(a.startedAt))[0];
  const busy = latest !== undefined && isActive(latest);

  if (overview.status === "error") return <ErrorPanel error={overview.error} onRetry={overview.reload} />;
  // Nothing to offer outside a git repository.
  if (!data || (data.gitInstalled && !data.repository && !data.parentId)) return null;

  return (
    <section aria-labelledby="worktrees-heading" className="flex max-w-3xl flex-col gap-3 text-sm">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h2 id="worktrees-heading" className="flex items-center gap-2 font-display text-base font-semibold">
          <GitBranch aria-hidden className="size-4" />
          Git worktrees
        </h2>
        {data.repository && !data.parentId && !data.problem && !form && (
          <Button onClick={() => setForm({ path: null })} disabled={busy}>
            <Plus aria-hidden className="size-4" />
            Add worktree
          </Button>
        )}
      </div>

      {!data.gitInstalled && (
        <p className="text-fg-muted">
          Install Git for Windows to work on several branches of this project at once.
        </p>
      )}
      {data.problem && <p className="text-danger">Git said: {data.problem}</p>}
      <div aria-live="polite">
        {latest && isActive(latest) && (
          <p role="status" className="text-fg-muted">
            {latest.operationType === "remove_worktree" ? "Removing the worktree" : "Setting up the worktree"}
            {latest.phase ? `: ${latest.phase}` : "…"}
          </p>
        )}
        {latest?.status === "failed" && latest.safeMessage && (
          <p className="whitespace-pre-line text-danger">{latest.safeMessage}</p>
        )}
      </div>

      {data.parentId ? (
        <div className="flex flex-wrap items-center justify-between gap-3">
          <p>
            This is a worktree of{" "}
            <Link to={`/projects/${data.parentId}`} className="text-accent hover:underline">
              {data.parentName}
            </Link>
            .
          </p>
          <Button onClick={() => setRemoving({ id: p.id, name: p.name })} disabled={busy}>
            <Trash2 aria-hidden className="size-4" />
            Remove worktree
          </Button>
        </div>
      ) : (
        data.repository && (
          <>
            <p className="text-fg-muted">
              A worktree is another branch in its own folder. Devluma gives it its own address, settings and
              packages, so you can open both branches side by side.
            </p>
            {form && (
              <WorktreeForm
                key={form.path ?? "new"}
                project={p}
                overview={data}
                path={form.path}
                onDone={() => setForm(null)}
              />
            )}
            <WorktreeList
              worktrees={data.worktrees}
              busy={busy}
              onSetUp={(path) => setForm({ path })}
              onRemove={setRemoving}
            />
          </>
        )
      )}
      {removing && (
        <RemoveDialog
          target={removing}
          leavePage={removing.id === p.id ? data.parentId : null}
          onClose={() => setRemoving(null)}
        />
      )}
    </section>
  );
}

function WorktreeList({
  worktrees,
  busy,
  onSetUp,
  onRemove,
}: {
  worktrees: WorktreeView[];
  busy: boolean;
  onSetUp: (path: string) => void;
  onRemove: (target: { id: string; name: string }) => void;
}) {
  if (worktrees.length === 0) return <p className="text-fg-muted">No worktrees yet.</p>;
  return (
    <ul
      aria-label="Worktrees"
      className="flex flex-col divide-y divide-border rounded-md border border-border"
    >
      {worktrees.map((w) => {
        const name = w.branch ?? "No branch";
        return (
          <li key={w.path} className="flex flex-wrap items-center justify-between gap-3 p-3">
            <div className="flex min-w-0 flex-col gap-0.5">
              {w.projectId ? (
                <Link to={`/projects/${w.projectId}`} className="font-medium text-accent hover:underline">
                  {name}
                </Link>
              ) : (
                <span className="font-medium">{name}</span>
              )}
              {w.url && <span className="font-mono text-xs break-all">{w.url}</span>}
              <span className="font-mono text-xs break-all text-fg-muted">{w.path}</span>
              {w.ownDatabase && (
                <span className="text-xs text-fg-muted">
                  Its own database: <span className="font-mono">{w.ownDatabase}</span>
                </span>
              )}
              {w.missing && <span className="text-xs text-warning">Its folder is missing.</span>}
            </div>
            {w.managed && w.projectId ? (
              <Button
                onClick={() => onRemove({ id: w.projectId!, name: w.projectName ?? name })}
                disabled={busy}
                aria-label={`Remove worktree ${name}`}
              >
                <Trash2 aria-hidden className="size-4" />
                Remove
              </Button>
            ) : (
              !w.projectId &&
              !w.missing && (
                <Button onClick={() => onSetUp(w.path)} disabled={busy} aria-label={`Set up ${name}`}>
                  Set up
                </Button>
              )
            )}
          </li>
        );
      })}
    </ul>
  );
}

function WorktreeForm({
  project,
  overview,
  path,
  onDone,
}: {
  project: ProjectView;
  overview: WorktreeOverview;
  path: string | null;
  onDone: () => void;
}) {
  const id = useId();
  const [createBranch, setCreateBranch] = useState(true);
  const [newBranch, setNewBranch] = useState("");
  const [existing, setExisting] = useState(overview.branches[0] ?? "");
  const [database, setDatabase] = useState<WorktreeDatabase>("shared");
  const [plan, setPlan] = useState<WorktreePlan | null>(null);
  const [error, setError] = useState<AppError | null>(null);
  const [starting, setStarting] = useState(false);
  const branch = createBranch ? newBranch : existing;
  const ready = path !== null || branch.trim() !== "";
  const projectId = project.id;

  // The plan follows the form; an answer to an older question is dropped.
  useEffect(() => {
    if (!ready) return;
    let current = true;
    const request: WorktreeRequest = { projectId, branch, createBranch, path, database };
    const timer = setTimeout(() => {
      ipc.previewWorktree(request).then(
        (next) => {
          if (!current) return;
          setPlan(next);
          setError(null);
        },
        (e: unknown) => {
          if (!current) return;
          setPlan(null);
          setError(toAppError(e));
        },
      );
    }, 250);
    return () => {
      current = false;
      clearTimeout(timer);
      setPlan(null);
    };
  }, [ready, projectId, branch, createBranch, path, database]);

  const submit = (e: FormEvent) => {
    e.preventDefault();
    if (!plan || plan.problems.length > 0) return;
    setStarting(true);
    ipc.setupWorktree({ projectId, branch, createBranch, path, database }).then(onDone, (e: unknown) => {
      setError(toAppError(e));
      setStarting(false);
    });
  };

  return (
    <form
      onSubmit={submit}
      aria-label={path ? "Set up worktree" : "Add worktree"}
      className="flex flex-col gap-3 rounded-md border border-border p-4"
    >
      {path ? (
        <p>
          Sets up <span className="font-mono break-all">{path}</span>, which was made outside Devluma. The
          folder stays where it is.
        </p>
      ) : (
        <>
          <fieldset className="flex flex-wrap gap-4">
            <legend className="mb-1 text-fg-muted">Branch</legend>
            <label className="flex items-center gap-2">
              <input
                type="radio"
                name={`${id}-kind`}
                checked={createBranch}
                onChange={() => setCreateBranch(true)}
              />
              New branch
            </label>
            <label className="flex items-center gap-2">
              <input
                type="radio"
                name={`${id}-kind`}
                checked={!createBranch}
                disabled={overview.branches.length === 0}
                onChange={() => setCreateBranch(false)}
              />
              Existing branch
            </label>
          </fieldset>
          {createBranch ? (
            <div className="flex flex-col items-start gap-1">
              <label className="flex flex-col items-start gap-1">
                <span className="text-fg-muted">Name</span>
                <input
                  value={newBranch}
                  onChange={(e) => setNewBranch(e.target.value)}
                  placeholder="feature/login"
                  spellCheck={false}
                  aria-describedby={`${id}-hint`}
                  className={`${input} w-72 font-mono`}
                />
              </label>
              <span id={`${id}-hint`} className="text-xs text-fg-muted">
                Starts from the project&apos;s current commit. Uncommitted changes stay in the project.
              </span>
            </div>
          ) : (
            <label className="flex flex-col items-start gap-1">
              <span className="text-fg-muted">Name</span>
              <select
                value={existing}
                onChange={(e) => setExisting(e.target.value)}
                className={`${input} max-w-full font-mono`}
              >
                {overview.branches.map((b) => (
                  <option key={b}>{b}</option>
                ))}
              </select>
            </label>
          )}
        </>
      )}

      {(plan?.database || database !== "shared") && (
        <div className="flex flex-col items-start gap-1">
          <label className="flex flex-col items-start gap-1">
            <span className="text-fg-muted">Database{plan?.database ? ` (${plan.database})` : ""}</span>
            <select
              value={database}
              onChange={(e) => setDatabase(e.target.value as WorktreeDatabase)}
              aria-describedby={`${id}-db`}
              className={input}
            >
              {DATABASES.map((d) => (
                <option key={d.value} value={d.value}>
                  {d.label}
                </option>
              ))}
            </select>
          </label>
          <span id={`${id}-db`} className="text-xs text-fg-muted">
            {database === "shared"
              ? "Changes to the data show in both. Migrations aren't run."
              : plan?.newDatabase
                ? `Named ${plan.newDatabase}. Removed with the worktree, after a backup.`
                : "Removed with the worktree."}
          </span>
        </div>
      )}

      {error && <ErrorPanel error={error} />}
      {plan && (
        <div
          role="region"
          aria-label="Worktree plan"
          className="flex flex-col gap-2 rounded-md bg-surface-raised p-3"
        >
          <p>
            Folder: <span className="font-mono break-all">{plan.folder}</span>
          </p>
          <ol className="flex list-decimal flex-col gap-0.5 pl-5">
            {plan.steps.map((s) => (
              <li key={s}>{s}</li>
            ))}
          </ol>
          {plan.notes.map((n) => (
            <p key={n} className="text-fg-muted">
              {n}
            </p>
          ))}
          {plan.problems.map((n) => (
            <p key={n} className="text-danger">
              {n}
            </p>
          ))}
        </div>
      )}
      <div className="flex gap-2">
        <Button type="submit" variant="primary" disabled={!plan || plan.problems.length > 0 || starting}>
          {path ? "Set up worktree" : "Add worktree"}
        </Button>
        <Button type="button" onClick={onDone}>
          Cancel
        </Button>
      </div>
    </form>
  );
}

function RemoveDialog({
  target,
  leavePage,
  onClose,
}: {
  target: { id: string; name: string };
  /** Open this project afterwards, when the page shows the removed one. */
  leavePage: string | null;
  onClose: () => void;
}) {
  const navigate = useNavigate();
  const plan = useAsync(() => ipc.previewWorktreeRemoval(target.id));
  const [discard, setDiscard] = useState(false);
  const p: WorktreeRemoval | null = plan.status === "success" ? plan.data : null;
  return (
    <ConfirmChangeDialog
      open
      destructive
      onOpenChange={(open) => !open && onClose()}
      title={`Remove ${target.name}?`}
      target={p?.folder ?? target.name}
      impact={
        plan.status === "error" ? (
          plan.error.message
        ) : !p ? (
          "Checking the folder…"
        ) : (
          <span className="flex flex-col gap-2">
            <span>
              Deletes this folder and the worktree&apos;s site.{" "}
              {p.branch ? (
                <>
                  The branch <span className="font-mono">{p.branch}</span> and its commits stay.
                </>
              ) : (
                "No branch is checked out here, so commits made in it can be lost."
              )}
            </span>
            {p.changes !== 0 && (
              <span className="text-danger">
                {p.changes === null
                  ? "Devluma couldn't check it for uncommitted changes."
                  : p.changes === 1
                    ? "1 file has changes that aren't committed."
                    : `${p.changes} files have changes that aren't committed.`}
              </span>
            )}
            {p.needsConfirmation && (
              <label className="flex items-center gap-2">
                <input type="checkbox" checked={discard} onChange={(e) => setDiscard(e.target.checked)} />
                Delete them too
              </label>
            )}
          </span>
        )
      }
      backup={p?.database ? `The database ${p.database} is backed up, then deleted.` : undefined}
      confirmLabel="Remove worktree"
      confirmDisabled={!p || (p.needsConfirmation && !discard)}
      onConfirm={async () => {
        await ipc.removeWorktree(target.id, discard);
        if (leavePage) navigate(`/projects/${leavePage}`);
      }}
    />
  );
}
