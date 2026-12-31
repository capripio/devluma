import { useState } from "react";
import { isActive, useOnOperationsSettled, useOperationOutcome, useOperations } from "../../app/operations";
import { Button } from "../../components/Button";
import { CopyButton } from "../../components/CopyButton";
import { ErrorPanel } from "../../components/ErrorPanel";
import { ipc } from "../../lib/ipc";
import { toAppError, type AppError } from "../../lib/ipc/errors";
import { useAsync } from "../../lib/useAsync";

const COMMAND = "php -d zend_extension=xdebug -d xdebug.mode=debug -d xdebug.start_with_request=yes";

/**
 * Xdebug for requests that ask for it (ADR 0032). Everything else keeps running without it,
 * at full speed. Shown once Xdebug is installed for this PHP version.
 */
export function PhpDebugging({ installationId }: { installationId: string }) {
  const status = useAsync(() => ipc.getPhpDebugging(installationId));
  const { operations } = useOperations();
  const [note, setNote] = useState<{ ok: boolean; message: string } | null>(null);
  const [error, setError] = useState<AppError | null>(null);
  const [starting, setStarting] = useState(false);
  const watch = useOperationOutcome((o) => {
    setNote(o);
    setStarting(false);
    status.refresh();
  });
  useOnOperationsSettled(
    (op) => op.operationType === "install_php_extension" || op.operationType === "remove_php_extension",
    status.refresh,
  );
  const running = operations.find((o) => o.operationType === "set_php_debugging" && isActive(o));

  if (status.status === "error") return <ErrorPanel error={status.error} onRetry={status.reload} />;
  if (status.status !== "success" || !status.data.available) return null;
  const s = status.data;

  const toggle = async () => {
    setError(null);
    setNote(null);
    setStarting(true);
    try {
      const { operationId } = await ipc.setPhpDebugging(installationId, !s.enabled);
      watch({
        operationId,
        pending: "",
        succeeded: s.enabled ? "Debugging is off." : "Debugging is on.",
        failed: "The change was undone:",
      });
    } catch (e) {
      setError(toAppError(e));
      setStarting(false);
    }
  };

  return (
    <section
      aria-labelledby="debug-heading"
      className="flex flex-col gap-3 rounded-md border border-border p-4 text-sm"
    >
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div>
          <h2 id="debug-heading" className="font-semibold">
            Debugging with Xdebug: {s.enabled ? "on" : "off"}
          </h2>
          <p className="max-w-prose text-pretty text-fg-muted">
            Only requests that ask for it are debugged; all others run at full speed.{" "}
            {s.sites.length > 0 ? `Applies to ${s.sites.join(", ")}.` : "No site uses this PHP version yet."}
          </p>
        </div>
        <Button
          variant={s.enabled ? "secondary" : "primary"}
          pending={starting || running !== undefined}
          disabled={starting || running !== undefined}
          onClick={() => void toggle()}
        >
          {s.enabled ? "Turn off" : "Turn on"}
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
      {error && <ErrorPanel error={error} />}
      {s.enabled && (
        <ol className="list-inside list-decimal space-y-1 text-pretty">
          <li>
            In your editor, listen for PHP debug connections on port{" "}
            <span className="font-mono">{s.editorPort}</span>.{" "}
            <span className="text-fg-muted">
              {s.editorListening ? "Something is listening there now." : "Nothing is listening there yet."}
            </span>
          </li>
          <li>
            Open a page with <span className="font-mono">?XDEBUG_TRIGGER=1</span> at the end of its address,
            or use an Xdebug browser extension.
          </li>
        </ol>
      )}
      {s.enabled && (
        <Button className="self-start" onClick={status.refresh}>
          Check the port again
        </Button>
      )}
      <div>
        <p className="text-fg-muted">
          For Artisan or tests, in a terminal opened from Devluma, start PHP like this:
        </p>
        <p className="flex items-center gap-1 font-mono text-xs break-all">
          {COMMAND}
          <CopyButton value={COMMAND} label="command" />
        </p>
      </div>
      <p className="text-xs text-fg-muted">
        People you share a site with can&apos;t start the debugger. Sites on FrankenPHP aren&apos;t covered:
        their PHP is built into the web server.
      </p>
    </section>
  );
}
