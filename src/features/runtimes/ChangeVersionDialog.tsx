import { useState } from "react";
import { ConfirmChangeDialog } from "../../components/ConfirmChangeDialog";
import { ErrorPanel } from "../../components/ErrorPanel";
import { ipc } from "../../lib/ipc";
import { useAsync } from "../../lib/useAsync";
import { losesData, MoveSummary, suggestedVersion, VersionSelect } from "./VersionMove";

/**
 * Upgrade or downgrade an installed version (`services::versions`): everything that uses it
 * moves to the chosen version, which is installed first if needed.
 */
export function ChangeVersionDialog({
  installationId,
  label,
  preferred,
  onClose,
  onStarted,
}: {
  installationId: string;
  label: string;
  /** Version to preselect. */
  preferred?: string;
  onClose: () => void;
  onStarted: (operationId: string, version: string) => void;
}) {
  const state = useAsync(() => ipc.previewUninstall(installationId));
  const [chosen, setChosen] = useState<string | null>(null);
  const [removeOld, setRemoveOld] = useState(true);
  const plan = state.status === "success" ? state.data : null;
  const version = chosen ?? (plan ? suggestedVersion(plan, preferred) : "");
  const option = plan?.options.find((o) => o.version === version);
  const blocked = plan !== null && option !== undefined && losesData(plan, option);
  const removes = plan !== null && (plan.singleVersion || removeOld);

  return (
    <ConfirmChangeDialog
      open
      onOpenChange={(o) => !o && onClose()}
      title={`Change the version of ${label}`}
      target={plan?.installPath ?? "…"}
      impact={
        <div className="flex flex-col gap-3">
          {state.status === "pending" && <p role="status">Checking what uses this version…</p>}
          {state.status === "error" && <ErrorPanel error={state.error} onRetry={state.reload} />}
          {plan && blocked && (
            <p className="text-warning">
              {version} can&apos;t read the data of {plan.databaseServices.join(", ")}. Install it next to{" "}
              {plan.version}, then switch the service on its page: each version keeps its own data.
            </p>
          )}
          {plan && !option && <p>No other version is available in this catalog.</p>}
          {plan && option && (
            <div className="flex flex-wrap items-center gap-2">
              <span aria-hidden>Switch to</span>
              <VersionSelect plan={plan} value={version} onChange={setChosen} label="Switch to" />
            </div>
          )}
          {plan && !blocked && option && (
            <>
              <MoveSummary plan={plan} version={version} removes={removes} />
              {plan.singleVersion ? (
                <p className="text-fg-muted">Only one version of {plan.packageName} is kept.</p>
              ) : (
                <label className="flex items-center gap-2">
                  <input
                    type="checkbox"
                    checked={removeOld}
                    onChange={(e) => setRemoveOld(e.target.checked)}
                  />
                  Remove {plan.version} afterwards
                </label>
              )}
            </>
          )}
        </div>
      }
      rollback="If a step fails, everything that moved goes back and the current version stays."
      confirmLabel={option ? `${option.newer ? "Upgrade" : "Downgrade"} to ${version}` : "Change version"}
      confirmDisabled={!option || blocked}
      onConfirm={async () => {
        if (!option) return;
        const { operationId } = await ipc.changeVersion({
          installationId,
          version: option.version,
          architecture: option.architecture,
          removeOld: removes,
        });
        onStarted(operationId, option.version);
      }}
    />
  );
}
