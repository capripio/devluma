import { Download, ExternalLink, FolderOpen, ListChecks, Plus, RotateCw, Square, Trash2 } from "lucide-react";
import { useEffect, useState } from "react";
import { Link, useNavigate } from "react-router";
import { Commands } from "../../app/commandBar";
import { useOnOperationsSettled, useOperationOutcome, type WatchedOperation } from "../../app/operations";
import { Button } from "../../components/Button";
import { ConfirmChangeDialog } from "../../components/ConfirmChangeDialog";
import { CopyButton } from "../../components/CopyButton";
import { MoreMenu } from "../../components/MoreMenu";
import { PageHeader } from "../../components/PageHeader";
import { ipc } from "../../lib/ipc";
import { toAppError, type AppError } from "../../lib/ipc/errors";
import { useAsync } from "../../lib/useAsync";
import type { ProjectView, ServiceView, SiteView, SwitchRequest } from "../../types/dto";
import { DbToolActions } from "../databases/DbToolActions";
import { RuntimeSwitchDialog } from "../runtimes/RuntimeSwitchDialog";
import { SiteForm } from "../sites/SiteForm";
import { terminalOpenedMessage } from "../terminal/terminal";
import { SharedAddress, StopSharingButton } from "../tunnels/ShareSite";
import { ChooseServicesForm, ProjectServiceList, startAllSummary, stopAllSummary } from "./ProjectServices";
import { ComposerRow } from "./ComposerRow";
import { ExtensionsRow } from "./ExtensionsRow";
import { LaravelLog } from "./LaravelLog";
import { RestorePoints } from "./RestorePoints";
import { Worktrees } from "./Worktrees";
import { WebAppInstaller } from "./WebAppInstaller";

/** Service states with a process (as `ServiceState::is_live`). */
const LIVE = new Set(["starting", "running", "degraded", "stopping"]);

/** Projects Composer is offered for (composer.json alone counts as "php"). */
const PHP_KINDS = new Set(["laravel", "symfony", "wordpress", "php"]);

/** Inline text action inside the fact list ("Change", "Choose", "Add site"). */
const linkButton = "text-sm text-accent hover:underline disabled:opacity-60";

