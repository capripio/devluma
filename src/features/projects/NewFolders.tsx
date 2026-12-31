import { useEffect, useState } from "react";
import { useOnOperationsSettled, useOperationOutcome } from "../../app/operations";
import { Button } from "../../components/Button";
import { ipc } from "../../lib/ipc";
import { toAppError } from "../../lib/ipc/errors";
import { useAsync } from "../../lib/useAsync";
import type { ServiceView } from "../../types/dto";

const CHECK_EVERY_MS = 10_000;

/** Folders that appeared in `www`, and a way to give them all a site at once (ADR 0029). */
export function NewFolders({ services }: { services: ServiceView[] }) {
  const folders = useAsync(ipc.listUnaddedFolders);
  const httpsDefault = useAsync(() =>
    ipc.getPreferences().then(
      (p) => p.suffixAdvice.httpsSupported,
      () => true,
    ),
  );
  const { refresh } = folders;
  useEffect(() => {
    const check = () => {
      if (document.visibilityState === "visible") refresh();
    };
    const timer = setInterval(check, CHECK_EVERY_MS);
    window.addEventListener("focus", check);
    return () => {
      clearInterval(timer);
      window.removeEventListener("focus", check);
    };
  }, [refresh]);
  useOnOperationsSettled(() => true, refresh);

  // Folders are chosen unless the user unticks them, so new ones join in.
  const [skipped, setSkipped] = useState<ReadonlySet<string>>(new Set());
  const [webChoice, setWebChoice] = useState<string | null>(null);
  const [httpsChoice, setHttpsChoice] = useState<boolean | null>(null);
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState<{ message: string; failed: boolean } | null>(null);
  const watch = useOperationOutcome((o) => {
    setBusy(false);
    setNote({ message: o.message, failed: !o.ok });
  });

  const list = folders.status === "success" ? folders.data : [];
  const webServers = services.filter((s) => s.role === "web_server");
  const web =
    webServers.find((s) => s.id === webChoice) ??
    webServers.find((s) => s.observedState === "running") ??
    webServers[0];
  const https = httpsChoice ?? (httpsDefault.status === "success" && httpsDefault.data);
  const chosen = list.filter((f) => !f.problem && !skipped.has(f.folder)).map((f) => f.folder);

  const add = async () => {
    if (!web || busy) return;
    const what = chosen.length === 1 ? "1 site" : `${chosen.length} sites`;
    setBusy(true);
    setNote({ message: `Creating ${what}…`, failed: false });
    try {
      const { operationId } = await ipc.addFolderSites({
        folders: chosen,
        webServerServiceId: web.id,
        https,
      });
      watch({
        operationId,
        pending: `Creating ${what}…`,
        succeeded: `Created ${what}.`,
        failed: "Not everything worked:",
      });
    } catch (e) {
      setBusy(false);
      setNote({ message: toAppError(e).message, failed: true });
    }
  };

  const result = note && (
    <p
      role={note.failed ? "alert" : undefined}
      aria-live="polite"
      className={`text-sm ${note.failed ? "text-danger" : "text-fg-muted"}`}
    >
      {note.message}
    </p>
  );
  if (list.length === 0) return result;
  return (
    <section
      aria-labelledby="new-folders-heading"
      className="flex flex-col gap-3 rounded-md border border-border p-4 text-sm"
    >
      <div>
        <h2 id="new-folders-heading" className="font-semibold">
          New folders in www
        </h2>
        <p className="text-fg-muted">
          These aren&apos;t projects yet. Devluma can add them and give each one a site.
        </p>
      </div>
      <ul className="flex flex-col gap-1.5">
        {list.map((f) => (
          <li key={f.folder}>
            <label className="flex items-baseline gap-2">
              <input
                type="checkbox"
                checked={chosen.includes(f.folder)}
                disabled={busy || f.problem !== null}
                onChange={(e) => {
                  const next = new Set(skipped);
                  if (e.target.checked) next.delete(f.folder);
                  else next.add(f.folder);
                  setSkipped(next);
                }}
              />
              <span>
                <span className="font-medium">{f.folder}</span>{" "}
                <span className="text-fg-muted">
                  {f.label}
                  {!f.problem && (
                    <>
                      {" → "}
                      <span className="font-mono">{f.domain}</span>
                    </>
                  )}
                </span>
                {f.problem && <span className="block text-xs text-fg-muted">{f.problem}</span>}
              </span>
            </label>
          </li>
        ))}
      </ul>
      {web ? (
        <div className="flex flex-wrap items-center gap-4">
          <label className="flex items-center gap-2">
            <span className="text-fg-muted">Web server</span>
            <select
              value={web.id}
              onChange={(e) => setWebChoice(e.target.value)}
              disabled={busy}
              className="rounded-md border border-border bg-surface px-2 py-1.5"
            >
              {webServers.map((w) => (
                <option key={w.id} value={w.id}>
                  {w.instanceName}
                </option>
              ))}
            </select>
          </label>
          <label className="flex items-center gap-2">
            <input
              type="checkbox"
              checked={https}
              disabled={busy}
              onChange={(e) => setHttpsChoice(e.target.checked)}
            />
            HTTPS
          </label>
          <Button variant="primary" onClick={add} pending={busy} disabled={chosen.length === 0}>
            {chosen.length === 1 ? "Create site" : `Create ${chosen.length} sites`}
          </Button>
          <span className="text-xs text-fg-muted">
            Adds their names to the Windows hosts file, so Windows may ask for approval once. Node.js projects
            start their dev or start script.
          </span>
        </div>
      ) : (
        <p className="text-fg-muted">Add a web server on the Services page first.</p>
      )}
      {result}
    </section>
  );
}
