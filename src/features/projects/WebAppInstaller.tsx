import { useEffect, useRef, useState, type FormEvent } from "react";
import { isActive, useOperations } from "../../app/operations";
import { useStartupStatus } from "../../app/startup";
import { Button } from "../../components/Button";
import { CancelOperationButton } from "../../components/CancelOperationButton";
import { ErrorPanel } from "../../components/ErrorPanel";
import { ipc } from "../../lib/ipc";
import { toAppError, type AppError } from "../../lib/ipc/errors";
import type {
  AppPlan,
  AppProjectRequest,
  AppVersions,
  LaravelOptions,
  ProjectView,
  ServiceView,
  StarterKit,
  WebApp,
} from "../../types/dto";
import { INSTALL_OPERATION } from "../runtimes/packages";
import { useServices } from "../services/useServices";
import { slugify } from "../sites/SiteForm";
import { useNewSiteWithServices } from "./NewSite";
import { ServiceChecklist } from "./ProjectServices";

const APPS: { value: WebApp; label: string; hint: string }[] = [
  { value: "wordpress", label: "WordPress", hint: "Downloaded into the project, with its own database" },
  { value: "laravel", label: "Laravel", hint: "laravel new, with a starter kit if you like" },
  { value: "symfony", label: "Symfony", hint: "composer create-project symfony/skeleton" },
];

const LIVE = new Set(["starting", "running", "degraded"]);

/**
 * The web installer (ADR 0020): WordPress, Laravel or Symfony, installed into a project only:
 * a new project in `www`, or `project` when its folder is empty. Nothing is installed globally:
 * WordPress is downloaded straight into the project; Composer is the one shared tool. Laravel
 * is created with the Laravel CLI (`laravel new`), which the user installs; the plan offers to.
 */
