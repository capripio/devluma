import { Globe, Pencil, RefreshCw, Share2, Stethoscope, Trash2 } from "lucide-react";
import { useState } from "react";
import { useOnOperationsSettled, useOperationOutcome, useOperations } from "../../app/operations";
import { Button } from "../../components/Button";
import { ConfirmChangeDialog } from "../../components/ConfirmChangeDialog";
import { EmptyState } from "../../components/EmptyState";
import { ErrorPanel } from "../../components/ErrorPanel";
import { PageHeader } from "../../components/PageHeader";
import { ipc } from "../../lib/ipc";
import { toAppError } from "../../lib/ipc/errors";
import { useAsync } from "../../lib/useAsync";
import type { SiteView } from "../../types/dto";
import { MoreMenu } from "../../components/MoreMenu";
import { SharedAddress, ShareConfirmDialog, StopSharingButton } from "../tunnels/ShareSite";
import { DomainSuffixBar } from "./DomainSuffix";
import { SiteForm } from "./SiteForm";
import { LoadingState } from "../../components/LoadingState";

const SITE_OPERATIONS = new Set(["apply_site", "remove_site", "apply_hosts", "change_domain_suffix"]);

export function SitesPage() {
  const sites = useAsync(ipc.listSites);
  const [form, setForm] = useState<{ existing?: SiteView } | null>(null);
  useOnOperationsSettled((op) => SITE_OPERATIONS.has(op.operationType), sites.refresh);
  // A site apply runs in the background: its result is shown here, not only in the tray.
  const [note, setNote] = useState<{ message: string; failed: boolean } | null>(null);
  const watch = useOperationOutcome((o) => setNote({ message: o.message, failed: !o.ok }));

  const addButton = (
    <Button variant="primary" onClick={() => setForm({})} disabled={form !== null}>
      Add site
    </Button>
  );
  return (
    <>
      <PageHeader
        title="Sites & Domains"
        description="Local domains for your projects."
        actions={addButton}
      />
      <DomainSuffixBar />
      {form && (
        <SiteForm
          existing={form.existing}
          onDone={(started) => {
            setForm(null);
            if (started) {
              setNote({ message: started.pending, failed: false });
              watch(started);
            }
          }}
        />
      )}
      {note &&
        (note.failed ? (
          <p role="alert" className="text-sm text-danger">
            {note.message}
          </p>
        ) : (
          <p aria-live="polite" className="text-sm text-fg-muted">
            {note.message}
          </p>
        ))}
      {sites.status === "pending" && <LoadingState label="Loading sites…" shape="table" columns={5} />}
      {sites.status === "error" && <ErrorPanel error={sites.error} onRetry={sites.reload} />}
      {sites.status === "success" &&
        (sites.data.length === 0 ? (
          !form && (
            <EmptyState
              icon={Globe}
              title="No sites yet"
              description="Serve a project at a domain like my-app.test. You see every change before it's applied."
              action={addButton}
            />
          )
        ) : (
          <SitesTable sites={sites.data} onEdit={(s) => setForm({ existing: s })} />
        ))}
    </>
  );
}

