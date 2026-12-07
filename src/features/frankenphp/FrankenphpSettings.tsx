import { useState, type FormEvent } from "react";
import { Link } from "react-router";
import { isActive, useOnOperationsSettled, useOperations } from "../../app/operations";
import { Button } from "../../components/Button";
import { ErrorPanel } from "../../components/ErrorPanel";
import { ipc } from "../../lib/ipc";
import { toAppError, type AppError } from "../../lib/ipc/errors";
import { useAsync } from "../../lib/useAsync";
import type { FrankenphpStatus } from "../../types/dto";

const input = "rounded-md border border-border bg-surface px-2 py-1.5";

const DOWNLOAD_OPERATION = "install_frankenphp";

/**
 * Settings → FrankenPHP (ADR 0019): one-click download of the latest release, accepted only
 * when its GitHub build attestation verifies, or the user's own frankenphp.exe.
 */
export function FrankenphpSettings() {
  const status = useAsync(ipc.getFrankenphpStatus);
  useOnOperationsSettled((op) => op.operationType === DOWNLOAD_OPERATION, status.refresh);
  return (
    <section
      aria-labelledby="frankenphp-heading"
      className="flex flex-col gap-3 rounded-md border border-border p-4 text-sm"
    >
      <h2 id="frankenphp-heading" className="font-semibold">
        FrankenPHP
      </h2>
      <p className="text-pretty text-fg-muted">
        FrankenPHP is a web server with PHP built in. FrankenPHP rebuilds its Windows release every day, so
        there&apos;s no fixed checksum for it. Devluma downloads the latest release and installs it only if
        GitHub&apos;s signed build record proves the zip was built by FrankenPHP&apos;s own release workflow.
        You can also use a frankenphp.exe you unzipped yourself.
      </p>
      {status.status === "pending" && <p role="status">Checking FrankenPHP…</p>}
      {status.status === "error" && <ErrorPanel error={status.error} onRetry={status.reload} />}
      {status.status === "success" && <FrankenphpForm status={status.data} onChanged={status.refresh} />}
    </section>
  );
}

