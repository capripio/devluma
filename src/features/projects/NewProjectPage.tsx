import { useEffect, useRef, useState } from "react";
import { Link } from "react-router";
import { useStartupStatus } from "../../app/startup";
import { Button } from "../../components/Button";
import { ErrorPanel } from "../../components/ErrorPanel";
import { ipc } from "../../lib/ipc";
import { useAsync } from "../../lib/useAsync";
import type { ProjectKind, ProjectSetupPlan, ProjectSetupRequest, UnaddedFolder } from "../../types/dto";
import { KINDS, kindInfo } from "./projectKinds";
import { ProjectSetupForm } from "./ProjectSetupForm";
import { ProjectSetupProgress } from "./ProjectSetupProgress";

interface Running {
  operationId: string;
  projectId: string;
  request: ProjectSetupRequest;
  plan: ProjectSetupPlan;
}

/**
 * Add project (ADR 0025): what are you building → a name, with the whole stack chosen → one
 * click, and Devluma downloads, sets up and starts it. The backend makes every default; this
 * page only sends what the user changed.
 */
export function NewProjectPage() {
  const [request, setRequest] = useState<ProjectSetupRequest | null>(null);
  // Code already in `www` whose files don't say what it is: the user picks the kind.
  const [unknownFolder, setUnknownFolder] = useState<string | null>(null);
  const [running, setRunning] = useState<Running | null>(null);

  const choose = (kind: ProjectKind, folder?: string) => {
    setUnknownFolder(null);
    setRequest({ kind, name: folder ?? "", ...(folder ? { folder } : {}) });
  };

  let screen;
  let title;
  if (running) {
    title = running.request.name.trim();
    screen = <ProjectSetupProgress {...running} onBack={() => setRunning(null)} />;
  } else if (request) {
    title = request.folder && request.name ? `Add ${request.name}` : `New ${kindInfo(request.kind).noun}`;
    screen = (
      <ProjectSetupForm
        request={request}
        onChange={setRequest}
        onBack={() => setRequest(null)}
        onStarted={(started, plan) => setRunning({ ...started, request, plan })}
      />
    );
  } else if (unknownFolder) {
    title = `What kind of project is ${unknownFolder}?`;
    screen = (
      <div className="flex flex-col items-start gap-4">
        <KindList
          kinds={KINDS.filter((k) => !k.app)}
          label="Kind of project"
          onChoose={(kind) => choose(kind, unknownFolder)}
        />
        <Button onClick={() => setUnknownFolder(null)}>Back</Button>
      </div>
    );
  } else {
    title = "What are you building?";
    screen = (
      <ChooseKind
        onChoose={(kind) => choose(kind)}
        onFolder={(f) => (f.kind ? choose(f.kind, f.folder) : setUnknownFolder(f.folder))}
      />
    );
  }

  return (
    <div className="flex min-w-0 flex-1 flex-col gap-5 overflow-y-auto px-7 py-6">
      <div className="flex w-full max-w-5xl flex-col gap-5">
        <nav aria-label="Breadcrumb" className="-mb-3 text-sm">
          <Link to="/projects" className="text-accent hover:underline">
            Projects
          </Link>
        </nav>
        <ScreenHeading
          title={title}
          screen={running ? "progress" : request ? "form" : (unknownFolder ?? "kind")}
        />
        {screen}
      </div>
    </div>
  );
}

/** The page's heading; it takes focus when the screen changes, so nobody is left behind. */
function ScreenHeading({ title, screen }: { title: string; screen: string }) {
  const ref = useRef<HTMLHeadingElement>(null);
  const shown = useRef(screen);
  useEffect(() => {
    if (shown.current === screen) return;
    shown.current = screen;
    // The form puts the cursor in the name field itself.
    if (screen !== "form") ref.current?.focus();
  }, [screen]);
  return (
    <h1
      ref={ref}
      tabIndex={-1}
      className="font-display text-2xl font-semibold tracking-tight break-words outline-none"
    >
      {title}
    </h1>
  );
}

function KindList({
  kinds,
  label,
  onChoose,
}: {
  kinds: typeof KINDS;
  label: string;
  onChoose: (kind: ProjectKind) => void;
}) {
  return (
    <ul
      aria-label={label}
      className={`grid w-full gap-2 sm:grid-cols-2 ${kinds.length === 4 ? "split:grid-cols-4" : "wide:grid-cols-3"}`}
    >
      {kinds.map((k) => (
        <li key={k.kind} className="flex">
          <button
            type="button"
            onClick={() => onChoose(k.kind)}
            aria-label={k.label}
            aria-describedby={`kind-${k.kind}`}
            className="flex flex-1 flex-col gap-1 rounded-md border border-border bg-surface-raised px-4 py-3 text-left transition-colors hover:border-accent hover:bg-accent-subtle"
          >
            <span className="font-semibold">{k.label}</span>
            <span id={`kind-${k.kind}`} className="flex flex-col gap-1 text-sm text-fg-muted">
              <span>{k.description}</span>
              <span className="text-xs">{k.gets}</span>
            </span>
          </button>
        </li>
      ))}
    </ul>
  );
}

function ChooseKind({
  onChoose,
  onFolder,
}: {
  onChoose: (kind: ProjectKind) => void;
  onFolder: (folder: UnaddedFolder) => void;
}) {
  const projectsDir = useStartupStatus()?.projectsDir ?? "www";
  const folders = useAsync(ipc.listUnaddedFolders);
  return (
    <>
      <p className="-mt-3 max-w-prose text-sm text-fg-muted">
        Pick one. Devluma downloads what&apos;s missing, sets it up and starts it.
      </p>
      <section aria-labelledby="kind-app" className="flex flex-col gap-2">
        <h2 id="kind-app" className="text-sm font-semibold">
          Start with a ready-made app
        </h2>
        <KindList kinds={KINDS.filter((k) => k.app)} label="Ready-made apps" onChoose={onChoose} />
      </section>
      <section aria-labelledby="kind-own" className="flex flex-col gap-2">
        <h2 id="kind-own" className="text-sm font-semibold">
          Write your own
        </h2>
        <KindList kinds={KINDS.filter((k) => !k.app)} label="Your own code" onChoose={onChoose} />
      </section>
      <section aria-labelledby="kind-existing" className="flex flex-col items-start gap-2 text-sm">
        <h2 id="kind-existing" className="font-semibold">
          Use code you already have
        </h2>
        {folders.status === "error" && <ErrorPanel error={folders.error} onRetry={folders.reload} />}
        {folders.status === "success" && folders.data.length > 0 && (
          <ul
            aria-label="Folders in www"
            className="w-full divide-y divide-border rounded-md border border-border"
          >
            {folders.data.map((f) => (
              <li key={f.folder} className="flex items-center gap-3 px-4 py-2">
                <span className="min-w-0 flex-1 truncate font-mono text-xs">{f.folder}</span>
                <span className="text-fg-muted">{f.kind ? f.label : "Kind not recognized"}</span>
                <Button onClick={() => onFolder(f)} aria-label={`Add ${f.folder}`}>
                  Add
                </Button>
              </li>
            ))}
          </ul>
        )}
        <p className="max-w-prose text-fg-muted">
          Copy or clone it into <span className="font-mono text-xs break-all select-all">{projectsDir}</span>{" "}
          and it&apos;s listed here. Your files stay as they are.
        </p>
        <Button onClick={folders.refresh}>Check the folder again</Button>
      </section>
    </>
  );
}
