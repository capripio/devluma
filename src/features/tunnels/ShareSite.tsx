import { useState } from "react";
import { encode } from "uqr";
import { Button } from "../../components/Button";
import { CopyButton } from "../../components/CopyButton";
import { ipc } from "../../lib/ipc";
import { toAppError } from "../../lib/ipc/errors";
import type { SiteView, TunnelView } from "../../types/dto";

/** Shown while a site is public, so stopping is always one click away. */
export function StopSharingButton({ site, onChanged }: { site: SiteView; onChanged: () => void }) {
  const [stopping, setStopping] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const stop = () => {
    setStopping(true);
    setError(null);
    ipc.stopTunnel(site.id).then(
      () => {
        setStopping(false);
        onChanged();
      },
      (e: unknown) => {
        setStopping(false);
        setError(toAppError(e).message);
      },
    );
  };

  return (
    <div className="flex flex-col gap-1">
      <Button pending={stopping} onClick={stop} aria-label={`Stop sharing ${site.domain}`}>
        Stop sharing
      </Button>
      {error && <span className="text-xs text-danger">{error}</span>}
    </div>
  );
}

/** The public address of a shared site, shown under its local URL. */
export function SharedAddress({ tunnel }: { tunnel: TunnelView | undefined }) {
  const [showCode, setShowCode] = useState(false);
  if (!tunnel) return null;
  if (!tunnel.running) {
    return <p className="text-xs text-danger">Sharing stopped. {tunnel.lastError}</p>;
  }
  if (!tunnel.publicUrl) return null;
  const until = new Date(tunnel.endsAt).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  return (
    <div className="flex flex-col gap-1 text-xs">
      <div className="flex flex-wrap items-center gap-1">
        <span className="rounded bg-warning/15 px-1 font-medium text-warning">Public</span>
        <span className="font-mono break-all">{tunnel.publicUrl}</span>
        <CopyButton value={tunnel.publicUrl} label={`public address of ${tunnel.domain}`} />
        <Button
          onClick={() => setShowCode((s) => !s)}
          aria-expanded={showCode}
          aria-label={`QR code for ${tunnel.domain}`}
        >
          QR code
        </Button>
      </div>
      <p className="text-fg-muted">
        Until {until}.{" "}
        {tunnel.allowed.length > 0
          ? `Only ${tunnel.allowed.join(", ")}.`
          : "Anyone with the address can open it."}
        {tunnel.showErrors && " Visitors see error details."}
        {tunnel.provider === "cloudflare" && " A new address can take up to a minute to work."}
      </p>
      {showCode && <QrCode text={tunnel.publicUrl} label={`QR code of ${tunnel.publicUrl}`} />}
    </div>
  );
}

/** Dark on white in both themes: phone cameras don't reliably read inverted codes. */
function QrCode({ text, label }: { text: string; label: string }) {
  const { data, size } = encode(text, { border: 4 });
  const path = data.flatMap((row, y) => row.map((on, x) => (on ? `M${x} ${y}h1v1h-1z` : ""))).join("");
  return (
    <svg
      role="img"
      aria-label={label}
      viewBox={`0 0 ${size} ${size}`}
      shapeRendering="crispEdges"
      className="size-40"
    >
      <rect width={size} height={size} fill="#fff" />
      <path d={path} fill="#000" />
    </svg>
  );
}
