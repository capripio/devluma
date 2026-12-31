import { useState } from "react";
import { isActive, useOperationOutcome, useOperations } from "../../app/operations";
import { Button } from "../../components/Button";
import { ErrorPanel } from "../../components/ErrorPanel";
import { LoadingState } from "../../components/LoadingState";
import { formatBytes } from "../../lib/format";
import { ipc } from "../../lib/ipc";
import { toAppError, type AppError } from "../../lib/ipc/errors";
import { useAsync } from "../../lib/useAsync";
import type { PhpExtension } from "../../types/dto";

const OPERATIONS = ["install_php_extension", "remove_php_extension"];

/**
 * Extensions PHP's own Windows builds don't include (ADR 0031): installed into this PHP
 * version's folder and turned on in its php.ini.
 */
export function PhpExtensionPack({
  installationId,
  onChanged,
}: {
  installationId: string;
  onChanged: () => void;
}) {
  const list = useAsync(() => ipc.listPhpExtensions(installationId));
  const { operations } = useOperations();
  const [note, setNote] = useState<{ ok: boolean; message: string } | null>(null);
  const [error, setError] = useState<AppError | null>(null);
  const [acting, setActing] = useState<string | null>(null);
  const watch = useOperationOutcome((o) => {
    setNote(o);
    setActing(null);
    list.refresh();
    onChanged();
  });
  const running = operations.find((o) => OPERATIONS.includes(o.operationType) && isActive(o));
  const busy = acting !== null || running !== undefined;

  const run = async (e: PhpExtension, action: "install" | "remove") => {
    setError(null);
    setNote(null);
    setActing(e.id);
    try {
      const { operationId } =
        action === "install"
          ? await ipc.installPhpExtension(installationId, e.id)
          : await ipc.removePhpExtension(installationId, e.id);
      watch({
        operationId,
        pending: "",
        succeeded:
          action === "remove"
            ? `${e.displayName} was removed.`
            : e.onRequest
              ? `${e.displayName} is installed.`
              : `${e.displayName} is installed and on.`,
        failed: `${e.displayName} wasn't ${action === "install" ? "installed" : "removed"}:`,
      });
    } catch (err) {
      setError(toAppError(err));
      setActing(null);
    }
  };

  return (
    <section
      aria-labelledby="pack-heading"
      className="flex flex-col gap-3 rounded-md border border-border p-4 text-sm"
    >
      <div>
        <h2 id="pack-heading" className="font-semibold">
          Add extensions
        </h2>
        <p className="max-w-prose text-pretty text-fg-muted">
          These don&apos;t come with PHP for Windows. Installing one adds it to this PHP version only, turns
          it on and restarts PHP for your sites.
        </p>
      </div>
      {list.status === "pending" && <LoadingState label="Loading extensions…" shape="panel" rows={4} />}
      {list.status === "error" && <ErrorPanel error={list.error} onRetry={list.reload} />}
      {list.status === "success" && (
        <ul className="divide-y divide-border">
          {list.data.map((e) => (
            <li key={e.id} className="flex flex-wrap items-center gap-x-4 gap-y-2 py-2.5">
              <div className="min-w-56 flex-1">
                <p>
                  <span className="font-medium">{e.displayName}</span>{" "}
                  <span className="font-mono text-xs text-fg-muted">{e.installedVersion ?? e.version}</span>
                </p>
                <p className="text-xs text-pretty text-fg-muted">
                  {e.description} <State extension={e} />
                </p>
              </div>
              {acting === e.id && (
                <span role="status" className="text-xs text-fg-muted">
                  {running?.phase ?? "Starting"}…
                </span>
              )}
              <div className="flex gap-2">
                {e.sizeBytes !== null && (!e.installed || e.updateAvailable) && (
                  <Button
                    pending={acting === e.id}
                    disabled={busy}
                    aria-label={
                      e.updateAvailable
                        ? `Update ${e.displayName} to ${e.version}`
                        : `Install ${e.displayName}`
                    }
                    onClick={() => void run(e, "install")}
                  >
                    {e.updateAvailable ? `Update to ${e.version}` : `Install (${formatBytes(e.sizeBytes)})`}
                  </Button>
                )}
                {e.installedVersion !== null && (
                  <Button
                    disabled={busy}
                    aria-label={`Remove ${e.displayName}`}
                    onClick={() => void run(e, "remove")}
                  >
                    Remove
                  </Button>
                )}
              </div>
            </li>
          ))}
        </ul>
      )}
      {note && (
        <p role={note.ok ? "status" : "alert"} className={note.ok ? "text-success" : "text-danger"}>
          {note.message}
        </p>
      )}
      {error && <ErrorPanel error={error} />}
    </section>
  );
}

function State({ extension: e }: { extension: PhpExtension }) {
  if (e.enabled) return <span className="text-success">On.</span>;
  if (e.installed && e.onRequest)
    return (
      <span>
        Installed. Turn debugging on below; it isn't loaded for every request, because it slows PHP down.
      </span>
    );
  if (e.installed) return <span>Installed, but off. Turn it on under php.ini.</span>;
  if (e.sizeBytes === null) {
    return <span>There is no official build for this PHP version yet.</span>;
  }
  return null;
}
