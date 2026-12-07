import { ExternalLink } from "lucide-react";
import { useState } from "react";
import { Link } from "react-router";
import { Button } from "../../components/Button";
import { ErrorPanel } from "../../components/ErrorPanel";
import { ipc } from "../../lib/ipc";
import { toAppError, type AppError } from "../../lib/ipc/errors";
import type { DbTool, DbToolChoice, OpenedTool } from "../../types/dto";

/** The database server the tools open: from the Databases page or a project's services. */
export interface DbToolTarget {
  serviceId: string;
  name: string;
  observedState: string;
}

/**
 * Database tools for one server (ADR 0021): open buttons, and what's missing for the rest.
 * Used on the Databases page and on a project's page (its chosen databases).
 */
export function DbToolActions({
  db,
  tools,
  onOpened,
  label = "Open in",
}: {
  db: DbToolTarget;
  tools: DbToolChoice[];
  onOpened: () => void;
  /** Text before the buttons (a project page names the server). */
  label?: string;
}) {
  const [busy, setBusy] = useState<DbTool | null>(null);
  const [error, setError] = useState<AppError | null>(null);
  const [opened, setOpened] = useState<OpenedTool | null>(null);
  const mine = tools.filter((t) => t.serviceId === db.serviceId);
  if (mine.length === 0) return null;
  const available = mine.filter((t) => t.available);
  const missing = mine.filter((t) => !t.available);
  const anyWeb = available.some((t) => t.web);
  const user = mine[0]?.user ?? "the administrator";
  const stopped = db.observedState !== "running";

  const open = (t: DbToolChoice) => {
    setBusy(t.tool);
    setError(null);
    setOpened(null);
    ipc.openDbTool(t.tool, db.serviceId).then(
      (o) => {
        setBusy(null);
        setOpened(o);
        onOpened();
      },
      (e: unknown) => {
        setBusy(null);
        setError(toAppError(e));
      },
    );
  };
  const nameOf = (tool: DbTool) => mine.find((t) => t.tool === tool)?.name ?? tool;

  return (
    <div role="group" aria-label={`Database tools for ${db.name}`} className="flex flex-col gap-2">
      {available.length > 0 && (
        <div className="flex flex-wrap items-center gap-2">
          <span className="text-fg-muted">{label}</span>
          {available.map((t) => (
            <Button
              key={t.tool}
              pending={busy === t.tool}
              disabled={busy !== null}
              onClick={() => open(t)}
              aria-label={`Open ${db.name} in ${t.name}`}
            >
              {t.name}
              {t.web && <ExternalLink aria-hidden className="size-3.5" />}
            </Button>
          ))}
        </div>
      )}
      {available.length > 0 && (
        <p className="text-xs text-fg-muted">
          {stopped && "The server is started first. "}
          {anyWeb &&
            `Web tools open in your browser, signed in as ${user} without a password. They answer only on this computer.`}
        </p>
      )}
      {missing.length > 0 && (
        <ul className="flex flex-col gap-0.5 text-xs text-fg-muted">
          {missing.map((t) => (
            <li key={t.tool}>
              <span className="font-medium text-fg">{t.name}:</span> {t.reason}{" "}
              {t.installPackageId && (
                <Link to={`/runtimes/${t.installPackageId}`} className="text-accent hover:underline">
                  Go to {t.installPackageId === "php" ? "PHP" : t.name}
                </Link>
              )}
            </li>
          ))}
        </ul>
      )}
      {opened && (
        <div role="status" className="flex flex-col gap-1 text-xs text-fg-muted">
          <p>
            {opened.url ? (
              <>
                {nameOf(opened.tool)} is open at <span className="font-mono">{opened.url}</span>
              </>
            ) : (
              `${nameOf(opened.tool)} was opened in a new window.`
            )}
          </p>
          {opened.note && <p className="text-warning">{opened.note}</p>}
        </div>
      )}
      {error && <ErrorPanel error={error} />}
    </div>
  );
}
