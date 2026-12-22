import { Circle, CircleCheck, CircleX, LoaderCircle, TriangleAlert } from "lucide-react";
import { useEffect, useState } from "react";
import { Link } from "react-router";
import { isActive, useOperations } from "../../app/operations";
import { Button } from "../../components/Button";
import { CancelOperationButton } from "../../components/CancelOperationButton";
import { CopyButton } from "../../components/CopyButton";
import { ipc } from "../../lib/ipc";
import { useAsync } from "../../lib/useAsync";
import { toAppError } from "../../lib/ipc/errors";
import type { ProjectSetupPlan, ProjectSetupRequest, SiteView } from "../../types/dto";
import { DbToolActions } from "../databases/DbToolActions";
import { terminalOpenedMessage } from "../terminal/terminal";
import { kindInfo } from "./projectKinds";

/** The plan's steps as they happen, then what to do with the new project. */
export function ProjectSetupProgress({
  operationId,
  projectId,
  request,
  plan,
  onBack,
}: {
  operationId: string;
  projectId: string;
  request: ProjectSetupRequest;
  plan: ProjectSetupPlan;
  onBack: () => void;
}) {
  const { operations } = useOperations();
  const op = operations.find((o) => o.operationId === operationId);
  const active = !op || isActive(op);
  const result = useResult(active ? null : projectId);

  if (active || !result) {
    return (
      <div className="flex flex-col items-start gap-4 text-sm">
        <p className="max-w-prose text-fg-muted">
          Setting everything up. You can use other pages meanwhile; this keeps going.
        </p>
        <StepList plan={plan} current={active ? (op?.current ?? 0) : plan.steps.length} phase={op?.phase} />
        {active && <CancelOperationButton operationId={operationId} label="Cancel setting up the project" />}
      </div>
    );
  }
  if (!result.added && op.status !== "succeeded") {
    const cancelled = op.status === "cancelled";
    return (
      <div className="flex flex-col items-start gap-4 text-sm">
        <div
          role="alert"
          className={`flex max-w-3xl gap-3 rounded-md border p-4 ${cancelled ? "border-border" : "border-danger/40 bg-danger-subtle"}`}
        >
          {!cancelled && <CircleX aria-hidden className="mt-0.5 size-5 shrink-0 text-danger" />}
          <div className="flex min-w-0 flex-col gap-1">
            <p className="font-semibold">
              {cancelled
                ? "Cancelled"
                : result.added === null
                  ? "The setup didn't finish"
                  : "The project wasn't added"}
            </p>
            <p className="break-words whitespace-pre-wrap">
              {op.safeMessage ??
                (cancelled
                  ? "No project was added. Tools that finished downloading are kept and used next time."
                  : "Something went wrong.")}
            </p>
          </div>
        </div>
        <Button variant="primary" onClick={onBack}>
          Back to the options
        </Button>
      </div>
    );
  }
  return (
    <Done
      projectId={projectId}
      request={request}
      plan={plan}
      site={result.site}
      serviceIds={result.serviceIds}
      problem={op.status === "succeeded" ? null : (op.safeMessage ?? "Some steps didn't finish.")}
    />
  );
}

/** `added` is null when the project list couldn't be read. */
interface Result {
  added: boolean | null;
  site: SiteView | null;
  serviceIds: string[];
}

/** Whether the project exists now, and its site. A failed setup can still have added it. */
function useResult(projectId: string | null): Result | null {
  const [state, setState] = useState<Result | null>(null);
  useEffect(() => {
    if (!projectId) return;
    let stale = false;
    Promise.all([ipc.listProjects(), ipc.listSites()]).then(
      ([projects, sites]) =>
        !stale &&
        setState({
          added: projects.some((p) => p.id === projectId),
          site: sites.find((s) => s.projectId === projectId) ?? null,
          serviceIds: projects.find((p) => p.id === projectId)?.serviceIds ?? [],
        }),
      () => !stale && setState({ added: null, site: null, serviceIds: [] }),
    );
    return () => {
      stale = true;
    };
  }, [projectId]);
  return state;
}

export function StepList({
  plan,
  current,
  phase,
  failed = [],
}: {
  plan: Pick<ProjectSetupPlan, "steps">;
  current: number;
  phase?: string;
  /** Indexes of steps that failed while the rest carried on. */
  failed?: number[];
}) {
  const running = plan.steps[current];
  return (
    <>
      {/* Read out per step, not for every downloaded megabyte. */}
      <p role="status" className="sr-only">
        {running && `Step ${current + 1} of ${plan.steps.length}: ${running.label}`}
      </p>
      <ol aria-label="Setup steps" className="flex w-full max-w-3xl flex-col gap-1">
        {plan.steps.map((s, i) => {
          const state = failed.includes(i)
            ? "failed"
            : i < current
              ? "done"
              : i === current
                ? "running"
                : "waiting";
          return (
            <li
              key={s.label}
              aria-current={state === "running" ? "step" : undefined}
              className={`flex items-start gap-3 py-1 ${state === "waiting" ? "text-fg-muted" : ""}`}
            >
              {state === "failed" ? (
                <CircleX aria-hidden className="mt-0.5 size-4 shrink-0 text-danger" />
              ) : state === "done" ? (
                <CircleCheck aria-hidden className="mt-0.5 size-4 shrink-0 text-success" />
              ) : state === "running" ? (
                <LoaderCircle
                  aria-hidden
                  className="mt-0.5 size-4 shrink-0 text-accent motion-safe:animate-spin"
                />
              ) : (
                <Circle aria-hidden className="mt-0.5 size-4 shrink-0" />
              )}
              <span className="flex min-w-0 flex-col">
                <span className={state === "running" ? "font-semibold" : ""}>
                  {s.label}
                  {state === "done" && <span className="sr-only"> (done)</span>}
                  {state === "failed" && <span className="text-danger"> (didn&apos;t finish)</span>}
                </span>
                {state === "running" && phase && phase !== s.label && (
                  <span className="text-xs break-words text-fg-muted tabular-nums">{phase}</span>
                )}
                {state === "running" && /^Windows (may ask|asks)/.test(s.detail ?? "") && (
                  <span className="text-xs text-fg-muted">{s.detail}</span>
                )}
              </span>
            </li>
          );
        })}
      </ol>
    </>
  );
}