function SitesTable({ sites, onEdit }: { sites: SiteView[]; onEdit: (s: SiteView) => void }) {
  const { operations } = useOperations();
  const tunnels = useAsync(ipc.listTunnels);
  const tunnelFor = (s: SiteView) =>
    tunnels.status === "success" ? tunnels.data.find((t) => t.siteId === s.id) : undefined;
  const [removing, setRemoving] = useState<SiteView | null>(null);
  const [sharing, setSharing] = useState<SiteView | null>(null);
  const [notes, setNotes] = useState<Record<string, string>>({});
  const note = (id: string, text: string) => setNotes((n) => ({ ...n, [id]: text }));

  const check = (s: SiteView) => {
    note(s.id, "Checking…");
    ipc.checkSite(s.id).then(
      (r) => note(s.id, r.message),
      (e: unknown) => note(s.id, toAppError(e).message),
    );
  };
  const open = (s: SiteView) => {
    ipc.openSite(s.id).then(
      (url) => note(s.id, `Opened ${url} in your browser.`),
      (e: unknown) => note(s.id, toAppError(e).message),
    );
  };
  const lastFailure = (s: SiteView) => {
    const op = operations.find((o) => o.targetId === s.id && o.operationType !== "remove_site");
    return op?.status === "failed" ? op.safeMessage : undefined;
  };

  return (
    <>
      <div className="overflow-x-auto rounded-md border border-border">
        <table className="w-full text-left text-sm">
          <thead className="bg-surface-raised text-fg-muted">
            <tr>
              {["Site", "Project", "Server", "PHP", "Hosts file", "Actions"].map((h) => (
                <th key={h} scope="col" className="px-3 py-2 font-medium">
                  {h}
                </th>
              ))}
            </tr>
          </thead>
          <tbody className="divide-y divide-border">
            {sites.map((s) => {
              const failure = lastFailure(s);
              return (
                <tr key={s.id} className="align-top">
                  <td className="px-3 py-2">
                    <div className="font-medium">{s.domain}</div>
                    <div className="font-mono text-xs text-fg-muted">{s.url}</div>
                    {s.httpsUrl && <div className="font-mono text-xs text-fg-muted">{s.httpsUrl}</div>}
                    <SharedAddress tunnel={tunnelFor(s)} />
                    {!s.configPresent && (
                      <p className="text-xs text-danger">Configuration file is missing.</p>
                    )}
                    {failure && <p className="mt-1 max-w-md text-xs text-danger">{failure}</p>}
                    {notes[s.id] && (
                      <p aria-live="polite" className="mt-1 text-xs text-fg-muted">
                        {notes[s.id]}
                      </p>
                    )}
                  </td>
                  <td className="px-3 py-2">{s.projectName}</td>
                  <td className="px-3 py-2">
                    {s.webServerName}
                    {!s.webServerRunning && <div className="text-xs text-warning">Not running</div>}
                  </td>
                  <td className="px-3 py-2">
                    {s.embeddedPhp ? `${s.embeddedPhp} (built in)` : (s.phpVersion ?? "—")}
                    {s.phpOutdated && (
                      <div className="text-xs text-warning">Project PHP changed — re-apply to switch</div>
                    )}
                  </td>
                  <td className="px-3 py-2">{s.hostsManaged ? "Managed" : "Not added"}</td>
                  <td className="px-3 py-2">
                    <div className="flex items-start gap-1">
                      <Button onClick={() => open(s)} aria-label={`Open ${s.domain}`}>
                        Open
                      </Button>
                      {tunnelFor(s)?.running && <StopSharingButton site={s} onChanged={tunnels.refresh} />}
                      <MoreMenu
                        label={`More actions for ${s.domain}`}
                        items={[
                          { label: "Edit domain and settings", icon: Pencil, onSelect: () => onEdit(s) },
                          { label: "Check", icon: Stethoscope, onSelect: () => check(s) },
                          { label: "Re-apply", icon: RefreshCw, onSelect: () => onEdit(s) },
                          ...(tunnelFor(s)?.running
                            ? []
                            : [{ label: "Share with ngrok", icon: Share2, onSelect: () => setSharing(s) }]),
                          {
                            label: "Remove",
                            icon: Trash2,
                            destructive: true,
                            onSelect: () => setRemoving(s),
                          },
                        ]}
                      />
                    </div>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
      {sharing && (
        <ShareConfirmDialog site={sharing} onClose={() => setSharing(null)} onChanged={tunnels.refresh} />
      )}
      {removing && (
        <ConfirmChangeDialog
          open
          destructive
          onOpenChange={(o) => !o && setRemoving(null)}
          title={`Remove ${removing.domain}?`}
          target={removing.configPath}
          impact={
            <>
              Deletes this site&apos;s web server configuration
              {removing.hostsManaged
                ? " and its hosts-file entry (Windows may ask for administrator approval)"
                : ""}
              . The project folder isn&apos;t touched.
            </>
          }
          backup="The configuration and hosts file are backed up before they change."
          confirmLabel="Remove site"
          onConfirm={async () => {
            await ipc.removeSite(removing.id);
          }}
        />
      )}
    </>
  );
}
