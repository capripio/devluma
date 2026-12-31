import { useState } from "react";
import { ConfirmChangeDialog } from "../../components/ConfirmChangeDialog";
import { ErrorPanel } from "../../components/ErrorPanel";
import { ipc } from "../../lib/ipc";
import { useAsync } from "../../lib/useAsync";
import type { VersionPlan } from "../../types/dto";
import { losesData, MoveSummary, suggestedVersion, VersionSelect } from "./VersionMove";

/** Something would lose this version, and it can move to another one. */
function canSwitch(plan: VersionPlan): boolean {
  const used =
    plan.clearsGlobalDefault ||
    plan.pinsCleared.length > 0 ||
    plan.blockingSites.length > 0 ||
    plan.movableServices.length > 0 ||
    plan.databaseServices.length > 0;
  return used && !plan.singleVersion && plan.options.some((o) => !losesData(plan, o));
}

/**
 * Uninstall preview from the backend: what uses the version, what's deleted and what's kept.
 * When projects, sites or services use it, it asks which version they should switch to.
 */
export function UninstallDialog({
  installationId,
  label,
  onClose,
  onDone,
  onStarted,
}: {
  installationId: string;
  label: string;
  onClose: () => void;
  onDone: () => void;
  /** A switch to `version` started; the old version is removed at its end. */
  onStarted: (operationId: string, version: string) => void;
}) {
  const state = useAsync(() => ipc.previewUninstall(installationId));
  const [chosen, setChosen] = useState<string | null>(null);
  const [wantsSwitch, setWantsSwitch] = useState(true);
  const plan = state.status === "success" ? state.data : null;
  const switchable = plan !== null && canSwitch(plan);
  const switching = switchable && (wantsSwitch || !plan.canUninstall);
  const version = chosen ?? (plan ? suggestedVersion(plan) : "");
  const option = plan?.options.find((o) => o.version === version);
  const blocked = switching && plan !== null && option !== undefined && losesData(plan, option);

  return (
    <ConfirmChangeDialog
      open
      destructive
      onOpenChange={(o) => !o && onClose()}
      title={`Uninstall ${label}?`}
      target={plan?.installPath ?? "…"}
      impact={
        <div className="flex flex-col gap-3">
          {state.status === "pending" && <p role="status">Checking what uses this version…</p>}
          {state.status === "error" && <ErrorPanel error={state.error} onRetry={state.reload} />}
          {plan && switchable && (
            <fieldset className="flex flex-col gap-2">
              <legend className="mb-1 font-medium">
                {plan.version} is in use. What should happen to what uses it?
              </legend>
              <div className="flex flex-wrap items-center gap-2">
                <label className="flex items-center gap-2">
                  <input
                    type="radio"
                    name="uninstall-mode"
                    checked={switching}
                    onChange={() => setWantsSwitch(true)}
                  />
                  Switch to
                </label>
                <VersionSelect
                  plan={plan}
                  value={version}
                  onChange={(v) => {
                    setChosen(v);
                    setWantsSwitch(true);
                  }}
                  label="Version to switch to"
                />
              </div>
              <label className="flex items-center gap-2">
                <input
                  type="radio"
                  name="uninstall-mode"
                  checked={!switching}
                  disabled={!plan.canUninstall}
                  onChange={() => setWantsSwitch(false)}
                />
                Don&apos;t switch
                {!plan.canUninstall && (
                  <span className="text-fg-muted">(not possible while sites or services use it)</span>
                )}
              </label>
            </fieldset>
          )}
          {blocked && (
            <p className="text-warning">
              {version} can&apos;t read the data of {plan.databaseServices.join(", ")}. Choose another
              version.
            </p>
          )}
          {plan && switching && !blocked && <MoveSummary plan={plan} version={version} removes />}
          {plan && !switchable && !plan.canUninstall && (
            <div className="text-warning">
              <p>This version is still in use:</p>
              <ul className="list-inside list-disc">
                {plan.blockingServices.map((s) => (
                  <li key={s}>Service {s} — remove it first (its data folder is kept)</li>
                ))}
                {plan.blockingSites.map((s) => (
                  <li key={s}>Site {s} uses this PHP version — change or remove the site first</li>
                ))}
              </ul>
            </div>
          )}
          {plan && !switching && plan.canUninstall && (
            <ul className="list-inside list-disc space-y-1">
              <li>The folder above is deleted.</li>
              {plan.clearsGlobalDefault && (
                <li>It stops being the default version; no other version becomes default.</li>
              )}
              {plan.pinsCleared.length > 0 && (
                <li>
                  These projects lose their pin and follow the default again: {plan.pinsCleared.join(", ")}.
                </li>
              )}
              {plan.backendsRemoved > 0 && (
                <li>
                  {plan.packageId === "php"
                    ? "Its stopped PHP backend is removed."
                    : "Its stopped service is removed (Devluma creates it again when needed)."}
                </li>
              )}
            </ul>
          )}
          {plan && (switching || plan.canUninstall) && <p>Kept: {plan.kept.join(", ")}.</p>}
        </div>
      }
      rollback={
        switching
          ? "If a step fails, everything that moved goes back and this version stays."
          : "Install the version again from this page to get it back. Selections cleared above have to be set again."
      }
      confirmLabel={switching ? "Switch and uninstall" : "Uninstall"}
      confirmDisabled={switching ? !option || blocked : !plan?.canUninstall}
      onConfirm={async () => {
        if (switching && option) {
          const { operationId } = await ipc.changeVersion({
            installationId,
            version: option.version,
            architecture: option.architecture,
            removeOld: true,
          });
          onStarted(operationId, option.version);
          return;
        }
        await ipc.uninstallPackage(installationId);
        onDone();
      }}
    />
  );
}