function Done({
  projectId,
  request,
  plan,
  site,
  serviceIds,
  problem,
}: {
  projectId: string;
  request: ProjectSetupRequest;
  plan: ProjectSetupPlan;
  site: SiteView | null;
  serviceIds: string[];
  problem: string | null;
}) {
  const [note, setNote] = useState<string | null>(null);
  const run = <T,>(action: () => Promise<T>, done: (r: T) => string) => {
    setNote("Opening…");
    action().then(
      (r) => setNote(done(r)),
      (e: unknown) => setNote(toAppError(e).message),
    );
  };
  const terminal = () => run(() => ipc.openProjectTerminal(projectId), terminalOpenedMessage);
  const db = plan.databaseInfo;
  const dbTools = useAsync(ipc.listDbTools);
  const tools =
    dbTools.status === "success"
      ? dbTools.data.filter((t) => t.available && serviceIds.includes(t.serviceId))
      : [];
  // Without a website the terminal is where the work starts.
  const terminalFirst = !site;
  return (
    <div className="flex flex-col items-start gap-5 text-sm">
      {problem ? (
        <div
          role="alert"
          className="flex max-w-3xl gap-3 rounded-md border border-warning/40 bg-warning-subtle p-4"
        >
          <TriangleAlert aria-hidden className="mt-0.5 size-5 shrink-0 text-warning" />
          <div className="flex min-w-0 flex-col gap-1">
            <p className="font-semibold">Added, with something left to fix</p>
            <p className="break-words whitespace-pre-wrap">{problem}</p>
          </div>
        </div>
      ) : (
        <p role="status" className="flex items-center gap-2 font-semibold">
          <CircleCheck aria-hidden className="size-5 text-success" />
          {plan.folderState === "has_files" ? "Added and running." : "Your project is ready."}
        </p>
      )}

      <div className="flex flex-wrap gap-2">
        {site && (
          <Button
            variant="primary"
            onClick={() =>
              run(
                () => ipc.openSite(site.id),
                (url) => `Opened ${url} in your browser.`,
              )
            }
          >
            Open website
          </Button>
        )}
        <Button variant={terminalFirst ? "primary" : "secondary"} onClick={terminal}>
          Open terminal
        </Button>
        <Button
          onClick={() =>
            run(
              () => ipc.openProjectFolder(projectId),
              () => `Opened ${plan.targetPath} in File Explorer.`,
            )
          }
        >
          Open folder
        </Button>
        <Link
          to={`/projects/${projectId}`}
          className={
            "inline-flex min-h-8 items-center rounded border border-border-strong/70 bg-surface-raised px-3 py-1 font-medium transition-colors hover:bg-surface-sunken"
          }
        >
          Go to the project
        </Link>
      </div>
      {note && (
        <p aria-live="polite" className="text-fg-muted">
          {note}
        </p>
      )}

      <section aria-labelledby="next-heading" className="flex max-w-prose flex-col gap-1">
        <h2 id="next-heading" className="font-semibold">
          What to do next
        </h2>
        <p>{plan.folderState === "has_files" ? existingNext(plan) : kindInfo(request.kind).next}</p>
      </section>

      {db && (
        <section aria-labelledby="db-heading" className="flex flex-col gap-2">
          <h2 id="db-heading" className="font-semibold">
            {request.kind === "wordpress"
              ? "Its database (already connected)"
              : "Connect your code to the database"}
          </h2>
          <dl className="grid grid-cols-[6rem_auto] items-center gap-x-4 gap-y-1">
            <Fact label="Type" value={db.engine} />
            <Fact label="Host" value={db.host} copy />
            {db.port !== null && <Fact label="Port" value={String(db.port)} copy />}
            {db.name && <Fact label="Database" value={db.name} copy />}
            {db.user && <Fact label="User" value={db.user} copy />}
            {db.user && <Fact label="Password" value="none (leave it empty)" />}
          </dl>
          {db && tools[0] && (
            <DbToolActions
              db={{ serviceId: tools[0].serviceId, name: db.engine, observedState: "running" }}
              tools={tools}
              onOpened={dbTools.refresh}
              label="Open it in"
            />
          )}
        </section>
      )}

      <Link to="/projects" className="text-accent hover:underline">
        See all projects
      </Link>
    </div>
  );
}

function existingNext(plan: ProjectSetupPlan): string {
  const settings = plan.databaseInfo ? " Check that its database settings match the details below." : "";
  return plan.detected === "Laravel" || plan.detected === "Symfony"
    ? `If its vendor folder is missing, install its packages with Composer on the project's page.${settings}`
    : `Open it and check that it works.${settings}`;
}

function Fact({ label, value, copy }: { label: string; value: string; copy?: boolean }) {
  return (
    <>
      <dt className="text-fg-muted">{label}</dt>
      <dd className="flex items-center gap-1">
        <span className="font-mono text-xs select-all">{value}</span>
        {copy && <CopyButton value={value} label={label.toLowerCase()} />}
      </dd>
    </>
  );
}
