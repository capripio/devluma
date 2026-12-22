import { ArrowLeft, TriangleAlert } from "lucide-react";
import { useState } from "react";
import { Link, useParams } from "react-router";
import { isActive, useOnOperationsSettled, useOperationOutcome, useOperations } from "../../app/operations";
import { Button } from "../../components/Button";
import { CancelOperationButton } from "../../components/CancelOperationButton";
import { ConfirmChangeDialog } from "../../components/ConfirmChangeDialog";
import { CopyButton } from "../../components/CopyButton";
import { ErrorPanel } from "../../components/ErrorPanel";
import { PageHeader } from "../../components/PageHeader";
import { OperationStatusBadge } from "../../components/StatusBadge";
import { ipc } from "../../lib/ipc";
import { CATEGORY_LABELS, formatBytes } from "../../lib/format";
import { useAsync } from "../../lib/useAsync";
import type { OperationProgress, PackageView, VersionView } from "../../types/dto";
import { ChangeVersionDialog } from "./ChangeVersionDialog";
import {
  CHANGE_VERSION_OPERATION,
  changesVersions,
  compareVersions,
  INSTALL_OPERATION,
  installedVersions,
} from "./packages";
import { LARAVEL_CLI, LaravelCliUpdate } from "./LaravelCliUpdate";
import { NodePackageManagers } from "./NodePackageManagers";
import { UninstallDialog } from "./UninstallDialog";
import { RuntimeSwitchDialog } from "./RuntimeSwitchDialog";
import { LoadingState } from "../../components/LoadingState";

const CMDER = "cmder";

/** Download + extracted copy + headroom; mirrors `DISK_FACTOR` in `services/install.rs`. */
const DISK_FACTOR = 4;

export function PackageDetailPage() {
  const { packageId } = useParams();
  const catalog = useAsync(ipc.listPackages);
  useOnOperationsSettled(changesVersions, catalog.refresh);

  const back = (
    <Link to="/runtimes" className="inline-flex items-center gap-1 text-sm text-accent hover:underline">
      <ArrowLeft aria-hidden className="size-4" />
      Runtimes & Packages
    </Link>
  );

  if (catalog.status === "pending") {
    return (
      <>
        {back}
        <LoadingState label="Loading package…" shape="panel" rows={4} />
      </>
    );
  }
  if (catalog.status === "error") {
    return (
      <>
        {back}
        <ErrorPanel error={catalog.error} onRetry={catalog.reload} />
      </>
    );
  }
  const pkg = catalog.data.packages.find((p) => p.id === packageId);
  if (!pkg) {
    return (
      <>
        {back}
        <PageHeader title="Package not found" description={`"${packageId}" isn't in the current catalog.`} />
      </>
    );
  }
  return (
    <>
      {back}
      <PageHeader title={pkg.displayName} description={pkg.description ?? undefined} />
      <PackageFacts pkg={pkg} />
      {pkg.id === LARAVEL_CLI && <LaravelCliUpdate onChanged={catalog.refresh} />}
      <VersionsTable key={pkg.id} pkg={pkg} onChanged={catalog.refresh} />
      {pkg.id === "node" && <NodePackageManagers pkg={pkg} />}
    </>
  );
}

function PackageFacts({ pkg }: { pkg: PackageView }) {
  return (
    <dl className="grid grid-cols-[auto_1fr] gap-x-6 gap-y-1 text-sm">
      <dt className="text-fg-muted">Category</dt>
      <dd>{CATEGORY_LABELS[pkg.category]}</dd>
      <dt className="text-fg-muted">Publisher</dt>
      <dd>{pkg.publisher}</dd>
      <dt className="text-fg-muted">License</dt>
      <dd>
        {pkg.license.id}
        {pkg.license.url && (
          <span className="ml-2 font-mono text-xs text-fg-muted select-all">{pkg.license.url}</span>
        )}
      </dd>
      {pkg.homepageUrl && (
        <>
          <dt className="text-fg-muted">Homepage</dt>
          <dd className="font-mono text-xs select-all">{pkg.homepageUrl}</dd>
        </>
      )}
    </dl>
  );
}

