import { RefreshCw } from "lucide-react";
import { useState } from "react";
import { isActive, useOnOperationsSettled, useOperationOutcome, useOperations } from "../../app/operations";
import { Button } from "../../components/Button";
import { ErrorPanel } from "../../components/ErrorPanel";
import { ipc } from "../../lib/ipc";
import { toAppError, type AppError } from "../../lib/ipc/errors";
import { useAsync } from "../../lib/useAsync";
import { changesVersions, UPDATES_OPERATION } from "./packages";

/** Installed versions with a replacement, and one button for all of them (ADR 0038). */
export function Updates({ onChecked }: { onChecked: () => void }) {
  const updates = useAsync(ipc.listUpdates);
  useOnOperationsSettled(
    (op) => changesVersions(op) || op.operationType === UPDATES_OPERATION,
    updates.refresh,
  );
  const { operations } = useOperations();
  const running = operations.some((o) => o.operationType === UPDATES_OPERATION && isActive(o));
  const [busy, setBusy] = useState<"check" | "install" | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  const [error, setError] = useState<AppError | null>(null);
  const watch = useOperationOutcome(({ message }) => setMessage(message));

  const run = (what: "check" | "install", work: () => Promise<void>) => {
    setBusy(what);
    setMessage(null);
    setError(null);
    work()
      .catch((e: unknown) => setError(toAppError(e)))
      .finally(() => setBusy(null));
  };
  const list = updates.status === "success" ? updates.data : [];
  const ready = list.filter((u) => !u.blocked).length;

  return (
    <section
      aria-labelledby="updates-heading"
      className="flex flex-col gap-3 rounded-md border border-border p-4 text-sm"
    >
      <div className="flex flex-wrap items-center gap-2">
        <h2 id="updates-heading" className="mr-auto font-semibold">
          {list.length === 0 ? "Updates" : `${list.length} update${list.length === 1 ? "" : "s"} available`}
        </h2>
        <Button
          pending={busy === "check"}
          disabled={busy !== null || running}
          onClick={() =>
            run("check", async () => {
              const r = await ipc.checkCatalogUpdate();
              setMessage(r.message);
              onChecked();
            })
          }
        >
          <RefreshCw aria-hidden className="size-4" />
          Check for updates
        </Button>
        {ready > 0 && (
          <Button
            variant="primary"
            pending={busy === "install" || running}
            disabled={busy !== null || running}
            onClick={() =>
              run("install", async () => {
                const { operationId } = await ipc.installUpdates();
                watch({
                  operationId,
                  pending: "Installing updates…",
                  succeeded: "All updates are installed.",
                  failed: "",
                });
              })
            }
          >
            Install all updates ({ready})
          </Button>
        )}
      </div>
      {updates.status === "error" && <ErrorPanel error={updates.error} onRetry={updates.reload} />}
      {updates.status === "success" && list.length === 0 && !message && (
        <p className="text-fg-muted">Everything you installed is the newest version in the package list.</p>
      )}
      {list.length > 0 && (
        <>
          <ul className="flex flex-col gap-1">
            {list.map((u) => (
              <li key={u.installationId}>
                {u.packageName}{" "}
                <span className="font-mono">
                  {u.from} → {u.to}
                </span>
                {u.blocked && <p className="text-warning">{u.blocked}</p>}
              </li>
            ))}
          </ul>
          {ready > 0 && (
            <p className="text-fg-muted">
              Projects, sites and services move to the new versions, services that run restart, and the old
              versions are removed. It stops if one update fails.
            </p>
          )}
        </>
      )}
      {message && <p role="status">{message}</p>}
      {error && <ErrorPanel error={error} />}
    </section>
  );
}
