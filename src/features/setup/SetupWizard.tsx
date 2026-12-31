import { ChevronRight, CircleCheck, TriangleAlert } from "lucide-react";
import { useEffect, useRef, useState, type ReactNode } from "react";
import { isActive, useOperations } from "../../app/operations";
import { Button } from "../../components/Button";
import { ErrorPanel } from "../../components/ErrorPanel";
import { LoadingState } from "../../components/LoadingState";
import { formatBytes } from "../../lib/format";
import { ipc } from "../../lib/ipc";
import { toAppError, type AppError } from "../../lib/ipc/errors";
import { useAsync } from "../../lib/useAsync";
import type { NodePackageManager, PackageView, SetupStatus, VersionView } from "../../types/dto";
import { StepList } from "../projects/ProjectSetupProgress";

type Step = "folder" | "tools" | "running";
const STEPS: { id: Step; label: string }[] = [
  { id: "folder", label: "Folder" },
  { id: "tools", label: "What you need" },
  { id: "running", label: "Set up" },
];

/** Packages the wizard offers, grouped as the user thinks about them. */
const GROUPS: { title: string; ids: string[]; pickOne?: boolean }[] = [
  { title: "Languages", ids: ["php", "node", "python"] },
  { title: "Web server", ids: ["nginx", "apache", "caddy"], pickOne: true },
  { title: "Databases", ids: ["mariadb", "mysql", "postgresql", "mongodb"] },
  { title: "Tools", ids: ["composer", "mailpit", "adminer"] },
];

const PHP_STACK = ["php", "composer", "nginx", "mariadb", "mailpit", "adminer"];
const PRESETS: { id: string; label: string; description: string; packages: string[] }[] = [
  {
    id: "php",
    label: "PHP websites (recommended)",
    description: "WordPress, Laravel, Symfony or your own PHP, with a web server and a database.",
    packages: PHP_STACK,
  },
  {
    id: "all",
    label: "PHP, Node.js and Python",
    description: "Everything for PHP websites, plus Node.js and Python.",
    packages: [...PHP_STACK, "node", "python"],
  },
  { id: "node", label: "Node.js", description: "Node.js with npm.", packages: ["node"] },
  { id: "python", label: "Python", description: "Python with pip and venv.", packages: ["python"] },
];

/** What each package is for, in the user's terms. */
const PURPOSE: Record<string, string> = {
  php: "Runs PHP code",
  node: "Runs JavaScript",
  python: "Runs Python code",
  nginx: "Web server, started for you",
  apache: "Web server, started for you",
  caddy: "Web server, started for you",
  mariadb: "Database, works like MySQL, started for you",
  postgresql: "Database, started for you",
  mongodb: "Database, started for you",
  composer: "Installs PHP packages",
  mailpit: "Catches emails your projects send, started for you",
  adminer: "Shows your databases in the browser",
};

/** Package managers Node.js can get through its Corepack (`services/node_tools.rs`). */
const NODE_PACKAGE_MANAGERS: { id: NodePackageManager; label: string }[] = [
  { id: "pnpm", label: "pnpm" },
  { id: "yarn", label: "Yarn" },
];

type Selected = Record<string, string>;

const isInstalled = (p: PackageView) => p.versions.some((v) => v.installation?.status === "installed");

/** Default version: the newest the catalog lists that can be installed on this PC. */
const defaultVersion = (p: PackageView): string | undefined =>
  p.versions.find((v) => !v.unavailableReason)?.version;

/** The preset's packages that aren't there yet. A web server already installed is kept. */
function presetSelection(packages: PackageView[], presetId: string): Selected {
  const installed = new Set(packages.filter(isInstalled).map((p) => p.id));
  const next: Selected = {};
  for (const id of PRESETS.find((p) => p.id === presetId)?.packages ?? []) {
    const group = GROUPS.find((g) => g.pickOne && g.ids.includes(id))?.ids ?? [id];
    const p = packages.find((x) => x.id === id);
    const version = p && defaultVersion(p);
    if (version && !group.some((x) => installed.has(x))) next[id] = version;
  }
  return next;
}

/** The chosen packages in the order they're installed. */
function chosen(packages: PackageView[], selected: Selected): { p: PackageView; v: VersionView }[] {
  return GROUPS.flatMap((g) => g.ids).flatMap((id) => {
    const p = packages.find((x) => x.id === id);
    const v = p?.versions.find((x) => x.version === selected[id]);
    return p && v ? [{ p, v }] : [];
  });
}

