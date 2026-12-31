import { ChevronRight, CircleCheck, Download, LoaderCircle, Play, Plus, TriangleAlert } from "lucide-react";
import { useEffect, useId, useState, type FormEvent, type ReactNode } from "react";
import { Button } from "../../components/Button";
import { ErrorPanel } from "../../components/ErrorPanel";
import { formatBytes } from "../../lib/format";
import { ipc } from "../../lib/ipc";
import { toAppError, type AppError } from "../../lib/ipc/errors";
import type {
  LaravelOptions,
  ProjectSetupPlan,
  ProjectSetupRequest,
  SetupChoice,
  SetupOption,
  WebApp,
} from "../../types/dto";
import { kindInfo } from "./projectKinds";
import { LaravelChoices, useAppVersions } from "./WebAppInstaller";

const INPUT = "rounded-md border border-border bg-surface px-2 py-1.5";

const PLAIN_LARAVEL: LaravelOptions = { starterKit: "none", testing: "pest", boost: false };

/** The plan for `request`, asked for shortly after the last change. The previous plan stays
 * on screen meanwhile (`current` is false then). */
function useSetupPlan(request: ProjectSetupRequest) {
  const key = JSON.stringify(request);
  const [state, setState] = useState<{ key: string; plan: ProjectSetupPlan } | null>(null);
  const [failed, setFailed] = useState<{ key: string; error: AppError } | null>(null);
  const [run, setRun] = useState(0);
  useEffect(() => {
    let stale = false;
    const timer = setTimeout(() => {
      ipc.previewProjectSetup(JSON.parse(key) as ProjectSetupRequest).then(
        (plan) => !stale && setState({ key, plan }),
        (e: unknown) => !stale && setFailed({ key, error: toAppError(e) }),
      );
    }, 250);
    return () => {
      stale = true;
      clearTimeout(timer);
    };
  }, [key, run]);
  return {
    plan: state?.plan ?? null,
    current: state?.key === key,
    error: failed?.key === key ? failed.error : null,
    retry: () => {
      setFailed(null);
      setRun((n) => n + 1);
    },
  };
}

