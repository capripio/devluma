import * as Tabs from "@radix-ui/react-tabs";
import { Copy, TriangleAlert } from "lucide-react";
import { useState } from "react";
import { Button } from "../../components/Button";
import { CopyButton } from "../../components/CopyButton";
import { ErrorPanel } from "../../components/ErrorPanel";
import { LoadingState } from "../../components/LoadingState";
import { Snippet } from "../../components/Snippet";
import { ipc } from "../../lib/ipc";
import { toAppError, type AppError } from "../../lib/ipc/errors";
import { useAsync } from "../../lib/useAsync";
import { MCP_CLIENTS, type McpClient } from "./clients";

const link = "self-start text-sm text-accent hover:underline";
const tab =
  "rounded-full border border-transparent px-3 py-1.5 text-sm font-medium text-fg-muted transition-colors hover:text-fg data-[state=active]:border-border data-[state=active]:bg-surface-raised data-[state=active]:text-fg";

/** Connecting AI tools to Devluma's MCP server (ADR 0034). Devluma edits no other program's settings. */
export function McpPage() {
  const info = useAsync(ipc.getAppInfo);
  const prefs = useAsync(ipc.getPreferences);
  const [about, setAbout] = useState(false);
  const failed = [info, prefs].find((q) => q.status === "error");
  const enabled = prefs.status === "success" && prefs.data.preferences.mcpEnabled;
  const off = prefs.status === "success" && !prefs.data.preferences.mcpEnabled;
  const cli = info.status === "success" ? info.data.cliPath : null;
  const setEnabled = async (mcpEnabled: boolean) => {
    // Read again: Settings may have changed something else since this page opened.
    const { preferences } = await ipc.getPreferences();
    await ipc.setPreferences({ ...preferences, mcpEnabled });
    prefs.refresh();
  };

  return (
    <div className="mx-auto flex w-full max-w-3xl flex-col gap-8 py-6">
      <header className="flex flex-col items-center gap-2 text-center">
        <h1 className="font-display text-2xl font-semibold tracking-tight">Devluma MCP</h1>
        <p className="text-sm text-pretty">
          {off
            ? "Let connected AI agents see what Devluma runs on this computer, and work with your local sites and services."
            : "Connect any AI agent to Devluma and let it work with your local sites and services."}{" "}
          <button
            type="button"
            className="text-accent hover:underline"
            aria-expanded={about}
            aria-controls="mcp-about"
            onClick={() => setAbout(!about)}
          >
            What is MCP?
          </button>
        </p>
        <div id="mcp-about" hidden={!about} className="max-w-prose text-sm text-pretty text-fg-muted">
          The Model Context Protocol (MCP) is a standard way for AI tools to use other programs. A connected
          tool can see your projects, sites, services and databases, read logs, dumps and caught mail, start
          and stop services, install versions, create databases, and add folders from www. It can&apos;t
          remove anything or share a site on the internet.
        </div>
      </header>

      {failed?.status === "error" && <ErrorPanel error={failed.error} onRetry={failed.reload} />}
      {!failed && (info.status !== "success" || prefs.status !== "success") && (
        <LoadingState label="Loading…" shape="panel" rows={5} />
      )}

      {info.status === "success" && prefs.status === "success" && off && (
        <div className="flex flex-col items-center gap-8">
          <AccessButton on save={setEnabled} />
          <p className="max-w-sm text-center text-xs leading-relaxed text-pretty text-fg-muted">
            Agents you connected before can use Devluma again. You can turn this off at any time.
          </p>
        </div>
      )}

      {info.status === "success" && enabled && (
        <>
          {!cli && (
            <div role="status" className="flex items-start gap-3 rounded-lg bg-warning-subtle p-4 text-sm">
              <TriangleAlert aria-hidden className="mt-0.5 size-4 shrink-0 text-warning" />
              <p>
                devluma-cli.exe is missing from Devluma&apos;s folder. Install Devluma again to get it back.
              </p>
            </div>
          )}
          <Tabs.Root defaultValue={MCP_CLIENTS[0]!.id} className="flex flex-col gap-8">
            <Tabs.List
              aria-label="AI tool"
              className="flex flex-wrap justify-center gap-1 self-center rounded-3xl border border-border p-2"
            >
              {MCP_CLIENTS.map((c) => (
                <Tabs.Trigger key={c.id} value={c.id} className={tab}>
                  {c.name}
                </Tabs.Trigger>
              ))}
            </Tabs.List>
            {MCP_CLIENTS.map((c) => (
              <Tabs.Content key={c.id} value={c.id}>
                <Connect client={c} cli={cli} />
              </Tabs.Content>
            ))}
          </Tabs.Root>
          <section
            aria-labelledby="mcp-access"
            className="flex flex-col items-start gap-2 border-t border-border pt-8 text-sm"
          >
            <h2 id="mcp-access" className="font-display text-base font-semibold">
              Turn off MCP access
            </h2>
            <p>Agents won&apos;t be able to reach the MCP server until you turn this back on.</p>
            <AccessButton on={false} save={setEnabled} />
          </section>
        </>
      )}
    </div>
  );
}