export function WebAppInstaller({
  project,
  hasSite = false,
  onCancel,
  onDone,
}: {
  /** Install into this existing project (its folder is empty) instead of a new one. */
  project?: ProjectView;
  /** The existing project has a site already, so none is offered. */
  hasSite?: boolean;
  onCancel: () => void;
  onDone: (projectId: string) => void;
}) {
  const projectsDir = useStartupStatus()?.projectsDir ?? "www";
  const [app, setApp] = useState<WebApp>("wordpress");
  const [version, setVersion] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [folder, setFolder] = useState<string | null>(null);
  const [dbId, setDbId] = useState<string | null>(null);
  const services = useServices();
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<AppError | null>(null);
  const [running, setRunning] = useState<{ operationId: string; projectId: string } | null>(null);
  const [laravel, setLaravel] = useState<LaravelOptions>({
    starterKit: "none",
    testing: "pest",
    boost: false,
  });
  // Bumped when a missing tool was installed, so the plan is checked again.
  const [recheck, setRecheck] = useState(0);
  const versions = useAppVersions(app, project?.id ?? null);

  const serviceList = services.status === "success" ? services.data : [];
  const mariadbs = serviceList.filter((s) => s.packageId === "mariadb");
  const folderValue = folder ?? slugify(name);
  // The site's web server and the chosen services follow each other.
  const {
    site,
    fields: siteFields,
    serviceIds: serviceIdsValue,
    changeServices,
  } = useNewSiteWithServices(project?.name ?? name, serviceList);
  // WordPress: the first running MariaDB unless the user chose otherwise ("" = none).
  const dbValue = dbId ?? mariadbs.find((s) => LIVE.has(s.observedState))?.id ?? (mariadbs[0]?.id || "");
  // The newest release this PHP can run, unless the user picked one.
  const versionValue =
    version ?? versions?.versions.find((v) => v.supported)?.value ?? versions?.versions[0]?.value;

  const request: AppProjectRequest = {
    name: project?.name ?? name,
    folder: project ? "" : folderValue,
    app,
    serviceIds: project ? [] : serviceIdsValue,
    ...(site && !hasSite ? { site } : {}),
    ...(app === "wordpress" && dbValue ? { databaseServiceId: dbValue } : {}),
    ...(versionValue ? { version: versionValue } : {}),
    ...(project ? { projectId: project.id } : {}),
    ...(app === "laravel" ? { laravel } : {}),
  };
  const ready = project !== undefined || (name.trim() !== "" && folderValue !== "");
  const plan = useAppPlan(ready && versions ? request : null, recheck);
  const label = APPS.find((a) => a.value === app)!.label;

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    if (pending || running) return;
    setPending(true);
    setError(null);
    try {
      setRunning(await ipc.createAppProject(request));
    } catch (err) {
      setError(toAppError(err));
    } finally {
      setPending(false);
    }
  };

  const input = "rounded-md border border-border bg-surface px-2 py-1.5";
  const locked = running !== null;
  return (
    <form
      onSubmit={submit}
      aria-label="Install a web app"
      className="flex flex-col gap-4 rounded-md border border-border bg-surface-raised p-4 text-sm"
    >
      <fieldset className="flex flex-col gap-2" disabled={locked}>
        <legend className="mb-1 text-fg-muted">
          {project ? `Install into ${project.name}` : "Web app for a new project"}
        </legend>
        <div className="flex flex-wrap gap-2">
          {APPS.map((a) => (
            <div
              key={a.value}
              className={`flex w-60 flex-col gap-0.5 rounded-md border px-3 py-2 ${
                app === a.value ? "border-accent bg-surface" : "border-border hover:bg-surface"
              }`}
            >
              <label className="flex cursor-pointer items-center gap-2 font-medium">
                <input
                  type="radio"
                  name="web-app"
                  value={a.value}
                  aria-describedby={`web-app-${a.value}`}
                  checked={app === a.value}
                  onChange={() => {
                    setApp(a.value);
                    setVersion(null);
                  }}
                />
                {a.label}
              </label>
              <span id={`web-app-${a.value}`} className="ml-6 text-xs text-fg-muted">
                {a.hint}
              </span>
            </div>
          ))}
        </div>
      </fieldset>

      {app === "laravel" ? (
        <LaravelChoices value={laravel} onChange={setLaravel} disabled={locked} />
      ) : (
        <VersionChoice versions={versions} value={versionValue} onChange={setVersion} disabled={locked} />
      )}

      {project ? (
        <p className="text-fg-muted">
          Goes into <span className="font-mono text-xs">{project.rootPath}</span>, which is empty.
        </p>
      ) : (
        <fieldset className="flex flex-wrap gap-4" disabled={locked}>
          <label className="flex flex-col gap-1">
            <span className="text-fg-muted">Name</span>
            <input
              required
              value={name}
              onChange={(e) => setName(e.target.value)}
              className={`${input} w-56`}
            />
          </label>
          <div className="flex min-w-72 flex-1 flex-col gap-1">
            <label className="flex flex-col gap-1">
              <span className="text-fg-muted">Folder</span>
              <input
                required
                value={folderValue}
                onChange={(e) => setFolder(e.target.value)}
                placeholder="my-app"
                aria-describedby="web-app-folder-path"
                className={`${input} font-mono`}
              />
            </label>
            <span id="web-app-folder-path" className="font-mono text-xs break-all text-fg-muted">
              {projectsDir}\{folderValue || "…"} — must be new or empty
            </span>
          </div>
        </fieldset>
      )}

      {!hasSite && siteFields(locked)}

      {app === "wordpress" && (
        <WordpressDatabase services={mariadbs} value={dbValue} onChange={setDbId} disabled={locked} />
      )}

      {!project && services.status === "success" && (
        <fieldset disabled={locked}>
          <ServiceChecklist
            services={services.data}
            selected={serviceIdsValue}
            onChange={changeServices}
            legend={'Services this project uses ("Start all" starts them)'}
          />
        </fieldset>
      )}

      {ready && <PlanSummary plan={plan} onToolInstalled={() => setRecheck((n) => n + 1)} />}
      {error && <ErrorPanel error={error} />}
      {running && (
        <AppProgress
          operationId={running.operationId}
          onDone={() => onDone(running.projectId)}
          onFailed={() => setRunning(null)}
        />
      )}
      {!running && (
        <div className="flex gap-2">
          <Button type="submit" variant="primary" pending={pending} disabled={!plan || Boolean(plan.blocked)}>
            Install {label}
          </Button>
          <Button onClick={onCancel} disabled={pending}>
            Cancel
          </Button>
        </div>
      )}
    </form>
  );
}

/** Releases of `app` (judged against the project's PHP, or the default). */
function useAppVersions(app: WebApp, projectId: string | null): AppVersions | null {
  const [state, setState] = useState<{ app: WebApp; versions: AppVersions } | null>(null);
  useEffect(() => {
    let stale = false;
    ipc.listAppVersions(app, projectId).then(
      (v) => !stale && setState({ app, versions: v }),
      () =>
        !stale &&
        setState({
          app,
          versions: { app, versions: [], source: "", unavailable: "Couldn't load the releases." },
        }),
    );
    return () => {
      stale = true;
    };
  }, [app, projectId]);
  return state && state.app === app ? state.versions : null;
}