function VersionsTable({ pkg, onChanged }: { pkg: PackageView; onChanged: () => void }) {
  const { operations } = useOperations();
  const [confirming, setConfirming] = useState<VersionView | null>(null);
  const [makingDefault, setMakingDefault] = useState<VersionView | null>(null);
  const [uninstalling, setUninstalling] = useState<VersionView | null>(null);
  const [changing, setChanging] = useState<{ from: VersionView; to?: string } | null>(null);
  const [outcome, setOutcome] = useState<{ ok: boolean; message: string } | null>(null);
  const watch = useOperationOutcome(setOutcome);
  const changeStarted = (from: string) => (operationId: string, to: string) => {
    setOutcome(null);
    watch({
      operationId,
      pending: `Changing ${pkg.displayName} ${from} to ${to}…`,
      succeeded: `${pkg.displayName} ${to} is now used instead of ${from}.`,
      failed: `${pkg.displayName} ${from} → ${to}:`,
    });
  };
  // Tools have one installed version: another one replaces it (upgrade or downgrade).
  const onlyInstalled =
    pkg.category === "tool" ? pkg.versions.find((v) => v.installation?.status === "installed") : undefined;
  const changeOp = (v: VersionView) =>
    operations.find(
      (op) =>
        op.operationType === CHANGE_VERSION_OPERATION && op.targetId === v.installation?.id && isActive(op),
    );
  const canChange =
    pkg.category !== "application" && (pkg.versions.length > 1 || installedVersions(pkg).length > 1);
  // Making Cmder the default also makes "Open terminal" use it (`services::runtime`), so its
  // default version still offers that while another terminal is chosen in Settings.
  const isCmder = pkg.id === CMDER;
  const prefs = useAsync(() => (isCmder ? ipc.getPreferences() : Promise.resolve(null)));
  const cmderNotTerminal =
    isCmder && prefs.status === "success" && prefs.data?.preferences.terminal !== "cmder";
  const latestOp = (v: VersionView): OperationProgress | undefined =>
    operations.find((op) => op.operationType === INSTALL_OPERATION && op.targetId === v.key);

  return (
    <section aria-labelledby="versions-heading" className="flex flex-col gap-2">
      <h2 id="versions-heading" className="text-sm font-semibold">
        Versions
      </h2>
      {isCmder && (
        <p className="text-sm text-fg-muted">
          The default Cmder is the terminal that &quot;Open terminal&quot; starts.
        </p>
      )}
      {pkg.category === "tool" && (
        <p className="text-sm text-fg-muted">
          One version is kept: installing another one replaces it, and you can go back the same way.
        </p>
      )}
      {outcome && (
        <p
          role={outcome.ok ? "status" : "alert"}
          className={`text-sm ${outcome.ok ? "text-success" : "text-danger"}`}
        >
          {outcome.message}
        </p>
      )}
      {pkg.versions.length === 0 ? (
        <p className="text-sm text-fg-muted">No installable versions are listed for this package.</p>
      ) : (
        <div className="overflow-x-auto rounded-md border border-border">
          <table className="w-full text-left text-sm">
            <thead className="bg-surface-raised text-fg-muted">
              <tr>
                {["Version", "Architecture", "Download", "Source", "Support", "Status", "Action"].map((h) => (
                  <th key={h} scope="col" className="px-3 py-2 font-medium">
                    {h}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody className="divide-y divide-border">
              {pkg.versions.map((v) => (
                <VersionRow
                  key={v.key}
                  pkg={pkg}
                  version={v}
                  op={latestOp(v)}
                  changeOp={changeOp(v)}
                  replaces={onlyInstalled && onlyInstalled !== v ? onlyInstalled.version : undefined}
                  onChange={
                    canChange && v.installation
                      ? () => setChanging({ from: v, to: v.supersededBy ?? undefined })
                      : undefined
                  }
                  onReplace={() => onlyInstalled && setChanging({ from: onlyInstalled, to: v.version })}
                  cmderNotTerminal={cmderNotTerminal}
                  onInstall={() => setConfirming(v)}
                  onMakeDefault={() => setMakingDefault(v)}
                  onUninstall={() => setUninstalling(v)}
                />
              ))}
            </tbody>
          </table>
        </div>
      )}
      {confirming && <InstallDialog pkg={pkg} version={confirming} onClose={() => setConfirming(null)} />}
      {uninstalling?.installation && (
        <UninstallDialog
          installationId={uninstalling.installation.id}
          label={`${pkg.displayName} ${uninstalling.version}`}
          onClose={() => setUninstalling(null)}
          onDone={onChanged}
          onStarted={changeStarted(uninstalling.version)}
        />
      )}
      {changing?.from.installation && (
        <ChangeVersionDialog
          installationId={changing.from.installation.id}
          label={`${pkg.displayName} ${changing.from.version}`}
          preferred={changing.to}
          onClose={() => setChanging(null)}
          onStarted={changeStarted(changing.from.version)}
        />
      )}
      {makingDefault?.installation && (
        <RuntimeSwitchDialog
          title={
            makingDefault.installation.isGlobalDefault
              ? `Use ${pkg.displayName} ${makingDefault.version} for "Open terminal"?`
              : `Make ${pkg.displayName} ${makingDefault.version} the default?`
          }
          request={{ packageId: pkg.id, scope: "global", installationId: makingDefault.installation.id }}
          confirmLabel={makingDefault.installation.isGlobalDefault ? "Use for Open terminal" : "Make default"}
          onClose={() => setMakingDefault(null)}
          onApplied={() => {
            onChanged();
            if (isCmder) prefs.refresh();
          }}
        />
      )}
    </section>
  );
}

function VersionRow({
  pkg,
  version: v,
  op,
  changeOp,
  replaces,
  cmderNotTerminal,
  onChange,
  onReplace,
  onInstall,
  onMakeDefault,
  onUninstall,
}: {
  pkg: PackageView;
  version: VersionView;
  op: OperationProgress | undefined;
  /** A running change of this version to another one. */
  changeOp: OperationProgress | undefined;
  /** The installed version of a tool that installing this one would replace. */
  replaces: string | undefined;
  cmderNotTerminal: boolean;
  onChange: (() => void) | undefined;
  onReplace: () => void;
  onInstall: () => void;
  onMakeDefault: () => void;
  onUninstall: () => void;
}) {
  const running = op && isActive(op);
  const status = v.installation?.status;
  const reasonId = `unavailable-${v.key.replace(/\W+/g, "-")}`;

  return (
    <tr className="align-top">
      <td className="px-3 py-2 font-mono">{v.version}</td>
      <td className="px-3 py-2">{v.architecture}</td>
      <td className="px-3 py-2 whitespace-nowrap">{formatBytes(v.sizeBytes)}</td>
      <td className="px-3 py-2 font-mono text-xs">{v.sourceHost}</td>
      <td className="px-3 py-2 text-xs text-fg-muted">
        {v.releaseDate && <div>Released {v.releaseDate}</div>}
        {v.endOfLifeDate && <div>End of life {v.endOfLifeDate}</div>}
      </td>
      <td className="px-3 py-2">
        {running ? (
          <div className="flex flex-col gap-1">
            <OperationStatusBadge status={op.status} />
            <span className="text-xs text-fg-muted">{op.phase}</span>
            {op.current !== undefined && op.total !== undefined && (
              <progress
                max={op.total}
                value={op.current}
                className="w-28"
                aria-label={`Download progress for ${pkg.displayName} ${v.version}`}
              />
            )}
          </div>
        ) : status === "installed" ? (
          <span className="flex flex-col gap-1">
            <span>Installed{v.installation?.isGlobalDefault ? " (default)" : ""}</span>
            {changeOp && (
              <span role="status" className="text-xs text-fg-muted">
                Changing version: {changeOp.phase ?? "Starting"}
              </span>
            )}
            {v.supersededBy && (
              <span className="flex items-start gap-1 text-xs text-warning">
                <TriangleAlert aria-hidden className="mt-0.5 size-3.5 shrink-0" />
                Update available: {v.supersededBy} fixes bugs and security issues.
              </span>
            )}
            <span className="flex items-center gap-1 font-mono text-xs text-fg-muted">
              <span className="break-all">{v.installation?.installPath}</span>
              <CopyButton value={v.installation?.installPath ?? ""} label="install path" />
            </span>
          </span>
        ) : status === "broken" ? (
          <span className="text-warning">Broken — incomplete or files missing</span>
        ) : v.unavailableReason ? (
          <span id={reasonId} className="text-fg-muted">
            {v.unavailableReason}
          </span>
        ) : op?.status === "failed" ? (
          <span className="text-danger">Last attempt failed: {op.safeMessage}</span>
        ) : (
          <span className="text-fg-muted">Not installed</span>
        )}
      </td>
      <td className="px-3 py-2">
        {running ? (
          <CancelOperationButton
            operationId={op.operationId}
            label={`Cancel installing ${pkg.displayName} ${v.version}`}
          />
        ) : changeOp ? null : status === "installed" && v.installation ? (
          <div className="flex flex-wrap gap-2">
            {onChange && (
              <Button
                variant={v.supersededBy ? "primary" : undefined}
                onClick={onChange}
                aria-label={
                  v.supersededBy
                    ? `Update ${pkg.displayName} ${v.version} to ${v.supersededBy}`
                    : `Change version of ${pkg.displayName} ${v.version}`
                }
              >
                {v.supersededBy ? `Update to ${v.supersededBy}` : "Change version"}
              </Button>
            )}
            {!v.installation.isGlobalDefault && pkg.category !== "application" && (
              <Button onClick={onMakeDefault} aria-label={`Make ${pkg.displayName} ${v.version} the default`}>
                Make default
              </Button>
            )}
            {v.installation.isGlobalDefault && cmderNotTerminal && (
              <Button
                onClick={onMakeDefault}
                aria-label={`Use ${pkg.displayName} ${v.version} for Open terminal`}
              >
                Use for Open terminal
              </Button>
            )}
            <Button onClick={onUninstall} aria-label={`Uninstall ${pkg.displayName} ${v.version}`}>
              Uninstall
            </Button>
            {pkg.id === "php" && (
              <Link
                to={`/runtimes/php/installations/${v.installation.id}`}
                aria-label={`Details for ${pkg.displayName} ${v.version}`}
                className="inline-flex items-center rounded-md border border-border px-3 py-1.5 text-sm hover:bg-surface-sunken"
              >
                Details
              </Link>
            )}
          </div>
        ) : replaces ? (
          <Button
            onClick={onReplace}
            disabled={Boolean(v.unavailableReason)}
            aria-describedby={v.unavailableReason ? reasonId : undefined}
            aria-label={`${compareVersions(v.version, replaces) > 0 ? "Upgrade" : "Downgrade"} ${pkg.displayName} to ${v.version}`}
          >
            {compareVersions(v.version, replaces) > 0 ? "Upgrade" : "Downgrade"}
          </Button>
        ) : (
          <Button
            variant="primary"
            onClick={onInstall}
            disabled={Boolean(v.unavailableReason)}
            aria-describedby={v.unavailableReason ? reasonId : undefined}
            aria-label={`${status === "broken" || op?.status === "failed" ? "Retry installing" : "Install"} ${pkg.displayName} ${v.version}`}
          >
            {status === "broken" || op?.status === "failed" ? "Retry" : "Install"}
          </Button>
        )}
      </td>
    </tr>
  );
}

function InstallDialog({
  pkg,
  version: v,
  onClose,
}: {
  pkg: PackageView;
  version: VersionView;
  onClose: () => void;
}) {
  return (
    <ConfirmChangeDialog
      open
      onOpenChange={(open) => !open && onClose()}
      title={`Install ${pkg.displayName} ${v.version}?`}
      target={v.installPath}
      impact={
        <ul className="list-inside list-disc space-y-1">
          <li>
            Downloads {formatBytes(v.sizeBytes)} from <span className="font-mono">{v.sourceHost}</span>.
          </li>
          <li>Needs about {formatBytes(v.sizeBytes * DISK_FACTOR)} of free disk space while installing.</li>
          <li>
            Checked against SHA-256 <span className="font-mono text-xs break-all">{v.sha256}</span> and by
            running its executables before anything is marked installed.
          </li>
          <li>No administrator permission is needed.</li>
        </ul>
      }
      rollback="Only the folder above is created. Other installed versions and your current default don't change. If anything fails, downloaded files are removed."
      confirmLabel="Install"
      onConfirm={async () => {
        await ipc.installPackage({ packageId: pkg.id, version: v.version, architecture: v.architecture });
      }}
    />
  );
}