function Connect({ client: c, cli }: { client: McpClient; cli: string | null | undefined }) {
  const [agreed, setAgreed] = useState(false);
  const [text, setText] = useState<string | null>(null);
  const [copied, setCopied] = useState<boolean | null>(null);
  const [manual, setManual] = useState(false);
  const what = c.output === "prompt" ? "Prompt" : "Configuration";

  const generate = () => {
    if (!cli) return;
    const next = c.generate(cli);
    setText(next);
    navigator.clipboard.writeText(next).then(
      () => setCopied(true),
      () => setCopied(false),
    );
  };

  return (
    <div className="flex flex-col gap-6">
      <div className="grid gap-8 md:grid-cols-2">
        <div className="flex flex-col gap-4 text-sm">
          <h2 className="font-display text-lg font-semibold">Connect Devluma to {c.name}</h2>
          <p className="leading-relaxed text-pretty">{c.instructions}</p>
          <label className="flex items-start gap-3">
            <input
              type="checkbox"
              className="mt-1"
              checked={agreed}
              onChange={(e) => setAgreed(e.target.checked)}
            />
            <span>
              I understand that what the tool reads from Devluma, including logs and caught mail, is sent to
              its AI service.
            </span>
          </label>
          <Button variant="primary" onClick={generate} disabled={!cli || !agreed}>
            <Copy aria-hidden className="size-4" />
            Generate {what}
          </Button>
          <p aria-live="polite" className="text-fg-muted empty:hidden">
            {copied === true && "Copied. Paste it now."}
            {copied === false && "Couldn't copy it. Select the text and copy it yourself."}
          </p>
          <button type="button" className={link} aria-expanded={manual} onClick={() => setManual(!manual)}>
            Prefer manual configuration?
          </button>
        </div>
        <section
          aria-label={`Setup ${what.toLowerCase()}`}
          className="relative min-h-64 rounded-md border border-border bg-surface-raised p-4"
        >
          {text && cli ? (
            <>
              <div className="absolute top-2 right-2">
                <CopyButton value={text} label={`setup ${what.toLowerCase()}`} />
              </div>
              <pre className="pr-8 font-mono text-xs leading-relaxed break-words whitespace-pre-wrap">
                {text}
              </pre>
            </>
          ) : (
            <p className="font-mono text-xs leading-relaxed text-fg-muted">
              Your setup {what.toLowerCase()} will appear here after you generate it.
            </p>
          )}
        </section>
      </div>
      {manual && cli && (
        <div className="flex flex-col gap-2 text-sm">
          <p className="text-fg-muted">{c.manual.steps}</p>
          <Snippet title={c.manual.title} text={c.manual.text(cli)} />
        </div>
      )}
    </div>
  );
}

/** Turns MCP access on or off. */
function AccessButton({ on, save }: { on: boolean; save: (on: boolean) => Promise<void> }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<AppError | null>(null);
  const change = () => {
    setBusy(true);
    setError(null);
    save(on)
      .catch((e: unknown) => setError(toAppError(e)))
      .finally(() => setBusy(false));
  };
  return (
    <>
      {on ? (
        <Button variant="primary" onClick={change} disabled={busy}>
          Turn on Devluma MCP
        </Button>
      ) : (
        <button
          type="button"
          onClick={change}
          disabled={busy}
          className="inline-flex min-h-8 items-center rounded border border-danger px-3 py-1 text-sm font-medium text-danger transition-colors hover:bg-danger-subtle disabled:opacity-60"
        >
          Turn off
        </button>
      )}
      {error && <ErrorPanel error={error} />}
    </>
  );
}