function VersionChoice({
  versions,
  value,
  onChange,
  disabled,
}: {
  versions: AppVersions | null;
  value: string | undefined;
  onChange: (v: string) => void;
  disabled: boolean;
}) {
  if (!versions) return <p className="text-fg-muted">Loading the releases…</p>;
  if (versions.versions.length === 0) {
    return <p className="text-fg-muted">{versions.unavailable ?? "No releases listed."}</p>;
  }
  return (
    <div className="flex flex-col gap-1">
      <label htmlFor="web-app-version" className="text-fg-muted">
        Version
      </label>
      <select
        id="web-app-version"
        value={value}
        onChange={(e) => onChange(e.target.value)}
        disabled={disabled}
        aria-describedby="web-app-version-source"
        className="w-96 rounded-md border border-border bg-surface px-2 py-1.5"
      >
        {versions.versions.map((v) => (
          <option key={v.value} value={v.value} disabled={!v.supported}>
            {v.label}
            {v.label.endsWith(v.latest) ? "" : ` (${v.latest})`}
            {v.supported ? "" : ` — needs PHP ${v.minPhp}`}
          </option>
        ))}
      </select>
      <span id="web-app-version-source" className="text-xs text-fg-muted">
        Releases from {versions.source}.
      </span>
    </div>
  );
}

/** The plan for the current request, refreshed shortly after the user stops typing. */
function useAppPlan(request: AppProjectRequest | null, recheck: number): AppPlan | null {
  const key = request ? `${recheck}:${JSON.stringify(request)}` : "";
  const [plan, setPlan] = useState<{ key: string; plan: AppPlan } | null>(null);
  useEffect(() => {
    if (!key) return;
    let stale = false;
    const timer = setTimeout(() => {
      ipc.previewAppProject(JSON.parse(key.slice(key.indexOf(":") + 1)) as AppProjectRequest).then(
        (p) => !stale && setPlan({ key, plan: p }),
        () => {},
      );
    }, 300);
    return () => {
      stale = true;
      clearTimeout(timer);
    };
  }, [key]);
  return plan && plan.key === key ? plan.plan : null;
}

function WordpressDatabase({
  services,
  value,
  onChange,
  disabled,
}: {
  services: ServiceView[];
  value: string;
  onChange: (id: string) => void;
  disabled: boolean;
}) {
  return (
    <label className="flex flex-col gap-1">
      <span className="text-fg-muted">Database</span>
      <select
        value={value}
        onChange={(e) => onChange(e.target.value)}
        disabled={disabled}
        className="w-96 rounded-md border border-border bg-surface px-2 py-1.5"
      >
        {services.map((s) => (
          <option key={s.id} value={s.id}>
            Create one on {s.instanceName} (port {s.port}
            {LIVE.has(s.observedState) ? "" : ", started for you"})
          </option>
        ))}
        <option value="">None: enter the details in WordPress&apos;s setup</option>
      </select>
      {services.length === 0 && (
        <span className="text-xs text-fg-muted">
          No MariaDB service yet. WordPress&apos;s own setup will ask for a database.
        </span>
      )}
    </label>
  );
}

function PlanSummary({ plan, onToolInstalled }: { plan: AppPlan | null; onToolInstalled: () => void }) {
  if (!plan) return <p className="text-fg-muted">Checking what&apos;s needed…</p>;
  if (plan.blocked) {
    return (
      <div className="flex flex-col items-start gap-2">
        <p role="alert" className="text-warning">
          {plan.blocked}
        </p>
        {plan.missingTool && <InstallMissingTool tool={plan.missingTool} onInstalled={onToolInstalled} />}
      </div>
    );
  }
  return (
    <section aria-label="What happens" className="flex flex-col gap-1 rounded-md bg-surface p-3">
      <p className="font-medium">
        {plan.label} with PHP {plan.phpVersion}, in{" "}
        <span className="font-mono text-xs">{plan.targetPath}</span>
      </p>
      <ol className="list-inside list-decimal text-fg-muted">
        {plan.steps.map((s) => (
          <li key={s}>{s}</li>
        ))}
      </ol>
    </section>
  );
}

const STARTER_KIT_LABELS: Record<StarterKit, string> = {
  none: "None: plain Laravel",
  react: "React (Inertia, with sign-in)",
  vue: "Vue (Inertia, with sign-in)",
  svelte: "Svelte (Inertia, with sign-in)",
  livewire: "Livewire (with sign-in)",
};