interface Running {
  operationId: string;
  steps: { label: string; detail: string | null; downloadBytes: number }[];
  /** Catalog keys of the packages, in step order; null for the other steps. */
  keys: (string | null)[];
  /** Operations known before this run, so an old failure isn't shown as this run's. */
  before: string[];
}

/**
 * First-run setup (app_flow.md §2, ADR 0014 and its 1.1 amendment): folder → the standard
 * services, HTTPS included, chosen already → one operation that installs and starts them.
 * Skippable until it runs.
 */
export function SetupWizard({ status, onDone }: { status: SetupStatus; onDone: (path?: string) => void }) {
  const [step, setStep] = useState<Step>("folder");
  const [error, setError] = useState<AppError | null>(null);
  const [preset, setPreset] = useState<string | null>("php");
  // Null until the user changes something: then the preset decides.
  const [picked, setPicked] = useState<Selected | null>(null);
  const [nodePms, setNodePms] = useState<NodePackageManager[]>([]);
  const [trust, setTrust] = useState(true);
  const [running, setRunning] = useState<Running | null>(null);
  const { operations } = useOperations();
  const catalog = useAsync(ipc.listPackages);
  // If this can't be read, trusting is still offered; doing it twice changes nothing.
  const trusted = useAsync(() =>
    ipc.listCertificates().then(
      (all) => all.some((c) => c.issuerType === "local_ca" && c.trustedNow),
      () => false,
    ),
  );

  const finish = async (path?: string) => {
    try {
      await ipc.completeSetup();
      onDone(path);
    } catch (e) {
      setError(toAppError(e));
    }
  };

  const start = async (packages: PackageView[], selected: Selected, trustCertificate: boolean) => {
    setError(null);
    const rows = chosen(packages, selected);
    try {
      const r = await ipc.runSetup({
        items: rows.map(({ p, v }) => ({ packageId: p.id, version: v.version })),
        nodePackageManagers: selected.node ? nodePms : [],
        trustCertificate,
      });
      setRunning({
        operationId: r.operationId,
        // The same steps as `services::setup::start` reports progress on.
        steps: [
          ...(trustCertificate ? [{ label: "Set up HTTPS", detail: null, downloadBytes: 0 }] : []),
          ...rows.map(({ p, v }) => ({
            label: `Install ${p.displayName} ${v.version}`,
            detail: null,
            downloadBytes: v.sizeBytes,
          })),
          { label: "Start the services", detail: null, downloadBytes: 0 },
        ],
        keys: [...(trustCertificate ? [null] : []), ...rows.map(({ v }) => v.key), null],
        before: operations.map((o) => o.operationId),
      });
      // Sent again as they are if the user retries: what is installed is skipped.
      setPicked(selected);
      setStep("running");
    } catch (e) {
      setError(toAppError(e));
    }
  };

  const loadError = catalog.status === "error" ? catalog.error : null;
  return (
    <main className="h-screen overflow-y-auto bg-surface text-fg">
      <div className="mx-auto flex w-full max-w-3xl flex-col gap-5 px-7 py-6 text-sm">
        <header className="flex items-center justify-between gap-4">
          <h1 className="font-display text-2xl font-semibold tracking-tight">Set up Devluma</h1>
          {step !== "running" && <Button onClick={() => void finish()}>Skip setup</Button>}
        </header>
        <ol aria-label="Setup pages" className="flex gap-4 text-xs text-fg-muted">
          {STEPS.map((s, i) => (
            <li
              key={s.id}
              aria-current={s.id === step ? "step" : undefined}
              className={s.id === step ? "font-semibold text-fg" : ""}
            >
              {i + 1}. {s.label}
            </li>
          ))}
        </ol>
        {error && <ErrorPanel error={error} />}
        {step === "folder" && <Folder status={status} onNext={() => setStep("tools")} />}
        {step === "tools" &&
          (catalog.status === "success" && trusted.status === "success" ? (
            <Tools
              packages={catalog.data.packages}
              status={status}
              preset={preset}
              setPreset={(id) => {
                setPreset(id);
                setPicked(null);
              }}
              selected={picked ?? presetSelection(catalog.data.packages, preset ?? "")}
              setSelected={(s) => {
                setPreset(null);
                setPicked(s);
              }}
              nodePms={nodePms}
              setNodePms={setNodePms}
              trusted={trusted.data}
              trust={trust}
              setTrust={setTrust}
              onBack={() => setStep("folder")}
              onStart={start}
            />
          ) : loadError ? (
            <ErrorPanel error={loadError} onRetry={catalog.reload} />
          ) : (
            <LoadingState label="Loading the package catalog…" shape="inline" />
          ))}
        {step === "running" && running && (
          <Progress
            running={running}
            onBack={() => {
              catalog.reload();
              trusted.reload();
              setStep("tools");
            }}
            onFinish={(path) => void finish(path)}
          />
        )}
      </div>
    </main>
  );
}

