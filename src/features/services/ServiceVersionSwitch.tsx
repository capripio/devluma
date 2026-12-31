import { useState } from "react";
import { useOnOperationsSettled, useOperationOutcome } from "../../app/operations";
import { Button } from "../../components/Button";
import { ConfirmChangeDialog } from "../../components/ConfirmChangeDialog";
import { ipc } from "../../lib/ipc";
import { useAsync } from "../../lib/useAsync";
import type { ServiceView } from "../../types/dto";
import { changesVersions } from "../runtimes/packages";

/** Moves a service with a data folder to another installed version (ADR 0038). */
export function ServiceVersionSwitch({ service: s }: { service: ServiceView }) {
  const versions = useAsync(() => ipc.listServiceVersions(s.id));
  useOnOperationsSettled(
    (op) => changesVersions(op) || op.operationType === "switch_service_version",
    versions.refresh,
  );
  const [chosen, setChosen] = useState("");
  const [open, setOpen] = useState(false);
  const [outcome, setOutcome] = useState<{ ok: boolean; message: string } | null>(null);
  const watch = useOperationOutcome(setOutcome);
  if (versions.status !== "success" || versions.data.length === 0) return null;
  const others = versions.data.filter((v) => !v.current);
  const target = others.find((v) => v.installationId === chosen) ?? others[0];
  const live = ["starting", "running", "degraded", "stopping"].includes(s.observedState);

  return (
    <section
      aria-labelledby="version-heading"
      className="flex flex-col gap-2 rounded-md border border-border p-4"
    >
      <h2 id="version-heading" className="font-semibold">
        Version
      </h2>
      {target ? (
        <div className="flex flex-wrap items-center gap-2">
          <span>
            {s.packageName} <span className="font-mono">{s.version}</span>. Switch to
          </span>
          <select
            aria-label="Version to switch to"
            value={target.installationId}
            onChange={(e) => setChosen(e.target.value)}
            className="rounded-md border border-border bg-surface px-2 py-1.5"
          >
            {others.map((v) => (
              <option key={v.installationId} value={v.installationId}>
                {v.version}
              </option>
            ))}
          </select>
          <Button
            onClick={() => {
              setOutcome(null);
              setOpen(true);
            }}
          >
            Switch…
          </Button>
        </div>
      ) : (
        <p className="text-fg-muted">
          Install another version of {s.packageName} from Runtimes &amp; Packages to switch this service to
          it.
        </p>
      )}
      {outcome && (
        <p role="status" className={outcome.ok ? "" : "text-danger"}>
          {outcome.message}
        </p>
      )}
      {open && target && (
        <ConfirmChangeDialog
          open
          onOpenChange={setOpen}
          title={`Switch ${s.instanceName} to ${s.packageName} ${target.version}?`}
          target={s.dataPath ?? s.instanceName}
          impact={
            <ul className="list-inside list-disc space-y-1">
              {target.sameData ? (
                <li>It keeps using this data folder.</li>
              ) : (
                <>
                  <li>
                    {target.hasData
                      ? `The data it had on this version line comes back. It doesn't include changes made on ${s.version}.`
                      : "It starts with a new, empty data folder. Your projects' databases aren't in it."}
                  </li>
                  <li>The folder above is kept, and comes back when you switch back.</li>
                  {s.role === "database" && (
                    <li>To take databases along, back them up first and restore them after switching.</li>
                  )}
                </>
              )}
              <li>{live ? "The service restarts." : "The service stays stopped."}</li>
            </ul>
          }
          rollback="If the new version doesn't start, the service goes back to its current version and data."
          confirmLabel={`Switch to ${target.version}`}
          onConfirm={async () => {
            const { operationId } = await ipc.switchServiceVersion(s.id, target.installationId);
            watch({
              operationId,
              pending: `Switching to ${target.version}…`,
              succeeded: `${s.instanceName} uses ${s.packageName} ${target.version} now.`,
              failed: "The version wasn't switched.",
            });
          }}
        />
      )}
    </section>
  );
}
