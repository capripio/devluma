import { useState } from "react";
import { Link } from "react-router";
import { useOnOperationsSettled, useOperationOutcome } from "../../app/operations";
import { Button } from "../../components/Button";
import { ConfirmChangeDialog } from "../../components/ConfirmChangeDialog";
import { ErrorPanel } from "../../components/ErrorPanel";
import { ipc } from "../../lib/ipc";
import { toAppError } from "../../lib/ipc/errors";
import { useAsync } from "../../lib/useAsync";
import type { ShareProvider, SiteView } from "../../types/dto";

const CLOUDFLARED = "cloudflared";

/**
 * Asks before sharing a site. Sharing makes the site reachable from the internet, so it always
 * asks first and says exactly what visitors get (ADR 0030).
 */
export function ShareDialog({
  site,
  onClose,
  onChanged,
}: {
  site: SiteView;
  onClose: () => void;
  onChanged: () => void;
}) {
  const info = useAsync(() => ipc.getShareInfo(site.id));
  const refresh = info.refresh;
  useOnOperationsSettled(() => true, refresh);
  const [provider, setProvider] = useState<ShareProvider>("cloudflare");
  const [people, setPeople] = useState("");
  const [showErrors, setShowErrors] = useState(false);

  const data = info.status === "success" ? info.data : null;
  const cloudflare = provider === "cloudflare";
  const ready = data !== null && (cloudflare ? data.cloudflared !== null : data.ngrokReady);
  const php = site.phpVersion !== null || site.embeddedPhp !== null;

  return (
    <ConfirmChangeDialog
      open
      onOpenChange={(o) => !o && onClose()}
      title={`Share ${site.domain} on the internet?`}
      target={site.url}
      impact={
        <div className="flex flex-col gap-3">
          <fieldset className="flex flex-col gap-1">
            <legend className="mb-1 font-medium">Share through</legend>
            <label className="flex items-center gap-2">
              <input
                type="radio"
                name="share-provider"
                checked={cloudflare}
                onChange={() => setProvider("cloudflare")}
              />
              Cloudflare (no account needed)
            </label>
            <label className="flex items-center gap-2">
              <input
                type="radio"
                name="share-provider"
                checked={!cloudflare}
                onChange={() => setProvider("ngrok")}
              />
              ngrok (your own account)
            </label>
          </fieldset>
          {info.status === "error" && <ErrorPanel error={info.error} onRetry={info.reload} />}
          {data && cloudflare && !data.cloudflared && <InstallCloudflared onInstalled={refresh} />}
          {data && !cloudflare && !data.ngrokReady && (
            <p>
              Choose your ngrok.exe and add your authtoken in{" "}
              <Link to="/settings/sharing" className="text-link underline">
                Settings → Sharing with ngrok
              </Link>{" "}
              first.
            </p>
          )}
          {cloudflare && (
            <div className="flex flex-col gap-1">
              <label htmlFor="share-people" className="font-medium">
                Only these people (optional)
              </label>
              <textarea
                id="share-people"
                rows={2}
                value={people}
                onChange={(e) => setPeople(e.target.value)}
                aria-describedby="share-people-hint"
                className="rounded-md border border-border bg-surface px-2 py-1.5 font-mono"
              />
              <p id="share-people-hint" className="text-xs text-fg-muted">
                E-mail addresses, or *@company.com for everyone there. Cloudflare e-mails them a code to sign
                in with. Leave it empty to let anyone with the address in.
              </p>
            </div>
          )}
          {php && (
            <label className="flex items-start gap-2">
              <input
                type="checkbox"
                className="mt-1"
                checked={showErrors}
                onChange={(e) => setShowErrors(e.target.checked)}
              />
              <span>
                Show error details to visitors
                <span className="block text-xs text-fg-muted">
                  Off: Laravel and Symfony show visitors plain error pages. You still see the details on this
                  computer.
                </span>
              </span>
            </label>
          )}
          {data?.notes.map((n) => (
            <p key={n} className="rounded-md bg-warning/15 px-2 py-1">
              {n}
            </p>
          ))}
          <ul className="list-inside list-disc space-y-1">
            <li>
              {cloudflare && people.trim()
                ? "Only the people you listed can open the public address."
                : "Anyone who has the public address can open the site."}
            </li>
            <li>
              Requests go through {cloudflare ? "Cloudflare's" : "ngrok's"} servers. The address is only for
              showing your work.
            </li>
            <li>
              Visitors can&apos;t open developer tools such as Telescope and Horizon, or files such as .env.
            </li>
            <li>Sharing stops after 8 hours, when you click Stop sharing, or when you close Devluma.</li>
          </ul>
        </div>
      }
      rollback="Stop sharing at any time; the public address stops working immediately."
      confirmLabel="Share"
      confirmDisabled={!ready}
      onConfirm={async () => {
        await ipc.startTunnel(site.id, {
          provider,
          allowed: cloudflare ? people.split(/[\s,;]+/).filter(Boolean) : [],
          showErrors: php && showErrors,
        });
        onChanged();
      }}
    />
  );
}

/** Installs the catalog's current cloudflared without leaving the dialog. */
function InstallCloudflared({ onInstalled }: { onInstalled: () => void }) {
  const catalog = useAsync(ipc.listPackages);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const watch = useOperationOutcome((o) => {
    setBusy(false);
    setMessage(o.message);
    if (o.ok) onInstalled();
  });
  const version =
    catalog.status === "success"
      ? catalog.data.packages.find((p) => p.id === CLOUDFLARED)?.versions.find((v) => v.supersededBy === null)
      : undefined;

  const install = async () => {
    if (!version) return;
    setBusy(true);
    setMessage("Installing cloudflared…");
    try {
      const { operationId } = await ipc.installPackage({
        packageId: CLOUDFLARED,
        version: version.version,
        architecture: version.architecture,
      });
      watch({
        operationId,
        pending: "Installing cloudflared…",
        succeeded: "cloudflared is installed.",
        failed: "cloudflared wasn't installed:",
      });
    } catch (e) {
      setBusy(false);
      setMessage(toAppError(e).message);
    }
  };

  if (catalog.status === "success" && !version) {
    return <p>This catalog doesn&apos;t offer cloudflared, Cloudflare&apos;s sharing program. Use ngrok.</p>;
  }
  return (
    <div className="flex flex-col items-start gap-1">
      <p>Cloudflare&apos;s sharing program, cloudflared, isn&apos;t installed yet.</p>
      <Button pending={busy} disabled={!version} onClick={() => void install()}>
        Install cloudflared{version ? ` (${Math.round(version.sizeBytes / 1_000_000)} MB)` : ""}
      </Button>
      {message && (
        <p role="status" className="text-xs">
          {message}
        </p>
      )}
    </div>
  );
}