/** Name the project and see the stack Devluma chose; everything else is optional. */
export function ProjectSetupForm({
  request,
  onChange,
  onBack,
  onStarted,
}: {
  request: ProjectSetupRequest;
  onChange: (request: ProjectSetupRequest) => void;
  onBack: () => void;
  onStarted: (started: { operationId: string; projectId: string }, plan: ProjectSetupPlan) => void;
}) {
  // The trust box starts ticked, in plain sight; the backend itself never assumes it.
  const effective = { ...request, trustCertificate: request.trustCertificate ?? true };
  const { plan, current, error: planError, retry } = useSetupPlan(effective);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<AppError | null>(null);
  const info = kindInfo(request.kind);
  const named = request.name.trim() !== "";
  const problem = named || request.folder ? (plan?.problem ?? null) : null;
  const set = (change: Partial<ProjectSetupRequest>) => onChange({ ...request, ...change });

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    if (pending || !plan || !current || problem || !named) return;
    setPending(true);
    setError(null);
    try {
      onStarted(await ipc.startProjectSetup(effective), plan);
    } catch (err) {
      setError(toAppError(err));
      setPending(false);
    }
  };

  return (
    <form onSubmit={submit} aria-label="New project" className="flex flex-col gap-6 text-sm">
      <div className="flex max-w-2xl flex-col gap-1.5">
        <label htmlFor="project-name" className="font-semibold">
          Name
        </label>
        <input
          id="project-name"
          required
          // The one thing the user has to type.
          // eslint-disable-next-line jsx-a11y/no-autofocus
          autoFocus
          value={request.name}
          onChange={(e) => set({ name: e.target.value })}
          placeholder="My project"
          maxLength={100}
          autoComplete="off"
          spellCheck={false}
          aria-invalid={problem?.field === "folder" || undefined}
          aria-describedby="project-place"
          className={`${INPUT} w-full max-w-96 py-2 text-base`}
        />
        <p id="project-place" className="min-h-10 text-fg-muted">
          {plan && (named || request.folder) ? (
            <>
              {plan.url && (
                <>
                  Opens at <span className="font-mono text-xs break-all text-fg">{plan.url}</span>
                  <br />
                </>
              )}
              Files in <span className="font-mono text-xs break-all">{plan.targetPath}</span>
              {plan.detected && ` (${plan.detected})`}
            </>
          ) : (
            "Its folder and address follow the name."
          )}
        </p>
      </div>

      {planError ? (
        <ErrorPanel error={planError} onRetry={retry} />
      ) : !plan ? (
        <p role="status" className="flex items-center gap-2 text-fg-muted">
          <LoaderCircle aria-hidden className="size-4 animate-spin" />
          Checking what&apos;s on this computer…
        </p>
      ) : (
        <>
          <Stack request={request} plan={plan} set={set} />
          <MoreOptions request={request} plan={plan} set={set} />
          <Steps plan={plan} />

          {/* Stays in view, so the way forward never needs scrolling. */}
          <div className="sticky -bottom-6 flex flex-col gap-3 border-t border-border bg-surface pt-4 pb-4">
            {problem && (
              <p role="alert" className="flex max-w-prose items-start gap-2 text-danger">
                <TriangleAlert aria-hidden className="mt-0.5 size-4 shrink-0" />
                {problem.message}
              </p>
            )}
            {error && <ErrorPanel error={error} />}
            <div className="flex flex-wrap items-center gap-3">
              <Button
                type="submit"
                variant="primary"
                pending={pending}
                disabled={!named || !current || problem !== null}
              >
                {plan.folderState === "has_files" ? "Add project" : "Create project"}
              </Button>
              <Button onClick={onBack} disabled={pending}>
                Back
              </Button>
              <span className="text-fg-muted">
                {!named
                  ? `Enter a name for the ${info.noun}.`
                  : plan.downloadBytes > 0
                    ? `Downloads about ${formatBytes(plan.downloadBytes)}.`
                    : "Nothing to download."}
              </span>
            </div>
          </div>
        </>
      )}
    </form>
  );
}

type SetRequest = (change: Partial<ProjectSetupRequest>) => void;

const DATABASE_HINTS: Partial<Record<ProjectSetupRequest["kind"], string>> = {
  laravel: "Laravel starts with SQLite, which needs no server.",
  symfony: "Not needed to start. You can add one later.",
  node: "Only if your app uses one.",
  python: "Only if your app uses one.",
};

/** What the project runs on: chosen already, changeable in place. */
function Stack({
  request,
  plan,
  set,
}: {
  request: ProjectSetupRequest;
  plan: ProjectSetupPlan;
  set: SetRequest;
}) {
  const mail = plan.mail?.options[0];
  return (
    <section aria-labelledby="stack-heading" className="flex flex-col gap-2">
      <h2 id="stack-heading" className="font-semibold">
        What it runs on
      </h2>
      <div className="max-w-3xl divide-y divide-border rounded-md border border-border">
        {plan.runtime && (
          <ChoiceRow choice={plan.runtime} onChange={(runtimeVersion) => set({ runtimeVersion })} />
        )}
        {plan.webServer && <ChoiceRow choice={plan.webServer} onChange={(webServer) => set({ webServer })} />}
        {plan.database && (
          <ChoiceRow
            choice={plan.database}
            noneLabel="No database server"
            hint={plan.database.value === "none" ? DATABASE_HINTS[request.kind] : undefined}
            onChange={(database) => set({ database })}
          />
        )}
        {plan.databaseManager && (
          <Row label="Database tool" need={request.databaseManager ? plan.databaseManager : null}>
            <Checkbox
              checked={request.databaseManager ?? false}
              onChange={(databaseManager) => set({ databaseManager })}
            >
              Browse and edit the database in your browser (Adminer)
            </Checkbox>
          </Row>
        )}
        {plan.webServer && <HttpsRow request={request} plan={plan} set={set} />}
        {plan.mail && mail && (
          <Row
            label={<label htmlFor="project-mail">Email</label>}
            need={plan.mail.value === "none" ? null : mail}
          >
            <span className="flex items-start gap-2">
              <input
                id="project-mail"
                type="checkbox"
                className="mt-1"
                checked={plan.mail.value !== "none"}
                onChange={(e) => set({ mail: e.target.checked })}
                aria-describedby="project-mail-hint"
              />
              <span id="project-mail-hint">
                Catch emails the project sends, so none reach real people (Mailpit)
              </span>
            </span>
          </Row>
        )}
        {!plan.domain && !plan.problem && (request.kind === "node" || request.kind === "python") && (
          <Row label="Address" need={null}>
            <span className="text-fg-muted">Your app&apos;s own server prints it when you start it.</span>
          </Row>
        )}
      </div>
    </section>
  );
}

