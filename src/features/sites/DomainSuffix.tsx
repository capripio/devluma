import { Pencil } from "lucide-react";
import { useEffect, useId, useState, type FormEvent } from "react";
import { Button } from "../../components/Button";
import { ErrorPanel } from "../../components/ErrorPanel";
import { LoadingState } from "../../components/LoadingState";
import { ipc } from "../../lib/ipc";
import { toAppError, type AppError } from "../../lib/ipc/errors";
import { useAsync } from "../../lib/useAsync";
import type { PreferencesView, SuffixChangePlan } from "../../types/dto";

const input = "rounded-md border border-border bg-surface px-2 py-1.5";

type RenamePreview =
  | { status: "idle" }
  | { status: "pending" }
  | { status: "error"; error: AppError }
  | { status: "ready"; plan: SuffixChangePlan };

/** What changing the suffix from `saved` to `typed` does to existing sites (debounced). */
function useRenamePreview(saved: string, typed: string): RenamePreview {
  // The result for one saved → typed pair; anything else is still pending.
  const [result, setResult] = useState<{ key: string; preview: RenamePreview } | null>(null);
  const changed = typed !== "" && typed !== saved;
  const key = `${saved}\n${typed}`;
  useEffect(() => {
    if (!changed) return;
    let live = true;
    const timer = setTimeout(() => {
      ipc.previewDomainSuffixChange(saved, typed).then(
        (plan) => {
          if (live) setResult({ key, preview: { status: "ready", plan } });
        },
        (err: unknown) => {
          if (live) setResult({ key, preview: { status: "error", error: toAppError(err) } });
        },
      );
    }, 300);
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [saved, typed, changed, key]);
  if (!changed) return { status: "idle" };
  return result?.key === key ? result.preview : { status: "pending" };
}

export type DomainSuffixState = ReturnType<typeof useDomainSuffix>;

/**
 * The domain suffix being edited, with the preview of which existing sites it renames.
 * `renameSites` (when set) starts the rename; call it after the suffix is saved.
 */
export function useDomainSuffix(view: PreferencesView) {
  const saved = view.preferences.domainSuffix;
  const [suffix, setSuffix] = useState(saved);
  const [rename, setRename] = useState(true);
  // What the backend will store (it also converts international names to IDNA).
  const typed = suffix
    .trim()
    .replace(/^\.+|\.+$/g, "")
    .toLowerCase();
  const preview = useRenamePreview(saved, typed);
  const plan = rename && preview.status === "ready" && preview.plan.renames.length > 0 ? preview.plan : null;
  const renameSites = plan
    ? async () => {
        await ipc.changeDomainSuffix({
          from: plan.from,
          to: plan.to,
          expectedHostsSha256: plan.hosts?.sha256Before,
        });
        const n = plan.renames.length;
        return `Saved. Renaming ${n} ${n === 1 ? "site" : "sites"} to .${plan.to}; follow it in Operations.`;
      }
    : undefined;
  return {
    suffix,
    setSuffix,
    typed,
    saved,
    rename,
    setRename,
    preview,
    /** Saving must wait until the sites under the old suffix are known. */
    checking: preview.status === "pending",
    renameSites,
  };
}

function RenameSitesPanel({ state }: { state: DomainSuffixState }) {
  const { preview, rename, setRename } = state;
  if (preview.status === "idle") return null;
  if (preview.status === "pending") return <LoadingState label="Checking existing sites…" shape="inline" />;
  // An invalid suffix: saving shows the backend's message.
  if (preview.status === "error") return null;
  const { plan } = preview;
  if (plan.renames.length === 0 && plan.skipped.length === 0) {
    return <p className="text-fg-muted">No existing site uses .{plan.from}.</p>;
  }
  return (
    <div className="mt-2 flex flex-col gap-2 rounded-md border border-border p-3">
      {plan.renames.length > 0 && (
        <>
          <label className="flex items-center gap-2">
            <input
              type="checkbox"
              checked={rename}
              onChange={(e) => setRename(e.target.checked)}
              className="accent-accent"
            />
            Rename existing sites from .{plan.from} to .{plan.to}
          </label>
          <ul aria-label="Sites to rename" className="flex flex-col gap-0.5 font-mono">
            {plan.renames.map((r) => (
              <li key={r.siteId}>
                {r.from} → {r.to}
                {r.projectName && <span className="font-sans text-fg-muted"> ({r.projectName})</span>}
              </li>
            ))}
          </ul>
          {rename ? (
            <p className="text-fg-muted">
              Each site&apos;s configuration is rewritten and checked, and its web server reloaded; a site
              that fails keeps its old domain.
              {plan.renames.some((r) => r.https) && " HTTPS sites get a certificate for their new name."}
              {plan.hosts &&
                (plan.hosts.needsElevation
                  ? " The hosts file is updated once for all of them (Windows asks for administrator approval)."
                  : " The hosts file is updated once for all of them.")}{" "}
              If you're sharing one of these sites, stop and share it again afterwards.
            </p>
          ) : (
            <p className="text-fg-muted">Existing sites keep their domain; only new sites use .{plan.to}.</p>
          )}
        </>
      )}
      {plan.skipped.length > 0 && (
        <div className="flex flex-col gap-1">
          <p className="text-warning">These sites can&apos;t be renamed and keep their domain:</p>
          <ul aria-label="Sites that keep their domain" className="flex flex-col gap-0.5">
            {plan.skipped.map((r) => (
              <li key={r.siteId}>
                <span className="font-mono">{r.from}</span>: <span className="text-fg-muted">{r.reason}</span>
              </li>
            ))}
          </ul>
        </div>
      )}
      {plan.kept.length > 0 && (
        <p className="text-fg-muted">
          Sites with other domains keep them: <span className="font-mono">{plan.kept.join(", ")}</span>.
        </p>
      )}
    </div>
  );
}

/** The suffix field with suggestions, advice for the saved suffix, and the rename preview. */
export function DomainSuffixField({
  state,
  view,
  onEdit,
}: {
  state: DomainSuffixState;
  view: PreferencesView;
  /** Called on every change (e.g. to clear a "Saved." message). */
  onEdit?: () => void;
}) {
  const id = useId();
  const set = (v: string) => {
    state.setSuffix(v);
    onEdit?.();
  };
  return (
    <div className="flex flex-col gap-1">
      <label htmlFor={`${id}-suffix`} className="text-fg-muted">
        Domain suffix for sites
      </label>
      <div className="flex items-center gap-1">
        <span aria-hidden="true" className="font-mono text-fg-muted">
          .
        </span>
        <input
          id={`${id}-suffix`}
          type="text"
          required
          spellCheck={false}
          autoComplete="off"
          list={`${id}-suggestions`}
          placeholder="test"
          value={state.suffix}
          onChange={(e) => set(e.target.value)}
          className={`${input} w-48 font-mono`}
        />
        <datalist id={`${id}-suggestions`}>
          {view.suggestedSuffixes.map((s) => (
            <option key={s} value={s} />
          ))}
        </datalist>
      </div>
      <div className="flex flex-wrap items-center gap-2 text-fg-muted">
        <span>Suggestions:</span>
        {view.suggestedSuffixes.map((s) => (
          <button
            key={s}
            type="button"
            onClick={() => set(s)}
            className="rounded border border-border px-1.5 font-mono hover:bg-surface-sunken"
          >
            .{s}
          </button>
        ))}
      </div>
      <p className="text-fg-muted">
        New sites are suggested as <span className="font-mono">my-app.{state.typed || "test"}</span>. When you
        change it, existing sites under the old suffix are renamed too. HTTPS certificates are available for
        suffixes ending in .test, .localhost, .internal, .example, .invalid or .local.
      </p>
      {state.typed === state.saved ? (
        view.suffixAdvice.warnings.map((w) => (
          <p key={w} className="text-warning">
            {w}
          </p>
        ))
      ) : (
        <p className="text-fg-muted">Save to check this suffix.</p>
      )}
      <RenameSitesPanel state={state} />
    </div>
  );
}

/** Sites & Domains page: the current suffix, with "Change" opening the same editor as Settings. */
export function DomainSuffixBar() {
  const prefs = useAsync(ipc.getPreferences);
  const [editing, setEditing] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  if (prefs.status === "pending") return <LoadingState label="Loading the domain suffix…" shape="inline" />;
  if (prefs.status === "error") return <ErrorPanel error={prefs.error} onRetry={prefs.reload} />;
  const view = prefs.data;
  return (
    <section aria-label="Domain suffix" className="flex flex-col gap-2 text-sm">
      {!editing ? (
        <div className="flex flex-wrap items-center gap-3">
          <span>
            <span className="text-fg-muted">Domain suffix:</span>{" "}
            <span className="font-mono font-medium">.{view.preferences.domainSuffix}</span>
          </span>
          <Button
            onClick={() => {
              setMessage(null);
              setEditing(true);
            }}
            aria-label="Change domain suffix"
          >
            <Pencil aria-hidden className="size-4" />
            Change
          </Button>
          {message && (
            <p role="status" className="text-fg-muted">
              {message}
            </p>
          )}
        </div>
      ) : (
        <DomainSuffixForm
          view={view}
          onCancel={() => setEditing(false)}
          onSaved={(m) => {
            setEditing(false);
            setMessage(m);
            prefs.refresh();
          }}
        />
      )}
    </section>
  );
}

function DomainSuffixForm({
  view,
  onCancel,
  onSaved,
}: {
  view: PreferencesView;
  onCancel: () => void;
  onSaved: (message: string) => void;
}) {
  const state = useDomainSuffix(view);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<AppError | null>(null);
  const submit = (e: FormEvent) => {
    e.preventDefault();
    setBusy(true);
    setError(null);
    ipc
      .getPreferences()
      .then((latest) => ipc.setPreferences({ ...latest.preferences, domainSuffix: state.suffix }))
      .then(async () => onSaved((await state.renameSites?.()) ?? "Saved."))
      .catch((err: unknown) => {
        setError(toAppError(err));
        setBusy(false);
      });
  };
  return (
    <form
      onSubmit={submit}
      aria-label="Change domain suffix"
      className="flex flex-col gap-3 rounded-md border border-border p-4"
    >
      <DomainSuffixField state={state} view={view} />
      <div className="flex gap-2">
        <Button type="submit" variant="primary" disabled={busy || state.checking}>
          {busy ? "Saving…" : "Save"}
        </Button>
        <Button type="button" onClick={onCancel} disabled={busy}>
          Cancel
        </Button>
      </div>
      {error && <ErrorPanel error={error} />}
    </form>
  );
}
