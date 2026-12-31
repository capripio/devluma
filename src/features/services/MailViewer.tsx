import { useEffect, useState } from "react";
import { Button } from "../../components/Button";
import { ConfirmChangeDialog } from "../../components/ConfirmChangeDialog";
import { ErrorPanel } from "../../components/ErrorPanel";
import { formatBytes } from "../../lib/format";
import { ipc } from "../../lib/ipc";
import { toAppError } from "../../lib/ipc/errors";
import { useAsync } from "../../lib/useAsync";
import type { MailMessage, MailSummary, ServiceView } from "../../types/dto";

const REFRESH_MS = 4000;

/** Mail the apps on this computer sent, read from the running Mailpit service. */
export function MailViewer({ service }: { service: ServiceView }) {
  if (service.observedState !== "running" && service.observedState !== "degraded") {
    return <p className="text-sm text-fg-muted">Start {service.instanceName} to read its messages.</p>;
  }
  return <Inbox service={service} />;
}

function Inbox({ service }: { service: ServiceView }) {
  const mail = useAsync(() => ipc.listMail(service.id));
  const [inbox, setInbox] = useState("");
  const [selected, setSelected] = useState<string | null>(null);
  const [deleting, setDeleting] = useState<MailSummary[] | null>(null);
  const { refresh } = mail;

  useEffect(() => {
    const timer = window.setInterval(() => {
      if (!document.hidden) refresh();
    }, REFRESH_MS);
    return () => window.clearInterval(timer);
  }, [refresh]);

  if (mail.status === "error") return <ErrorPanel error={mail.error} onRetry={mail.reload} />;
  if (mail.status !== "success") return <p role="status">Reading messages…</p>;
  const { total, messages } = mail.data;
  if (messages.length === 0) {
    return (
      <p className="text-sm text-fg-muted">
        No mail yet. Use the .env settings on the Overview tab and send one from your app; nothing reaches
        real recipients.
      </p>
    );
  }
  const inboxes = [...new Set(messages.flatMap((m) => (m.inbox ? [m.inbox] : [])))].sort();
  const shown = inbox ? messages.filter((m) => m.inbox === inbox) : messages;
  const current = shown.find((m) => m.id === selected);

  return (
    <div className="flex flex-col gap-3 text-sm">
      <div className="flex flex-wrap items-end gap-3">
        {inboxes.length > 0 && (
          <label className="flex flex-col gap-1">
            Inbox
            <select
              value={inbox}
              onChange={(e) => setInbox(e.target.value)}
              className="rounded border border-border bg-surface px-2 py-1"
            >
              <option value="">All mail</option>
              {inboxes.map((i) => (
                <option key={i}>{i}</option>
              ))}
            </select>
          </label>
        )}
        <Button disabled={shown.length === 0} onClick={() => setDeleting(shown)}>
          Delete {shown.length === 1 ? "this message" : `these ${shown.length} messages`}
        </Button>
        {total > messages.length && (
          <p className="text-fg-muted">
            The newest {messages.length} of {total} messages.
          </p>
        )}
      </div>
      <p className="text-xs text-fg-muted">
        For one inbox per app, set <span className="font-mono">MAIL_USERNAME</span> to the app&apos;s name in
        its .env, with any password.
      </p>
      <ul
        aria-label="Messages"
        className="max-h-80 divide-y divide-border overflow-auto rounded-md border border-border"
      >
        {shown.map((m) => (
          <li key={m.id}>
            <button
              type="button"
              aria-pressed={m.id === selected}
              onClick={() => setSelected(m.id)}
              className="flex w-full flex-col px-3 py-2 text-left hover:bg-surface-raised aria-pressed:bg-surface-raised"
            >
              <span className="flex w-full flex-wrap justify-between gap-x-3">
                <span className={m.read ? "" : "font-semibold"}>{m.subject || "(no subject)"}</span>
                <span className="text-xs text-fg-muted">{new Date(m.receivedAt).toLocaleString()}</span>
              </span>
              <span className="text-xs text-fg-muted">
                {!m.read && "Unread · "}
                {m.from} to {m.to.join(", ") || "nobody"}
                {m.inbox && ` · ${m.inbox}`}
                {m.attachments > 0 && ` · ${m.attachments} attached`}
              </span>
            </button>
          </li>
        ))}
      </ul>
      {current && <Message key={current.id} serviceId={service.id} summary={current} onOpened={refresh} />}
      {deleting && (
        <ConfirmChangeDialog
          open
          destructive
          onOpenChange={(o) => !o && setDeleting(null)}
          title={deleting.length === 1 ? "Delete this message?" : `Delete ${deleting.length} messages?`}
          target={inbox ? `${service.instanceName}: ${inbox}` : service.instanceName}
          impact="They are deleted from Mailpit for good. Messages that arrive meanwhile are kept."
          confirmLabel="Delete"
          onConfirm={async () => {
            await ipc.deleteMail(
              service.id,
              deleting.map((m) => m.id),
            );
            setSelected(null);
            refresh();
          }}
        />
      )}
    </div>
  );
}