/** One project: where it lives, its website, runtimes and services, and what you can do with it. */
export function ProjectDetail({
  project: p,
  sites,
  services,
  otherProjects = [],
  onChanged,
}: {
  project: ProjectView;
  sites: SiteView[];
  services: ServiceView[];
  /** The other projects, to say which of them a "Stop all" also affects. */
  otherProjects?: ProjectView[];
  onChanged: () => void;
}) {
  const navigate = useNavigate();
  const [panel, setPanel] = useState<"services" | "site" | "app" | null>(null);
  // Site whose web root is being changed (the site form, re-applying that site).
  const [editingSite, setEditingSite] = useState<SiteView | null>(null);
  const [changing, setChanging] = useState<string | null>(null);
  const [removing, setRemoving] = useState(false);
  const [confirmStop, setConfirmStop] = useState(false);
  // Result of the last action, read out politely.
  const [note, setNote] = useState<{
    message?: string;
    problems?: string[];
    error?: AppError;
    /** A background operation that failed (its own message included). */
    failed?: string;
  } | null>(null);
  // Site applies run in the background; their result is shown here, not only in the tray.
  const watchSite = useOperationOutcome((o) => {
    setNote(o.ok ? { message: o.message } : { failed: o.message });
    onChanged();
  });
  const siteDone = (started?: WatchedOperation) => {
    if (!started) return;
    setNote({ message: started.pending });
    watchSite(started);
  };

  const report = <T,>(pending: string, run: () => Promise<T>, done: (r: T) => typeof note) => {
    setNote({ message: pending });
    run().then(
      (r) => setNote(done(r)),
      (e: unknown) => setNote({ error: toAppError(e) }),
    );
  };
  const startAll = () => report("Starting…", () => ipc.startProjectServices(p.id), startAllSummary);
  const restartAll = () => report("Restarting…", () => ipc.restartProjectServices(p.id), startAllSummary);
  const stopAll = () => report("Stopping…", () => ipc.stopProjectServices(p.id), stopAllSummary);
  // What "Stop all" would stop, and which other projects use those services too.
  const running = services.filter((s) => p.startServiceIds.includes(s.id) && LIVE.has(s.observedState));
  const sharedWith = otherProjects.filter((o) =>
    o.startServiceIds.some((id) => running.some((s) => s.id === id)),
  );
  const requestStop = () => (sharedWith.length > 0 ? setConfirmStop(true) : stopAll());
  const openTerminal = () =>
    report(
      "Opening…",
      () => ipc.openProjectTerminal(p.id),
      (r) => ({ message: terminalOpenedMessage(r) }),
    );
  const openFolder = () =>
    report(
      "Opening…",
      () => ipc.openProjectFolder(p.id),
      () => ({ message: `Opened ${p.rootPath} in File Explorer.` }),
    );
  // Database tools for the databases this project uses (ADR 0021).
  const dbTools = useAsync(ipc.listDbTools);
  useOnOperationsSettled(
    (op) =>
      [
        "open_db_tool",
        "start_service",
        "stop_service",
        "install_package",
        "uninstall_package",
        "change_version",
      ].includes(op.operationType),
    dbTools.refresh,
  );
  const toolChoices = dbTools.status === "success" ? dbTools.data : [];
  const projectDbs = services.filter(
    (s) => p.serviceIds.includes(s.id) && toolChoices.some((t) => t.serviceId === s.id),
  );

  // Tunnels (started from the Sites page): the public address shows with the site.
  const tunnels = useAsync(ipc.listTunnels);
  const tunnelFor = (s: SiteView) =>
    tunnels.status === "success" ? tunnels.data.find((t) => t.siteId === s.id) : undefined;
  // The address is reported a moment after it starts: check again until it's there.
  const waitingForAddress =
    tunnels.status === "success" &&
    tunnels.data.some((t) => t.running && !t.publicUrl && sites.some((s) => s.id === t.siteId));
  const refreshTunnels = tunnels.refresh;
  useEffect(() => {
    if (!waitingForAddress) return;
    const timer = setInterval(refreshTunnels, 2000);
    return () => clearInterval(timer);
  }, [waitingForAddress, refreshTunnels]);

  const openSite = (s: SiteView) =>
    report(
      "Opening…",
      () => ipc.openSite(s.id),
      (url) => ({ message: `Opened ${url} in your browser.` }),
    );

  return (
    <>
      <PageHeader title={p.name} description={`${p.detection.label} project`} />
      <Commands>
        <Button
          variant="primary"
          onClick={startAll}
          disabled={p.startServiceIds.length === 0}
          aria-label={`Start all services for ${p.name}`}
        >
          Start all
        </Button>
        <Button
          onClick={restartAll}
          disabled={p.startServiceIds.length === 0}
          aria-label={`Restart all services for ${p.name}`}
        >
          <RotateCw aria-hidden className="size-4" />
          Restart all
        </Button>
        <Button
          onClick={requestStop}
          disabled={running.length === 0}
          aria-label={`Stop all services for ${p.name}`}
        >
          <Square aria-hidden className="size-4" />
          Stop all
        </Button>
        {sites.length === 1 && (
          <Button onClick={() => openSite(sites[0]!)}>
            <ExternalLink aria-hidden className="size-4" />
            Open website
          </Button>
        )}
        <Button onClick={openFolder} aria-label={`Open folder of ${p.name}`}>
          <FolderOpen aria-hidden className="size-4" />
          Open folder
        </Button>
        <Button onClick={openTerminal} aria-label={`Open terminal for ${p.name}`}>
          Open terminal
        </Button>
        <MoreMenu
          label={`More actions for ${p.name}`}
          items={[
            { label: "Choose services", icon: ListChecks, onSelect: () => setPanel("services") },
            { label: "Add a site", icon: Plus, onSelect: () => setPanel("site") },
            {
              label: "Remove from Devluma",
              icon: Trash2,
              destructive: true,
              onSelect: () => setRemoving(true),
            },
          ]}
        />
      </Commands>

      {note && (
        <div aria-live="polite" className="flex flex-col gap-1 text-sm">
          {note.error || note.failed ? (
            <p role="alert" className="text-danger">
              {note.error?.message ?? note.failed}
            </p>
          ) : (
            <p className="text-fg-muted">{note.message}</p>
          )}
          {note.problems?.map((m) => (
            <p key={m} className="text-warning">
              {m}
            </p>
          ))}
        </div>
      )}

      <dl className="grid max-w-3xl grid-cols-[6rem_1fr] gap-x-4 gap-y-4 text-sm">
        <dt className="text-fg-muted">Folder</dt>
        <dd className="flex items-center gap-1 font-mono text-xs">
          <span className="break-all">{p.rootPath}</span>
          <CopyButton value={p.rootPath} label={`folder of ${p.name}`} />
        </dd>

        {sites.length > 0 && (
          <>
            <dt className="text-fg-muted">Web root</dt>
            <dd className="flex flex-col items-start gap-1">
              {sites.map((s) => (
                <span key={s.id} className="flex flex-wrap items-center gap-x-3">
                  <span className="font-mono text-xs break-all">
                    {s.nodeApp
                      ? `npm run ${s.nodeApp.script}`
                      : s.octane
                        ? "Laravel Octane"
                        : s.proxyPort !== null
                          ? `App on port ${s.proxyPort}`
                          : webRootLabel(p.rootPath, s.documentRoot)}
                  </span>
                  {sites.length > 1 && <span className="text-xs text-fg-muted">{s.domain}</span>}
                  <button
                    type="button"
                    className={linkButton}
                    onClick={() => {
                      setPanel(null);
                      setEditingSite(s);
                    }}
                    aria-label={`Change web root of ${s.domain}`}
                  >
                    Change
                  </button>
                </span>
              ))}
            </dd>
          </>
        )}

        <dt className="text-fg-muted">Website</dt>
        <dd className="flex flex-wrap items-center gap-x-4 gap-y-1">
          {sites.map((s) => (
            <button
              key={s.id}
              type="button"
              onClick={() => openSite(s)}
              aria-label={`Open ${s.domain}`}
              className="inline-flex items-center gap-1 font-mono text-accent hover:underline"
            >
              {s.httpsUrl ?? s.url}
              <ExternalLink aria-hidden className="size-3.5" />
            </button>
          ))}
          {sites.length === 0 && <span className="text-fg-muted">No site yet</span>}
          <button type="button" className={linkButton} onClick={() => setPanel("site")}>
            Add a site
          </button>
          {sites.map((s) => {
            const tunnel = tunnelFor(s);
            return (
              tunnel && (
                <div key={`tunnel-${s.id}`} className="flex w-full flex-wrap items-center gap-x-3 gap-y-1">
                  <SharedAddress tunnel={tunnel} />
                  {!tunnel.publicUrl && tunnel.running && (
                    <span className="text-xs text-fg-muted">Getting the public address…</span>
                  )}
                  {tunnel.running && <StopSharingButton site={s} onChanged={tunnels.refresh} />}
                </div>
              )
            );
          })}
        </dd>

        {p.runtimes.map((rt) => (
          <RuntimeRow
            key={rt.packageId}
            project={p}
            runtime={rt}
            onChange={() => setChanging(rt.packageId)}
          />
        ))}

        {PHP_KINDS.has(p.detection.kind ?? "") && <ComposerRow project={p} />}
        {PHP_KINDS.has(p.detection.kind ?? "") && <ExtensionsRow project={p} />}

        <dt className="text-fg-muted">Services</dt>
        <dd className="flex flex-col items-start gap-2">
          <ProjectServiceList project={p} services={services} />
          <button
            type="button"
            className={linkButton}
            onClick={() => setPanel("services")}
            aria-label={`Choose services for ${p.name}`}
          >
            Choose services
          </button>
        </dd>

        {projectDbs.length > 0 && (
          <>
            <dt className="text-fg-muted">Database tools</dt>
            <dd className="flex flex-col gap-3">
              {projectDbs.map((s) => (
                <DbToolActions
                  key={s.id}
                  db={{ serviceId: s.id, name: s.instanceName, observedState: s.observedState }}
                  tools={toolChoices}
                  onOpened={dbTools.refresh}
                  label={`Open ${s.instanceName} in`}
                />
              ))}
            </dd>
          </>
        )}
      </dl>

      {p.detection.kind === "python" && <VenvHint project={p} />}

      {p.detection.empty && panel !== "app" && (
        <section
          aria-label="Empty project folder"
          className="flex flex-wrap items-center gap-3 rounded-md border border-border p-3 text-sm"
        >
          <p className="text-fg-muted">This project&apos;s folder is empty.</p>
          <Button onClick={() => setPanel("app")}>
            <Download aria-hidden className="size-4" />
            Install WordPress, Laravel or Symfony here
          </Button>
        </section>
      )}
      {panel === "app" && (
        <WebAppInstaller
          project={p}
          hasSite={sites.length > 0}
          onCancel={() => setPanel(null)}
          onDone={() => {
            setPanel(null);
            onChanged();
          }}
        />
      )}

      {panel === "services" && (
        <ChooseServicesForm
          project={p}
          services={services}
          onDone={(saved) => {
            setPanel(null);
            if (saved) onChanged();
          }}
        />
      )}
      {editingSite && (
        <section aria-label={`Web root of ${editingSite.domain}`} className="flex flex-col gap-2 text-sm">
          <SiteForm
            existing={editingSite}
            onDone={(started) => {
              setEditingSite(null);
              onChanged();
              siteDone(started);
            }}
          />
        </section>
      )}
      {panel === "site" && (
        <section aria-label={`Site for ${p.name}`} className="flex flex-col gap-2 text-sm">
          <SiteForm
            initialProjectId={p.id}
            onDone={(started) => {
              setPanel(null);
              siteDone(started);
            }}
          />
        </section>
      )}

      {p.detection.kind === "laravel" && <LaravelLog key={`log-${p.id}`} project={p} />}

      <Worktrees key={`worktrees-${p.id}`} project={p} onChanged={onChanged} />

      <RestorePoints key={p.id} project={p} />

      {changing && (
        <ProjectRuntimeDialog
          project={p}
          packageId={changing}
          onClose={() => setChanging(null)}
          onApplied={onChanged}
        />
      )}
      <ConfirmChangeDialog
        open={confirmStop}
        onOpenChange={setConfirmStop}
        title={`Stop ${p.name}'s services?`}
        target={running.map((s) => s.instanceName).join(", ")}
        impact={`${sharedWith.map((o) => o.name).join(", ")} ${
          sharedWith.length === 1 ? "uses" : "use"
        } some of these services too, so ${sharedWith.length === 1 ? "its" : "their"} sites stop as well.`}
        rollback="Start all brings them back."
        confirmLabel="Stop all"
        onConfirm={async () => {
          stopAll();
        }}
      />
      <ConfirmChangeDialog
        open={removing}
        destructive
        onOpenChange={setRemoving}
        title={`Remove ${p.name} from Devluma?`}
        target={p.rootPath}
        impact={
          sites.length > 0
            ? `Devluma forgets this project and its runtime choices, and removes its ${
                sites.length === 1 ? "site" : "sites"
              } (${sites.map((s) => s.domain).join(", ")}): the web server configuration and hosts ${
                sites.length === 1 ? "entry" : "entries"
              } (Windows may ask for administrator approval). The folder and every file in it stay exactly where they are.`
            : "Devluma forgets this project and its runtime choices. The folder and every file in it stay exactly where they are."
        }
        confirmLabel="Remove from Devluma"
        onConfirm={async () => {
          await ipc.removeProject(p.id);
          onChanged();
          navigate("/projects");
        }}
      />
    </>
  );
}

