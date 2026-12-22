import { useState } from "react";
import { Link } from "react-router";
import { isActive, useOnOperationsSettled, useOperations } from "../../app/operations";
import { Button } from "../../components/Button";
import { ErrorPanel } from "../../components/ErrorPanel";
import { ipc } from "../../lib/ipc";
import { toAppError, type AppError } from "../../lib/ipc/errors";
import { useAsync } from "../../lib/useAsync";
import type { LaravelCliStatus } from "../../types/dto";

import { compareVersions } from "./packages";

export const LARAVEL_CLI = "laravel-cli";
const UPDATE_OPERATION = "update_laravel_cli";

/**
 * Laravel CLI updates (`services::laravel_cli`): says when Laravel has published a newer CLI
 * than the one Devluma's terminals use, and installs it into Devluma's folder. The CLI's own
 * updater is off in Devluma's terminals because it would install into the user profile.
 */
export function LaravelCliUpdate({ onChanged }: { onChanged: () => void }) {
  const status = useAsync(() => ipc.getLaravelCliStatus(false));
  useOnOperationsSettled(
    (op) => op.operationType === UPDATE_OPERATION,
    () => {
      status.refresh();
      onChanged();
    },
  );
  return (
    <section
      aria-labelledby="laravel-cli-heading"
      className="flex flex-col gap-2 rounded-md border border-border p-4 text-sm"
    >
      <h2 id="laravel-cli-heading" className="font-semibold">
        Using the Laravel CLI
      </h2>
      <p className="text-pretty text-fg-muted">
        Run <span className="font-mono">laravel new &lt;name&gt;</span> in a terminal from &quot;Open
        terminal&quot;. The CLI stays in Devluma&apos;s folder and is on PATH only in Devluma&apos;s
        terminals, with the PHP, Composer and Node.js chosen there. It doesn&apos;t update itself: Devluma
        checks Laravel&apos;s releases and updates it here.
      </p>
      {status.status === "pending" && <p role="status">Checking for a newer Laravel CLI…</p>}
      {status.status === "error" && <ErrorPanel error={status.error} onRetry={status.reload} />}
      {status.status === "success" && <UpdateRow status={status.data} onRecheck={status.refresh} />}
    </section>
  );
}

function UpdateRow({ status, onRecheck }: { status: LaravelCliStatus; onRecheck: () => void }) {
  const { operations } = useOperations();
  const [started, setStarted] = useState<string | null>(null);
  const [checking, setChecking] = useState(false);
  const [error, setError] = useState<AppError | null>(null);
  const running = operations.find((o) => o.operationType === UPDATE_OPERATION && isActive(o));
  const last = operations.find((o) => o.operationId === started);

  const update = (version: string | null = null) => {
    setError(null);
    ipc.updateLaravelCli(version).then(
      (r) => setStarted(r.operationId),
      (e: unknown) => setError(toAppError(e)),
    );
  };
  const recheck = () => {
    setChecking(true);
    setError(null);
    ipc
      .getLaravelCliStatus(true)
      .then(onRecheck, (e: unknown) => setError(toAppError(e)))
      .finally(() => setChecking(false));
  };

  if (!status.current) {
    return <p className="text-fg-muted">Not installed yet. Install it from the list below.</p>;
  }
  const { current, latest } = status;
  return (
    <div className="flex flex-col gap-2">
      {status.updateAvailable && latest ? (
        <p role="status" className="rounded-md border border-warning/40 bg-warning-subtle p-3 text-fg">
          <span className="font-medium">Laravel CLI {latest.version} is available.</span> Devluma&apos;s
          terminals use {current.version}.{latest.published && ` Released ${latest.published}.`}
        </p>
      ) : latest ? (
        <p role="status" className="text-success">
          Up to date: {current.version} is the latest release.
        </p>
      ) : null}
      {status.checkError && (
        <p className="text-warning">Couldn&apos;t check for a newer version: {status.checkError}</p>
      )}
      <div className="flex flex-wrap items-center gap-3">
        {status.updateAvailable && latest && (
          <Button
            variant="primary"
            pending={Boolean(running)}
            disabled={Boolean(running)}
            onClick={() => update()}
          >
            {status.latestInstalled ? `Use ${latest.version}` : `Update to ${latest.version}`}
          </Button>
        )}
        <Button pending={checking} disabled={checking || Boolean(running)} onClick={recheck}>
          Check again
        </Button>
        {running && (
          <span role="status" className="text-fg-muted">
            {running.phase ?? "Starting"}
          </span>
        )}
      </div>
      {!running && last?.status === "succeeded" && (
        <p role="status" className="text-success">
          Done. New Devluma terminals use {current.version}; the previous version was removed.
        </p>
      )}
      {!running && last?.status === "failed" && (
        <p role="alert" className="text-danger">
          The change didn&apos;t finish: {last.safeMessage ?? "it failed."}
        </p>
      )}
      <OtherVersions current={current.version} disabled={Boolean(running)} onSwitch={update} />
      <p className="text-xs text-fg-muted">
        One version is kept: changing it removes {current.version}. Updates come from Laravel&apos;s GitHub
        releases (laravel/cli-releases). Only an immutable release is used, and the download must match the
        SHA-256 GitHub records for it.
      </p>
      {error && <ErrorPanel error={error} />}
    </div>
  );
}