/** What `laravel new` sets up. It always installs the newest Laravel that fits the PHP. */
function LaravelChoices({
  value,
  onChange,
  disabled,
}: {
  value: LaravelOptions;
  onChange: (v: LaravelOptions) => void;
  disabled: boolean;
}) {
  const select = "w-72 rounded-md border border-border bg-surface px-2 py-1.5";
  return (
    <fieldset className="flex flex-col gap-2" disabled={disabled}>
      <legend className="mb-1 text-fg-muted">
        Laravel CLI choices: the newest Laravel release that works with your PHP version
      </legend>
      <div className="flex flex-wrap gap-4">
        <label className="flex flex-col gap-1">
          <span className="text-fg-muted">Starter kit</span>
          <select
            value={value.starterKit}
            onChange={(e) => onChange({ ...value, starterKit: e.target.value as StarterKit })}
            className={select}
          >
            {(Object.keys(STARTER_KIT_LABELS) as StarterKit[]).map((k) => (
              <option key={k} value={k}>
                {STARTER_KIT_LABELS[k]}
              </option>
            ))}
          </select>
        </label>
        <label className="flex flex-col gap-1">
          <span className="text-fg-muted">Tests</span>
          <select
            value={value.testing}
            onChange={(e) => onChange({ ...value, testing: e.target.value as LaravelOptions["testing"] })}
            className={select}
          >
            <option value="pest">Pest</option>
            <option value="phpunit">PHPUnit</option>
          </select>
        </label>
      </div>
      <label className="flex items-center gap-2">
        <input
          type="checkbox"
          checked={value.boost}
          onChange={(e) => onChange({ ...value, boost: e.target.checked })}
        />
        Laravel Boost (AI coding guidelines and tools for this project)
      </label>
    </fieldset>
  );
}

/** "Install Laravel CLI 0.5.1": the normal package install, then the plan is checked again. */
function InstallMissingTool({
  tool,
  onInstalled,
}: {
  tool: NonNullable<AppPlan["missingTool"]>;
  onInstalled: () => void;
}) {
  const { operations } = useOperations();
  const [started, setStarted] = useState<string | null>(null);
  const [error, setError] = useState<AppError | null>(null);
  const op = operations.find((o) => o.operationId === started && o.operationType === INSTALL_OPERATION);
  const status = op?.status;
  const installed = useRef(onInstalled);
  useEffect(() => {
    installed.current = onInstalled;
  });
  useEffect(() => {
    if (status === "succeeded") installed.current();
  }, [status]);

  const install = () => {
    setError(null);
    ipc.installPackage({ packageId: tool.packageId, version: tool.version, architecture: "x64" }).then(
      (r) => setStarted(r.operationId),
      (e: unknown) => setError(toAppError(e)),
    );
  };
  const busy = started !== null && (!op || isActive(op));
  return (
    <div className="flex flex-col items-start gap-1">
      <Button variant="primary" pending={busy} disabled={busy} onClick={install}>
        Install {tool.label}
      </Button>
      {busy && (
        <span role="status" className="text-fg-muted">
          {op?.phase ?? "Starting"}
        </span>
      )}
      {op && !isActive(op) && op.status !== "succeeded" && (
        <p role="alert" className="text-danger">
          Not installed: {op.safeMessage ?? "the install failed."}
        </p>
      )}
      {error && <ErrorPanel error={error} />}
    </div>
  );
}

function AppProgress({
  operationId,
  onDone,
  onFailed,
}: {
  operationId: string;
  onDone: () => void;
  onFailed: () => void;
}) {
  const { operations } = useOperations();
  const op = operations.find((o) => o.operationId === operationId);
  const status = op?.status;
  // Once, even though the parent passes a new callback on every render.
  const done = useRef(onDone);
  const fired = useRef(false);
  useEffect(() => {
    done.current = onDone;
  });
  useEffect(() => {
    if (status === "succeeded" && !fired.current) {
      fired.current = true;
      done.current();
    }
  }, [status]);
  if (op && !isActive(op) && op.status !== "succeeded") {
    return (
      <div role="alert" className="flex flex-col items-start gap-2 rounded-md border border-border p-3">
        <p className="font-medium text-danger">
          {op.status === "cancelled" ? "Cancelled. Nothing was added." : "The app wasn't installed."}
        </p>
        {op.safeMessage && (
          <pre className="max-h-48 overflow-auto text-xs whitespace-pre-wrap text-fg-muted">
            {op.safeMessage}
          </pre>
        )}
        <Button onClick={onFailed}>Back to the form</Button>
      </div>
    );
  }
  return (
    <div aria-live="polite" className="flex items-center justify-between gap-3 rounded-md bg-surface p-3">
      <p className="min-w-0 truncate">
        <span className="font-medium">Installing… </span>
        <span className="font-mono text-xs text-fg-muted">{op?.phase ?? "Starting"}</span>
      </p>
      <CancelOperationButton operationId={operationId} label="Cancel installing the app" />
    </div>
  );
}