/** A step's heading; it takes focus when the step appears after the first one. */
function StepHeading({ id, focus, children }: { id: string; focus?: boolean; children: ReactNode }) {
  const ref = useRef<HTMLHeadingElement>(null);
  useEffect(() => {
    if (!focus) return;
    ref.current?.closest("main")?.scrollTo?.({ top: 0 });
    ref.current?.focus({ preventScroll: true });
  }, [focus]);
  return (
    <h2 id={id} ref={ref} tabIndex={-1} className="text-lg font-semibold outline-none">
      {children}
    </h2>
  );
}

function Folder({ status, onNext }: { status: SetupStatus; onNext: () => void }) {
  const exeDir = status.storage.exeDir ?? "";
  const custom = status.storage.mode === "custom";
  const [mode, setMode] = useState<"portable" | "other">(custom ? "other" : "portable");
  const [folder, setFolder] = useState(custom ? status.storage.root : "");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<AppError | null>(null);
  const [restart, setRestart] = useState(false);

  const next = async () => {
    if (!status.canChangeStorage) return onNext();
    setBusy(true);
    setError(null);
    try {
      const r = await ipc.chooseStorage(mode === "portable" ? null : folder);
      if (r.restartNeeded) setRestart(true);
      else onNext();
    } catch (e) {
      setError(toAppError(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <section aria-labelledby="folder-heading" className="flex flex-col gap-4">
      <p className="max-w-prose">
        Devluma gets this computer ready to build websites: it downloads a web server, a database and the
        other tools you need, sets them up and starts them. It takes two choices.
      </p>
      <StepHeading id="folder-heading">Where should Devluma keep everything?</StepHeading>
      <p className="max-w-prose text-fg-muted">
        Your projects, databases and downloaded tools all go in this one folder.
      </p>
      {status.canChangeStorage ? (
        <fieldset className="flex flex-col gap-3">
          <legend className="sr-only">Storage folder</legend>
          <div>
            <label className="flex items-center gap-2 font-medium">
              <input
                type="radio"
                name="storage"
                aria-describedby="storage-portable-desc"
                checked={mode === "portable"}
                onChange={() => setMode("portable")}
              />
              Devluma&apos;s own folder (recommended)
            </label>
            <p id="storage-portable-desc" className="ml-6 text-xs text-fg-muted">
              <span className="block font-mono break-all">{exeDir}</span>
              Move or copy the whole folder and everything comes along.
            </p>
          </div>
          <div className="flex flex-col gap-1">
            <label className="flex items-center gap-2 font-medium">
              <input
                type="radio"
                name="storage"
                checked={mode === "other"}
                onChange={() => setMode("other")}
              />
              Another folder
            </label>
            <input
              aria-label="Folder path"
              value={folder}
              onChange={(e) => setFolder(e.target.value)}
              onFocus={() => setMode("other")}
              placeholder={String.raw`D:\DevlumaData`}
              className="ml-6 rounded-md border border-border bg-surface px-2 py-1.5 font-mono"
            />
          </div>
        </fieldset>
      ) : (
        <p>
          Devluma uses <span className="font-mono break-all">{status.storage.root}</span>
          {status.storage.exeDirWritable
            ? " (development build)."
            : " because its own folder can't be written to."}
        </p>
      )}
      {status.freeBytes !== null && (
        <p className="text-fg-muted">Free space: {formatBytes(status.freeBytes)}</p>
      )}
      {error && <ErrorPanel error={error} />}
      {restart ? (
        <div role="status" className="flex flex-col gap-2 rounded-md border border-border p-3">
          <p>
            Devluma needs to restart to use the new folder. Nothing already in the current folder is moved; to
            keep it, close Devluma and move it yourself.
          </p>
          <div>
            <Button variant="primary" onClick={() => void ipc.restartApp()}>
              Restart Devluma
            </Button>
          </div>
        </div>
      ) : (
        <div>
          <Button
            variant="primary"
            pending={busy}
            disabled={mode === "other" && !folder.trim()}
            onClick={() => void next()}
          >
            Next
          </Button>
        </div>
      )}
    </section>
  );
}

function Tools({
  packages,
  status,
  preset,
  setPreset,
  selected,
  setSelected,
  nodePms,
  setNodePms,
  trusted,
  trust,
  setTrust,
  onBack,
  onStart,
}: {
  packages: PackageView[];
  status: SetupStatus;
  preset: string | null;
  setPreset: (id: string) => void;
  selected: Selected;
  setSelected: (s: Selected) => void;
  nodePms: NodePackageManager[];
  setNodePms: (pms: NodePackageManager[]) => void;
  trusted: boolean;
  trust: boolean;
  setTrust: (on: boolean) => void;
  onBack: () => void;
  onStart: (packages: PackageView[], selected: Selected, trust: boolean) => Promise<void>;
}) {
  const [customize, setCustomize] = useState(false);
  const [busy, setBusy] = useState(false);
  const [missing, setMissing] = useState(status.missingPrerequisite);
  const rows = chosen(packages, selected);
  const downloads = rows.filter(({ p }) => !isInstalled(p));
  const total = downloads.reduce((sum, { v }) => sum + v.sizeBytes, 0);
  // Downloads are unpacked next to the archive before it's removed.
  const needed = total * 4;
  const noSpace = status.freeBytes !== null && needed > status.freeBytes;
  const needsRuntime = missing && (selected.php || selected.apache);
  const willTrust = trust && !trusted;

  const checkAgain = () =>
    ipc.getSetupStatus().then(
      (s) => setMissing(s.missingPrerequisite),
      () => undefined,
    );

  return (
    <section aria-labelledby="tools-heading" className="flex flex-col gap-5">
      <StepHeading id="tools-heading" focus>
        What will you build?
      </StepHeading>
      <fieldset className="grid gap-2 sm:grid-cols-2">
        <legend className="sr-only">What you build</legend>
        {PRESETS.map((p) => (
          <label
            key={p.id}
            className={`flex cursor-pointer gap-2 rounded-md border px-4 py-3 transition-colors hover:border-accent ${preset === p.id ? "border-accent bg-accent-subtle" : "border-border bg-surface-raised"}`}
          >
            <input
              type="radio"
              name="preset"
              className="mt-1 self-start"
              aria-label={p.label}
              aria-describedby={`preset-${p.id}`}
              checked={preset === p.id}
              onChange={() => setPreset(p.id)}
            />
            <span className="flex flex-col gap-0.5">
              <span className="font-semibold">{p.label}</span>
              <span id={`preset-${p.id}`} className="text-xs text-fg-muted">
                {p.description}
              </span>
            </span>
          </label>
        ))}
      </fieldset>

      <section aria-labelledby="gets-heading" className="flex flex-col gap-2">
        <h3 id="gets-heading" className="font-semibold">
          What gets set up
        </h3>
        <div className="divide-y divide-border rounded-md border border-border">
          <div className="flex flex-col gap-1 px-4 py-2.5">
            {trusted ? (
              <p className="flex items-center gap-2">
                <CircleCheck aria-hidden className="size-4 shrink-0 text-success" />
                HTTPS is ready: this computer already trusts Devluma&apos;s certificates.
              </p>
            ) : (
              <>
                <label className="flex items-center gap-2 font-medium">
                  <input
                    type="checkbox"
                    checked={trust}
                    aria-describedby="trust-hint"
                    onChange={(e) => setTrust(e.target.checked)}
                  />
                  HTTPS without browser warnings
                </label>
                <p id="trust-hint" className="ml-6 max-w-prose text-xs text-fg-muted">
                  {trust
                    ? "Devluma makes its own local certificate, and Windows asks you to confirm trusting it. It works only for local addresses such as .test, and you can remove the trust on the SSL Certificates page. Firefox may still warn: it keeps its own list."
                    : "Your sites still get https:// addresses, but browsers warn that they aren't secure."}
                </p>
              </>
            )}
          </div>
          {rows.map(({ p, v }) => (
            <div key={p.id} className="flex items-baseline justify-between gap-4 px-4 py-2.5">
              <span className="min-w-0">
                <span className="font-medium">{p.displayName}</span>{" "}
                <span className="font-mono text-xs">{v.version}</span>
                <span className="block text-xs text-fg-muted">
                  {PURPOSE[p.id]}. From {v.sourceHost}, license {p.license.id}.
                </span>
              </span>
              <span className="shrink-0 text-fg-muted">
                {isInstalled(p) ? "Installed" : formatBytes(v.sizeBytes)}
              </span>
            </div>
          ))}
        </div>
        <button
          type="button"
          aria-expanded={customize}
          aria-controls="customize"
          onClick={() => setCustomize(!customize)}
          className="flex items-center gap-1 self-start rounded font-medium text-accent hover:underline"
        >
          <ChevronRight
            aria-hidden
            className={`size-4 transition-transform ${customize ? "rotate-90" : ""}`}
          />
          Choose tools and versions myself
        </button>
        {customize && (
          <Customize
            packages={packages}
            selected={selected}
            setSelected={setSelected}
            nodePms={nodePms}
            setNodePms={setNodePms}
          />
        )}
      </section>

      {status.catalogProblems > 0 && (
        <p className="text-warning">The package catalog has problems; some packages may be unavailable.</p>
      )}
      {needsRuntime && (
        <div
          role="alert"
          className="flex gap-3 rounded-md border border-warning/40 bg-warning-subtle px-4 py-3"
        >
          <TriangleAlert aria-hidden className="mt-0.5 size-4 shrink-0 text-warning" />
          <div className="flex min-w-0 flex-col items-start gap-2">
            <p>
              {missing} isn&apos;t installed, and PHP and Apache need it. Install it from Microsoft first:{" "}
              <span className="font-mono text-xs break-all select-all">
                https://aka.ms/vs/17/release/vc_redist.x64.exe
              </span>
            </p>
            <Button onClick={() => void checkAgain()}>Check again</Button>
          </div>
        </div>
      )}

      {/* Stays in view, so the way forward never needs scrolling. */}
      <div className="sticky bottom-0 flex flex-col gap-2 border-t border-border bg-surface pt-4 pb-4">
        {noSpace && (
          <p role="alert" className="text-danger">
            Not enough free space in the chosen folder: this needs about {formatBytes(needed)} while
            installing.
          </p>
        )}
        <div className="flex flex-wrap items-center gap-3">
          <Button
            variant="primary"
            pending={busy}
            disabled={(rows.length === 0 && !willTrust) || noSpace || Boolean(needsRuntime)}
            onClick={() => {
              setBusy(true);
              void onStart(packages, selected, willTrust).finally(() => setBusy(false));
            }}
          >
            {total > 0 ? "Download and set up" : "Set up"}
          </Button>
          <Button onClick={onBack} disabled={busy}>
            Back
          </Button>
          <span aria-live="polite" className="text-fg-muted">
            {total > 0
              ? `Downloads about ${formatBytes(total)}. Every file is checked before it's used.`
              : rows.length > 0 || willTrust
                ? "Nothing to download."
                : "Everything here is set up already. Choose something else, or skip."}
          </span>
        </div>
      </div>
    </section>
  );
}

function Customize({
  packages,
  selected,
  setSelected,
  nodePms,
  setNodePms,
}: {
  packages: PackageView[];
  selected: Selected;
  setSelected: (s: Selected) => void;
  nodePms: NodePackageManager[];
  setNodePms: (pms: NodePackageManager[]) => void;
}) {
  const toggle = (p: PackageView, on: boolean, pickOneOf: string[]) => {
    const next = { ...selected };
    for (const id of on ? pickOneOf : [p.id]) delete next[id];
    const version = defaultVersion(p);
    if (on && version) next[p.id] = version;
    setSelected(next);
  };
  return (
    <div id="customize" className="flex flex-col gap-4 pl-5">
      {GROUPS.filter((g) => packages.some((p) => g.ids.includes(p.id))).map((g) => (
        <fieldset key={g.title} className="flex flex-col gap-1.5">
          <legend className="mb-1 font-medium">
            {g.title}
            {g.pickOne && <span className="font-normal text-fg-muted"> (one)</span>}
          </legend>
          {g.ids
            .flatMap((id) => packages.find((p) => p.id === id) ?? [])
            .map((p) => {
              const version = selected[p.id];
              const installed = isInstalled(p);
              return (
                <div key={p.id} className="flex min-h-8 flex-wrap items-center gap-3">
                  <label className="flex min-w-48 items-center gap-2">
                    <input
                      type="checkbox"
                      disabled={installed || !defaultVersion(p)}
                      checked={Boolean(version)}
                      onChange={(e) => toggle(p, e.target.checked, g.pickOne ? g.ids : [p.id])}
                    />
                    {p.displayName}
                  </label>
                  {installed ? (
                    <span className="text-xs text-fg-muted">Already installed</span>
                  ) : version ? (
                    <select
                      aria-label={`${p.displayName} version`}
                      value={version}
                      onChange={(e) => setSelected({ ...selected, [p.id]: e.target.value })}
                      className="rounded-md border border-border bg-surface px-2 py-1"
                    >
                      {p.versions
                        .filter((v) => !v.unavailableReason)
                        .map((v) => (
                          <option key={v.key} value={v.version}>
                            {v.version} ({formatBytes(v.sizeBytes)})
                          </option>
                        ))}
                    </select>
                  ) : null}
                  {p.id === "node" && version && (
                    <fieldset className="flex basis-full flex-wrap items-center gap-3 pl-6">
                      <legend className="sr-only">Package managers for Node.js</legend>
                      <span className="text-xs text-fg-muted">Also add:</span>
                      {NODE_PACKAGE_MANAGERS.map((pm) => (
                        <label key={pm.id} className="flex items-center gap-1.5">
                          <input
                            type="checkbox"
                            checked={nodePms.includes(pm.id)}
                            onChange={(e) =>
                              setNodePms(
                                e.target.checked ? [...nodePms, pm.id] : nodePms.filter((x) => x !== pm.id),
                              )
                            }
                          />
                          {pm.label}
                        </label>
                      ))}
                      <span className="text-xs text-fg-muted">
                        They download from npm the first time you use them.
                      </span>
                    </fieldset>
                  )}
                </div>
              );
            })}
        </fieldset>
      ))}
    </div>
  );
}

function Progress({
  running,
  onBack,
  onFinish,
}: {
  running: Running;
  onBack: () => void;
  onFinish: (path?: string) => void;
}) {
  const { operations } = useOperations();
  const op = operations.find((o) => o.operationId === running.operationId);
  const active = !op || isActive(op);
  const failedNow = operations.filter(
    (o) => o.status === "failed" && !running.before.includes(o.operationId),
  );
  const failed = running.keys.flatMap((key, i) => {
    const step = key
      ? failedNow.some((o) => o.targetId === key)
      : i === 0 && failedNow.some((o) => o.operationType === "trust_local_ca");
    return step ? [i] : [];
  });
  const ok = op?.status === "succeeded";
  // The package being installed reports its own progress ("Downloading", in bytes).
  const current = op?.current ?? 0;
  const install = operations.find(
    (o) => isActive(o) && o.targetId !== undefined && o.targetId === running.keys[current],
  );
  const detail =
    install?.phase && install.current !== undefined && (install.total ?? 0) >= 1_048_576
      ? `${install.phase}: ${formatBytes(install.current)} of ${formatBytes(install.total!)}`
      : (install?.phase ?? op?.phase);
  return (
    <section aria-labelledby="running-heading" className="flex flex-col items-start gap-4">
      <StepHeading key={active ? "active" : "finished"} id="running-heading" focus>
        {active ? "Setting up…" : ok ? "All set" : "Set up, with some problems"}
      </StepHeading>
      {active ? (
        <>
          <p className="max-w-prose text-fg-muted">
            Keep Devluma open. This takes a few minutes, depending on your connection.
          </p>
          <StepList plan={running} current={current} phase={detail} failed={failed} />
        </>
      ) : (
        <>
          {ok ? (
            <p className="max-w-prose">
              Everything is installed and running. Add a project next: say what you&apos;re building, and its
              folder, database and website are created for you.
            </p>
          ) : (
            <div
              role="alert"
              className="flex w-full gap-3 rounded-md border border-warning/40 bg-warning-subtle p-4"
            >
              <TriangleAlert aria-hidden className="mt-0.5 size-5 shrink-0 text-warning" />
              <p className="min-w-0 break-words whitespace-pre-wrap">
                {op.safeMessage ?? "Some steps didn't finish."}
              </p>
            </div>
          )}
          <div className="flex flex-wrap gap-2">
            {!ok && (
              <Button variant="primary" onClick={onBack}>
                Try again
              </Button>
            )}
            <Button variant={ok ? "primary" : "secondary"} onClick={() => onFinish("/projects/new")}>
              Add your first project
            </Button>
            <Button onClick={() => onFinish()}>Open Devluma</Button>
          </div>
        </>
      )}
    </section>
  );
}