type View = "html" | "text" | "raw";
const VIEW_LABELS: Record<View, string> = { html: "HTML", text: "Text", raw: "Source" };

function Message({
  serviceId,
  summary,
  onOpened,
}: {
  serviceId: string;
  summary: MailSummary;
  onOpened: () => void;
}) {
  const message = useAsync(async () => {
    const m = await ipc.getMail(serviceId, summary.id);
    onOpened();
    return m;
  });
  const [chosen, setChosen] = useState<View | null>(null);
  if (message.status === "error") return <ErrorPanel error={message.error} onRetry={message.reload} />;
  if (message.status !== "success") return <p role="status">Opening the message…</p>;
  const m = message.data;
  const views: View[] = m.html ? ["html", "text", "raw"] : ["text", "raw"];
  const view = chosen ?? (m.html ? "html" : "text");
  const title = summary.subject || "(no subject)";
  return (
    <section aria-label={title} className="flex flex-col gap-3 rounded-md border border-border p-4">
      <h2 className="font-semibold">{title}</h2>
      <div role="group" aria-label="View" className="flex gap-2">
        {views.map((v) => (
          <Button
            key={v}
            variant={v === view ? "primary" : "secondary"}
            aria-pressed={v === view}
            onClick={() => setChosen(v)}
          >
            {VIEW_LABELS[v]}
          </Button>
        ))}
      </div>
      {view === "html" ? (
        <>
          {/* No scripts, forms, links or pop-ups (sandbox); nothing is loaded from the
              internet (the app's CSP, which srcdoc frames inherit). */}
          <iframe
            title={`Message: ${title}`}
            sandbox=""
            // Links would open a new window, which the sandbox blocks; without this they
            // would replace the message with an error page.
            srcDoc={`<base target="_blank">${m.html}`}
            className="h-96 w-full rounded border border-border bg-white"
          />
          <p className="text-xs text-fg-muted">
            Scripts, links and pictures from the internet are off here. For those, open Mailpit&apos;s web
            interface.
          </p>
        </>
      ) : (
        <pre className="max-h-96 overflow-auto font-mono text-xs whitespace-pre-wrap">
          {view === "text" ? m.text || "(no text version)" : m.raw}
        </pre>
      )}
      <Attachments serviceId={serviceId} messageId={summary.id} attachments={m.attachments} />
    </section>
  );
}

function Attachments({
  serviceId,
  messageId,
  attachments,
}: {
  serviceId: string;
  messageId: string;
  attachments: MailMessage["attachments"];
}) {
  const [note, setNote] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  if (attachments.length === 0) return null;
  const save = (partId: string) => {
    setSaving(true);
    ipc
      .saveMailAttachment(serviceId, messageId, partId)
      .then(
        (path) => setNote(`Saved to ${path}`),
        (e: unknown) => setNote(toAppError(e).message),
      )
      .finally(() => setSaving(false));
  };
  return (
    <div className="flex flex-col gap-2">
      <h3 className="font-medium">Attachments</h3>
      <ul className="flex flex-col gap-1">
        {attachments.map((a) => (
          <li key={a.partId} className="flex flex-wrap items-center gap-2">
            <span>
              {a.fileName || "unnamed"} <span className="text-fg-muted">({formatBytes(a.sizeBytes)})</span>
            </span>
            <Button
              disabled={saving}
              aria-label={`Save ${a.fileName || "unnamed"} to Downloads`}
              onClick={() => save(a.partId)}
            >
              Save to Downloads
            </Button>
          </li>
        ))}
      </ul>
      {note && (
        <p role="status" className="break-all text-fg-muted">
          {note}
        </p>
      )}
    </div>
  );
}