/** HTTPS with everything it needs: the certificate comes with the site; trusting it is asked. */
function HttpsRow({
  request,
  plan,
  set,
}: {
  request: ProjectSetupRequest;
  plan: ProjectSetupPlan;
  set: SetRequest;
}) {
  const on = request.https ?? plan.https ?? true;
  const trusted = plan.certificateTrusted;
  const trust = request.trustCertificate ?? true;
  return (
    <Row label="HTTPS" need={null}>
      <div className="flex flex-col gap-2">
        <Checkbox checked={on} onChange={(https) => set({ https })}>
          Use a secure https:// address, with a local certificate made for you
        </Checkbox>
        {!on && plan.httpsNote && <p className="ml-6 text-xs text-fg-muted">Off: {plan.httpsNote}</p>}
        {on && trusted && (
          <p className="ml-6 text-xs text-fg-muted">
            This computer already trusts Devluma&apos;s certificates.
          </p>
        )}
        {on && !trusted && (
          <div className="ml-6 flex flex-col gap-1">
            <Checkbox checked={trust} onChange={(trustCertificate) => set({ trustCertificate })}>
              Trust Devluma&apos;s certificates on this computer
            </Checkbox>
            <p className="ml-6 text-xs text-fg-muted">
              {trust
                ? "Windows asks you to confirm. They work only for local addresses such as .test, and you can remove the trust on the SSL Certificates page. Firefox may still warn: it keeps its own list."
                : "Without this, browsers warn that the address isn't secure."}
            </p>
          </div>
        )}
      </div>
    </Row>
  );
}

function Row({ label, need, children }: { label: ReactNode; need: SetupOption | null; children: ReactNode }) {
  return (
    <div className="grid grid-cols-[7rem_minmax(0,1fr)] items-center gap-x-4 gap-y-1 px-4 py-2.5 sm:grid-cols-[7rem_minmax(0,1fr)_12rem]">
      <span className="font-medium">{label}</span>
      <div className="min-w-0">{children}</div>
      <span className="col-start-2 sm:col-start-3">{need && <Need option={need} />}</span>
    </div>
  );
}

function ChoiceRow({
  choice,
  noneLabel,
  hint,
  onChange,
}: {
  choice: SetupChoice;
  noneLabel?: string;
  hint?: string;
  onChange: (value: string) => void;
}) {
  const id = useId();
  const selected = choice.options.find((o) => o.value === choice.value) ?? null;
  const single = choice.options.length === 1 && !choice.optional;
  return (
    <Row label={single ? choice.label : <label htmlFor={id}>{choice.label}</label>} need={selected}>
      {single ? (
        selected?.label
      ) : (
        <select
          id={id}
          value={choice.value}
          onChange={(e) => onChange(e.target.value)}
          aria-describedby={hint ? `${id}-hint` : undefined}
          className={`${INPUT} w-full max-w-80`}
        >
          {choice.options.map((o) => (
            <option key={o.value} value={o.value}>
              {o.label}
              {o.problem ? " (port in use)" : ""}
            </option>
          ))}
          {choice.optional && <option value="none">{noneLabel}</option>}
        </select>
      )}
      {hint && (
        <p id={`${id}-hint`} className="mt-1 text-xs text-fg-muted">
          {hint}
        </p>
      )}
    </Row>
  );
}

