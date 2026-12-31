import { CopyButton } from "./CopyButton";

/** `.env` lines to copy into a project. Devluma never edits a project's `.env` itself. */
export function EnvLines({ lines, label, hint }: { lines: string; label: string; hint?: string }) {
  return (
    <details className="text-sm">
      <summary className="cursor-pointer self-start rounded font-medium text-accent hover:underline">
        Laravel .env settings
      </summary>
      <div className="mt-2 flex flex-col gap-1">
        <div className="flex items-start justify-between gap-2 rounded-md bg-surface-sunken p-3">
          <pre className="overflow-x-auto font-mono text-xs">{lines}</pre>
          <CopyButton value={lines} label={label} />
        </div>
        {hint && <p className="text-xs text-fg-muted">{hint}</p>}
      </div>
    </details>
  );
}