function FrankenphpForm({ status, onChanged }: { status: FrankenphpStatus; onChanged: () => void }) {
  const [path, setPath] = useState("");
  const [busy, setBusy] = useState<"path" | "remove" | null>(null);
  const [error, setError] = useState<AppError | null>(null);

  const run = async (kind: "path" | "remove", action: () => Promise<unknown>) => {
    setBusy(kind);
    setError(null);
    try {
      await action();
      if (kind === "path") setPath("");
      onChanged();
    } catch (e) {
      setError(toAppError(e));
    } finally {
      setBusy(null);
    }
  };

  const choosePath = (e: FormEvent) => {
    e.preventDefault();
    void run("path", () => ipc.setFrankenphpPath(path.trim()));
  };

  return (
    <>
      <DownloadRow status={status} disabled={busy !== null} />
      <dl className="grid grid-cols-[auto_1fr] gap-x-6 gap-y-1">
        <dt className="text-fg-muted">frankenphp.exe</dt>
        <dd className="font-mono break-all">{status.path ?? "Not chosen"}</dd>
        {status.path && (
          <>
            <dt className="text-fg-muted">Source</dt>
            <dd>
              {status.verifiedDownload
                ? "Downloaded by Devluma, build attestation verified"
                : "Your own copy (not verified by Devluma)"}
            </dd>
          </>
        )}
        {status.version && (
          <>
            <dt className="text-fg-muted">Versions</dt>
            <dd>
              FrankenPHP {status.version} with PHP {status.phpVersion}
            </dd>
          </>
        )}
        {status.path && (
          <>
            <dt className="text-fg-muted">Used by</dt>
            <dd>{status.services.length > 0 ? status.services.join(", ") : "No services yet"}</dd>
          </>
        )}
      </dl>
      {status.problem && <p className="text-warning">{status.problem}</p>}
      {status.installationId && !status.problem && status.services.length === 0 && (
        <p>
          Create a FrankenPHP service on the{" "}
          <Link to="/services" className="text-accent hover:underline">
            Services
          </Link>{" "}
          page, then use it for sites. Sites served by FrankenPHP use its built-in PHP, not the project&apos;s
          PHP version.
        </p>
      )}

      {status.detected.length > 0 && (
        <div className="flex flex-col gap-1">
          <span className="text-fg-muted">Found on this computer:</span>
          <ul className="flex flex-col gap-1">
            {status.detected.map((d) => (
              <li key={d} className="flex flex-wrap items-center gap-2">
                <span className="font-mono break-all">{d}</span>
                {d !== status.path && (
                  <Button
                    pending={busy === "path"}
                    disabled={busy !== null}
                    onClick={() => void run("path", () => ipc.setFrankenphpPath(d))}
                    aria-label={`Use ${d}`}
                  >
                    Use this
                  </Button>
                )}
              </li>
            ))}
          </ul>
        </div>
      )}

      <form
        onSubmit={choosePath}
        aria-label="Choose frankenphp.exe"
        className="flex flex-wrap items-end gap-2"
      >
        <label className="flex min-w-72 flex-1 flex-col gap-1">
          <span className="text-fg-muted">Or use your own: path to frankenphp.exe</span>
          <input
            required
            value={path}
            onChange={(e) => setPath(e.target.value)}
            placeholder={String.raw`C:\Tools\frankenphp\frankenphp.exe`}
            className={`${input} font-mono`}
          />
        </label>
        <Button type="submit" pending={busy === "path"} disabled={busy !== null}>
          Use this frankenphp.exe
        </Button>
        {status.path && (
          <Button
            pending={busy === "remove"}
            disabled={busy !== null || status.services.length > 0}
            onClick={() => void run("remove", ipc.removeFrankenphp)}
          >
            Forget FrankenPHP
          </Button>
        )}
      </form>
      {status.path && status.services.length > 0 && (
        <p className="text-xs text-fg-muted">Remove its services first to forget it.</p>
      )}
      {error && <ErrorPanel error={error} />}
    </>
  );
}

/** "Download latest": one operation (download → attestation → extract → check), with progress. */
function DownloadRow({ status, disabled }: { status: FrankenphpStatus; disabled: boolean }) {
  const { operations } = useOperations();
  const [started, setStarted] = useState<string | null>(null);
  const [error, setError] = useState<AppError | null>(null);
  const running = operations.find((o) => o.operationType === DOWNLOAD_OPERATION && isActive(o));
  const last = operations.find((o) => o.operationId === started);

  const download = () => {
    setError(null);
    ipc.downloadFrankenphp().then(
      (r) => setStarted(r.operationId),
      (e: unknown) => setError(toAppError(e)),
    );
  };

  const percent =
    running?.current !== undefined && running.total
      ? Math.round((running.current / running.total) * 100)
      : null;
  return (
    <div className="flex flex-col gap-2">
      <div className="flex flex-wrap items-center gap-3">
        <Button
          variant="primary"
          pending={Boolean(running)}
          disabled={disabled || Boolean(running)}
          onClick={download}
        >
          {status.verifiedDownload ? "Update to the latest FrankenPHP" : "Download the latest FrankenPHP"}
        </Button>
        {running && (
          <span role="status" className="text-fg-muted">
            {running.phase ?? "Starting"}
            {percent !== null && ` · ${percent}%`}
          </span>
        )}
      </div>
      {!running && last?.status === "succeeded" && (
        <p role="status" className="text-success">
          FrankenPHP is installed and its build attestation was verified.
        </p>
      )}
      {!running && last?.status === "failed" && (
        <p role="alert" className="text-danger">
          Not installed: {last.safeMessage ?? "the download failed."} Nothing was changed.
        </p>
      )}
      {error && <ErrorPanel error={error} />}
    </div>
  );
}
