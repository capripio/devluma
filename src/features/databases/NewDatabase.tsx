import { useState, type FormEvent } from "react";
import { Button } from "../../components/Button";
import { ErrorPanel } from "../../components/ErrorPanel";
import { ipc } from "../../lib/ipc";
import { toAppError, type AppError } from "../../lib/ipc/errors";
import type { DatabaseServiceView } from "../../types/dto";

/** Creates an empty database on a running server. The backend checks the name. */
export function NewDatabase({
  db,
  running,
  onCreated,
}: {
  db: DatabaseServiceView;
  running: boolean;
  onCreated: (name: string) => void;
}) {
  const [name, setName] = useState("");
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<AppError | null>(null);
  const [created, setCreated] = useState<string | null>(null);
  const wanted = name.trim();

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    if (!wanted || pending) return;
    setPending(true);
    setError(null);
    setCreated(null);
    try {
      await ipc.createDatabase(db.serviceId, wanted);
      setCreated(wanted);
      setName("");
      onCreated(wanted);
    } catch (err) {
      setError(toAppError(err));
    } finally {
      setPending(false);
    }
  };

  return (
    <form onSubmit={submit} aria-label={`New database on ${db.name}`} className="flex flex-col gap-2">
      <div className="flex flex-wrap items-end gap-3">
        <label className="flex flex-col gap-1">
          <span className="text-fg-muted">New database</span>
          <input
            value={name}
            onChange={(e) => setName(e.target.value)}
            disabled={!running || pending}
            placeholder={running ? "my_app" : "Start the server"}
            maxLength={63}
            spellCheck={false}
            autoComplete="off"
            className="rounded-md border border-border bg-surface px-2 py-1.5 font-mono"
          />
        </label>
        <Button type="submit" pending={pending} disabled={!running || !wanted}>
          Create database
        </Button>
      </div>
      {created && (
        <p role="status" className="text-xs text-fg-muted">
          Created {created}.
        </p>
      )}
      {error && <ErrorPanel error={error} />}
    </form>
  );
}