/** Upgrade or downgrade to a release of the user's choice; GitHub is asked only when opened. */
function OtherVersions({
  current,
  disabled,
  onSwitch,
}: {
  current: string;
  disabled: boolean;
  onSwitch: (version: string) => void;
}) {
  const [open, setOpen] = useState(false);
  if (!open) {
    return (
      <div>
        <Button onClick={() => setOpen(true)}>Choose another version</Button>
      </div>
    );
  }
  return <ReleasePicker current={current} disabled={disabled} onSwitch={onSwitch} />;
}

function ReleasePicker({
  current,
  disabled,
  onSwitch,
}: {
  current: string;
  disabled: boolean;
  onSwitch: (version: string) => void;
}) {
  const releases = useAsync(ipc.listLaravelCliVersions);
  const [chosen, setChosen] = useState<string | null>(null);
  if (releases.status === "pending") return <p role="status">Loading Laravel&apos;s releases…</p>;
  if (releases.status === "error") return <ErrorPanel error={releases.error} onRetry={releases.reload} />;
  const others = releases.data.filter((r) => r.version !== current);
  const version = others.find((r) => r.version === chosen)?.version ?? others[0]?.version;
  if (!version) return <p className="text-fg-muted">Laravel lists no other release Devluma can verify.</p>;
  return (
    <div className="flex flex-wrap items-center gap-2">
      <select
        aria-label="Laravel CLI version"
        value={version}
        disabled={disabled}
        onChange={(e) => setChosen(e.target.value)}
        className="rounded-md border border-border bg-surface px-2 py-1.5 text-sm"
      >
        {others.map((r) => (
          <option key={r.version} value={r.version}>
            {r.version}
            {r.published ? ` (${r.published})` : ""}
          </option>
        ))}
      </select>
      <Button disabled={disabled} onClick={() => onSwitch(version)}>
        {compareVersions(version, current) > 0 ? "Upgrade" : "Downgrade"} to {version}
      </Button>
    </div>
  );
}

/** "Update available" next to the installed Laravel CLI on the Runtimes & Packages list. */
export function LaravelCliUpdateBadge() {
  const status = useAsync(() => ipc.getLaravelCliStatus(false));
  if (status.status !== "success" || !status.data.updateAvailable || !status.data.latest) return null;
  return (
    <Link to={`/runtimes/${LARAVEL_CLI}`} className="ml-2 text-warning hover:underline">
      Update available: {status.data.latest.version}
    </Link>
  );
}