/** `public\` for a web root inside the project folder, "Project folder" for the folder itself. */
export function webRootLabel(projectRoot: string, documentRoot: string): string {
  const sep = "\\";
  const norm = (x: string) => x.replace(/[\\/]+$/, "");
  const root = norm(projectRoot);
  const doc = norm(documentRoot);
  if (doc.toLowerCase() === root.toLowerCase()) return "Project folder";
  const prefix = root + sep;
  return doc.toLowerCase().startsWith(prefix.toLowerCase()) ? doc.slice(prefix.length) + sep : doc;
}

const SOURCE_LABELS = {
  project_pin: "pinned for this project",
  project_file: "from the project's version file",
  global_default: "global default",
} as const;

function RuntimeRow({
  project,
  runtime: rt,
  onChange,
}: {
  project: ProjectView;
  runtime: ProjectView["runtimes"][number];
  onChange: () => void;
}) {
  return (
    <>
      <dt className="text-fg-muted">{rt.packageName}</dt>
      <dd className="flex flex-wrap items-center gap-x-3">
        {rt.effective ? (
          <span>
            <span className="font-mono">{rt.effective.version}</span>{" "}
            <span className="text-fg-muted">({SOURCE_LABELS[rt.effective.source]})</span>
          </span>
        ) : (
          <span className="text-fg-muted">Not set</span>
        )}
        <button
          type="button"
          className={linkButton}
          onClick={onChange}
          aria-label={`Change ${rt.packageName} for ${project.name}`}
        >
          Change
        </button>
        {rt.unmetFile && rt.effective?.source !== "project_pin" && (
          <span className="basis-full text-xs text-warning">
            <span className="font-mono">{rt.unmetFile.file}</span> asks for {rt.packageName}{" "}
            {rt.unmetFile.version}, but no installed version matches.{" "}
            <Link to={`/runtimes/${rt.packageId}`} className="text-accent hover:underline">
              Install it
            </Link>
          </span>
        )}
      </dd>
    </>
  );
}

