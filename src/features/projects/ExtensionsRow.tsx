import { useState } from "react";
import { isActive, useOnOperationsSettled, useOperationOutcome, useOperations } from "../../app/operations";
import { Button } from "../../components/Button";
import { ipc } from "../../lib/ipc";
import { toAppError } from "../../lib/ipc/errors";
import { useAsync } from "../../lib/useAsync";
import type { ExtensionRequirement, ProjectView } from "../../types/dto";

const WORKING = new Set(["install_php_extension", "remove_php_extension", "enable_php_extension"]);
const CHANGES = new Set([
  ...WORKING,
  "edit_config",
  "change_version",
  "switch_runtime",
  "composer_install",
  "composer_update",
]);

/** PHP extensions the project needs that its PHP doesn't load, with what needs them (ADR 0031). */
export function ExtensionsRow({ project }: { project: ProjectView }) {
  const status = useAsync(() => ipc.getProjectExtensions(project.id));
  useOnOperationsSettled((op) => CHANGES.has(op.operationType), status.refresh);
  const { operations } = useOperations();
  const [note, setNote] = useState<{ ok: boolean; message: string } | null>(null);
  const [starting, setStarting] = useState(false);
  const watch = useOperationOutcome((o) => {
    setNote(o);
    setStarting(false);
  });

  if (status.status === "error") {
    return (
      <>
        <dt className="text-fg-muted">PHP extensions</dt>
        <dd className="text-fg-muted">{status.error.message}</dd>
      </>
    );
  }
  if (status.status !== "success" || status.data.requirements.length === 0) return null;
  const { phpVersion, phpInstallationId, requirements } = status.data;
  const missing = requirements.filter((r) => r.state !== "loaded");
  const busy = starting || operations.some((o) => WORKING.has(o.operationType) && isActive(o));

  const fix = async (r: ExtensionRequirement) => {
    if (!phpInstallationId) return;
    setStarting(true);
    setNote(null);
    try {
      const { operationId } =
        r.state === "off"
          ? await ipc.enablePhpExtension(phpInstallationId, r.extension)
          : await ipc.installPhpExtension(phpInstallationId, r.extension);
      watch({
        operationId,
        pending: "",
        succeeded: `${r.extension} is on in PHP ${phpVersion}.`,
        failed: `${r.extension} couldn't be turned on:`,
      });
    } catch (e) {
      setNote({ ok: false, message: toAppError(e).message });
      setStarting(false);
    }
  };

  return (
    <>
      <dt className="text-fg-muted">PHP extensions</dt>
      <dd className="flex flex-col items-start gap-2">
        {missing.length === 0 ? (
          <span>
            {requirements.length === 1 ? "The one" : `All ${requirements.length}`} this project needs{" "}
            {requirements.length === 1 ? "is" : "are"} on in PHP {phpVersion}.
          </span>
        ) : (
          <>
            <span className="text-warning">
              PHP {phpVersion} is missing {missing.length} of the {requirements.length} this project needs:
            </span>
            <ul className="flex w-full flex-col gap-2">
              {missing.map((r) => (
                <li key={r.extension} className="flex flex-wrap items-center gap-x-3 gap-y-1">
                  <span className="font-mono text-xs">{r.extension}</span>
                  <span className="text-xs text-fg-muted">needed by {neededBy(r.neededBy)}</span>
                  {r.state === "unavailable" ? (
                    <span className="text-xs text-fg-muted">
                      Devluma has no build of it for this PHP version.
                    </span>
                  ) : (
                    <Button
                      disabled={busy}
                      aria-label={`${r.state === "off" ? "Turn on" : "Install"} ${r.extension}`}
                      onClick={() => void fix(r)}
                    >
                      {r.state === "off" ? "Turn on" : "Install"}
                    </Button>
                  )}
                </li>
              ))}
            </ul>
            <span className="text-xs text-fg-muted">
              Changes apply to every project that uses PHP {phpVersion}.
            </span>
          </>
        )}
        {busy && <span role="status">Working on it…</span>}
        {note && (
          <span role={note.ok ? "status" : "alert"} className={note.ok ? "text-success" : "text-danger"}>
            {note.message}
          </span>
        )}
      </dd>
    </>
  );
}

function neededBy(names: string[]): string {
  const shown = names.slice(0, 3).join(", ");
  return names.length > 3 ? `${shown} and ${names.length - 3} more` : shown;
}