/** Whether the choice is there already, or what Devluma does about it. */
function Need({ option }: { option: SetupOption }) {
  if (option.problem)
    return (
      <Status icon={TriangleAlert} className="text-danger">
        Port in use
      </Status>
    );
  switch (option.need) {
    case "ready":
      return (
        <Status icon={CircleCheck} className="text-success">
          Ready
        </Status>
      );
    case "start":
      return <Status icon={Play}>Started for you</Status>;
    case "create":
      return <Status icon={Plus}>Set up for you</Status>;
    case "download":
      return <Status icon={Download}>Download, {formatBytes(option.downloadBytes)}</Status>;
  }
}

function Status({
  icon: Icon,
  className = "text-fg-muted",
  children,
}: {
  icon: typeof Play;
  className?: string;
  children: ReactNode;
}) {
  return (
    <span className={`flex items-center gap-1.5 ${className}`}>
      <Icon aria-hidden className="size-4 shrink-0" />
      <span>{children}</span>
    </span>
  );
}

/** Closed by default: nothing in here is needed to get going. */
function MoreOptions({
  request,
  plan,
  set,
}: {
  request: ProjectSetupRequest;
  plan: ProjectSetupPlan;
  set: SetRequest;
}) {
  const [opened, setOpened] = useState(false);
  const forced = plan.problem?.field === "domain";
  const open = opened || forced;
  const info = kindInfo(request.kind);
  const existing = plan.folderState === "has_files";
  return (
    <section className="flex flex-col gap-3">
      <button
        type="button"
        aria-expanded={open}
        aria-controls="more-options"
        onClick={() => setOpened(!open)}
        className="flex items-center gap-1 self-start rounded font-medium text-accent hover:underline"
      >
        <ChevronRight aria-hidden className={`size-4 transition-transform ${open ? "rotate-90" : ""}`} />
        More options
      </button>
      {open && (
        <div id="more-options" className="flex flex-col gap-4 pl-5">
          <div className="flex flex-wrap gap-4">
            <TextField
              label="Folder in www"
              value={request.folder}
              placeholder={plan.folder}
              invalid={plan.problem?.field === "folder"}
              onChange={(folder) => set({ folder })}
            />
            {(plan.domain || forced) && (
              <TextField
                label="Domain"
                value={request.domain}
                placeholder={plan.domain ?? "my-project.test"}
                invalid={forced}
                onChange={(domain) => set({ domain })}
              />
            )}
            {plan.webServer && !info.app && (
              <TextField
                label="Folder the website serves"
                value={request.webRoot}
                placeholder="Detected"
                onChange={(webRoot) => set({ webRoot })}
              />
            )}
          </div>
          {plan.starterPage !== null && !existing && (
            <Checkbox checked={plan.starterPage} onChange={(starterPage) => set({ starterPage })}>
              Put a small start page in the new folder
            </Checkbox>
          )}
          {request.kind === "laravel" && (
            <LaravelChoices
              value={request.laravel ?? PLAIN_LARAVEL}
              onChange={(laravel) => set({ laravel })}
              disabled={false}
            />
          )}
          {info.app && info.app !== "laravel" && (
            <AppVersion
              app={info.app}
              php={plan.runtime?.value ?? null}
              value={request.appVersion}
              onChange={(appVersion) => set({ appVersion })}
            />
          )}
          {request.kind === "node" && (
            <fieldset className="flex flex-col gap-1.5">
              <legend className="mb-1.5 text-fg-muted">Also install (npm is included)</legend>
              {(["pnpm", "yarn"] as const).map((pm) => {
                const on = request.nodePackageManagers ?? [];
                return (
                  <Checkbox
                    key={pm}
                    checked={on.includes(pm)}
                    onChange={(c) =>
                      set({ nodePackageManagers: c ? [...on, pm] : on.filter((x) => x !== pm) })
                    }
                  >
                    {pm === "pnpm" ? "pnpm" : "Yarn"}
                  </Checkbox>
                );
              })}
            </fieldset>
          )}
        </div>
      )}
    </section>
  );
}

