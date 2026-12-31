import { ChevronUp, CircleAlert, CircleCheck, ListChecks } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { Link } from "react-router";
import { OperationTray } from "../components/OperationTray";
import { useScheduledJobs } from "../features/scheduler/useScheduledJobs";
import { useHealth } from "../features/health/useHealth";
import { useServices } from "../features/services/useServices";
import { ipc } from "../lib/ipc";
import { useAsync } from "../lib/useAsync";
import { describeOperationType, isActive, needsRecovery, useOperations } from "./operations";

const TRAY_ID = "operation-tray";

/** Bottom bar: stack health, the running operation, the operations flyout and the version. */
export function StatusBar() {
  const { operations } = useOperations();
  const active = operations.filter(isActive);
  const recoveryCount = operations.filter(needsRecovery).length;
  const current = active[0];
  const [trayOpen, setTrayOpen] = useState(false);
  const toggleRef = useRef<HTMLButtonElement>(null);
  const info = useAsync(ipc.getAppInfo);

  useEffect(() => {
    if (!trayOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setTrayOpen(false);
        toggleRef.current?.focus();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [trayOpen]);

  return (
    <footer className="relative flex h-7 shrink-0 items-center gap-4 border-t border-border bg-surface-sunken px-3 text-xs text-fg-muted">
      <StackHealth />
      <FailedJobs />
      {current && (
        <span className="flex min-w-0 items-center gap-2">
          <span className="truncate">
            {describeOperationType(current.operationType)}
            {current.phase ? `: ${current.phase}` : ""}
          </span>
          {current.total !== undefined && current.current !== undefined && (
            <progress
              className="w-24"
              max={current.total}
              value={current.current}
              aria-label={`Progress for ${describeOperationType(current.operationType)}`}
            />
          )}
        </span>
      )}
      <span className="ml-auto flex items-center gap-3">
        <button
          ref={toggleRef}
          type="button"
          aria-expanded={trayOpen}
          aria-controls={TRAY_ID}
          onClick={() => setTrayOpen((o) => !o)}
          className="inline-flex h-6 items-center gap-1.5 rounded px-2 text-fg transition-colors hover:bg-surface-raised active:bg-border/60"
        >
          <ListChecks aria-hidden className="size-3.5" />
          Operations
          {active.length > 0 && (
            <span className="rounded-full bg-accent px-1.5 text-accent-fg">
              {active.length}
              <span className="sr-only"> active</span>
            </span>
          )}
          {recoveryCount > 0 && (
            <span className="rounded-full bg-warning-subtle px-1.5 text-warning">
              {recoveryCount} need{recoveryCount === 1 ? "s" : ""} recovery
            </span>
          )}
          <ChevronUp
            aria-hidden
            className={`size-3.5 transition-transform ${trayOpen ? "" : "rotate-180"}`}
          />
        </button>
        {info.status === "success" && (
          <span className="font-mono">
            Devluma {info.data.version}
            {info.data.debugBuild && " (debug)"}
          </span>
        )}
      </span>
      <div
        className={`absolute right-2 bottom-full mb-1 w-[min(44rem,calc(100vw-1rem))] overflow-hidden rounded-md border border-border-strong bg-surface-raised shadow-[0_12px_32px_-8px_rgb(0_0_0/0.45)] ${trayOpen ? "" : "hidden"}`}
      >
        <OperationTray id={TRAY_ID} hidden={!trayOpen} />
      </div>
    </footer>
  );
}

/** "4 of 5 services running", plus a link to whatever needs attention. */
function StackHealth() {
  const services = useServices();
  const health = useHealth();
  const list = services.status === "success" ? services.data : [];
  const problems = health?.problems ?? [];
  if (list.length === 0 && problems.length === 0) return null;
  const running = list.filter((s) => s.observedState === "running").length;
  return (
    <span className="flex items-center gap-3">
      {list.length > 0 && (
        <span className="flex items-center gap-1.5">
          <CircleCheck
            aria-hidden
            className={`size-3.5 ${health?.level === "ok" ? "text-success" : "text-fg-muted"}`}
          />
          {running} of {list.length} service{list.length === 1 ? "" : "s"} running
        </span>
      )}
      {problems.length > 0 && (
        <Link
          // One problem: straight to its page. More: the Overview lists them.
          to={problems.length === 1 && problems[0] ? problems[0].page : "/"}
          title={problems.map((p) => p.message).join("\n")}
          className={`flex items-center gap-1.5 rounded px-1 font-semibold hover:underline ${health?.level === "down" ? "text-danger" : "text-warning"}`}
        >
          <CircleAlert aria-hidden className="size-3.5" />
          {problems.length === 1 ? "Needs attention" : `${problems.length} problems need attention`}
        </Link>
      )}
    </span>
  );
}

/** Scheduled jobs whose last run failed (ADR 0017). */
function FailedJobs() {
  const jobs = useScheduledJobs();
  if (jobs.status !== "success") return null;
  const failed = jobs.data.filter((j) => j.status === "failed");
  if (failed.length === 0) return null;
  return (
    <Link
      to={failed.length === 1 && failed[0] ? `/scheduler/${failed[0].id}` : "/scheduler"}
      className="flex items-center gap-1.5 rounded px-1 font-semibold text-danger hover:underline"
    >
      <CircleAlert aria-hidden className="size-3.5" />
      {failed.length} job{failed.length === 1 ? "" : "s"} failed
    </Link>
  );
}