const USE_DEFAULT = "";

function ProjectRuntimeDialog({
  project,
  packageId,
  onClose,
  onApplied,
}: {
  project: ProjectView;
  packageId: string;
  onClose: () => void;
  onApplied: () => void;
}) {
  const packages = useAsync(ipc.listPackages);
  const runtime = project.runtimes.find((r) => r.packageId === packageId);
  const currentPin =
    runtime?.effective?.source === "project_pin" ? runtime.effective.installationId : USE_DEFAULT;
  const [choice, setChoice] = useState(currentPin);

  const pkg =
    packages.status === "success" ? packages.data.packages.find((p) => p.id === packageId) : undefined;
  const installed = (pkg?.versions ?? []).filter((v) => v.installation?.status === "installed");
  const name = runtime?.packageName ?? packageId;

  const request: SwitchRequest = {
    packageId,
    scope: "project",
    projectId: project.id,
    ...(choice === USE_DEFAULT ? {} : { installationId: choice }),
  };

  const selector = (
    <label className="flex flex-col gap-1">
      <span className="text-fg-muted">{name} version for this project</span>
      <select
        value={choice}
        onChange={(e) => setChoice(e.target.value)}
        className="rounded-md border border-border bg-surface px-2 py-1.5"
      >
        <option value={USE_DEFAULT}>Use the version file or the default</option>
        {installed.map((v) => (
          <option key={v.key} value={v.installation!.id}>
            {name} {v.version}
          </option>
        ))}
      </select>
      {packages.status === "success" && installed.length === 0 && (
        <span className="text-xs text-fg-muted">No {name} versions are installed yet.</span>
      )}
    </label>
  );

  return (
    <RuntimeSwitchDialog
      title={`${name} for ${project.name}`}
      request={request}
      selector={selector}
      confirmLabel="Apply"
      onClose={onClose}
      onApplied={onApplied}
    />
  );
}

/** Python projects: say whether a virtual environment is used, or how to make one. */
function VenvHint({ project }: { project: ProjectView }) {
  if (project.detection.virtualEnvScripts) {
    return (
      <p className="text-xs text-fg-muted">
        Virtual environment found — the project terminal uses it first ({project.detection.virtualEnvScripts}
        ).
      </p>
    );
  }
  const command = "python -m venv .venv";
  return (
    <p className="flex flex-wrap items-center gap-1 text-xs text-fg-muted">
      No virtual environment yet. In the project terminal, run <code className="font-mono">{command}</code>
      <CopyButton value={command} label="venv command" /> — Devluma then puts it first on PATH so packages
      stay in the project.
    </p>
  );
}