function Checkbox({
  checked,
  onChange,
  children,
}: {
  checked: boolean;
  onChange: (checked: boolean) => void;
  children: ReactNode;
}) {
  return (
    <label className="flex items-start gap-2 self-start">
      <input
        type="checkbox"
        className="mt-1"
        checked={checked}
        onChange={(e) => onChange(e.target.checked)}
      />
      {children}
    </label>
  );
}

/** Empty = Devluma's pick, shown as the placeholder. */
function TextField({
  label,
  value,
  placeholder,
  invalid,
  onChange,
}: {
  label: string;
  value: string | undefined;
  placeholder: string;
  invalid?: boolean;
  onChange: (value: string | undefined) => void;
}) {
  return (
    <label className="flex flex-col gap-1">
      <span className="text-fg-muted">{label}</span>
      <input
        value={value ?? ""}
        placeholder={placeholder}
        spellCheck={false}
        aria-invalid={invalid || undefined}
        onChange={(e) => onChange(e.target.value || undefined)}
        className={`${INPUT} w-60 font-mono`}
      />
    </label>
  );
}

function AppVersion({
  app,
  php,
  value,
  onChange,
}: {
  app: WebApp;
  php: string | null;
  value: string | undefined;
  onChange: (value: string | undefined) => void;
}) {
  const versions = useAppVersions(app, null, php);
  if (!versions) return <p className="text-fg-muted">Loading the releases…</p>;
  if (versions.versions.length === 0)
    return (
      <p className="text-fg-muted">
        {versions.unavailable ?? "No releases listed."} The newest one that fits is installed.
      </p>
    );
  return (
    <div className="flex flex-col gap-1">
      <label htmlFor="app-version" className="text-fg-muted">
        Version
      </label>
      <select
        id="app-version"
        aria-describedby="app-version-source"
        value={value ?? ""}
        onChange={(e) => onChange(e.target.value || undefined)}
        className={`${INPUT} w-80`}
      >
        <option value="">Newest</option>
        {versions.versions.map((v) => (
          <option key={v.value} value={v.value} disabled={!v.supported}>
            {v.label}
            {v.supported ? "" : ` (needs PHP ${v.minPhp})`}
          </option>
        ))}
      </select>
      <span id="app-version-source" className="text-xs text-fg-muted">
        Releases from {versions.source}.
      </span>
    </div>
  );
}

/** Exactly what "Create project" does, for those who want to know. */
function Steps({ plan }: { plan: ProjectSetupPlan }) {
  return (
    <details className="group max-w-3xl">
      <summary className="flex cursor-pointer list-none items-center gap-1 self-start rounded font-medium text-accent hover:underline">
        <ChevronRight aria-hidden className="size-4 transition-transform group-open:rotate-90" />
        See the {plan.steps.length} {plan.steps.length === 1 ? "step" : "steps"} Devluma does for you
      </summary>
      <ol className="mt-2 flex list-decimal flex-col gap-1 pl-10">
        {plan.steps.map((s) => (
          <li key={s.label}>
            {s.label}
            {s.downloadBytes > 0 && <span className="text-fg-muted"> ({formatBytes(s.downloadBytes)})</span>}
            {s.detail && <span className="block text-xs text-fg-muted">{s.detail}</span>}
          </li>
        ))}
      </ol>
    </details>
  );
}
