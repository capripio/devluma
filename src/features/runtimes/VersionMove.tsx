import type { VersionOption, VersionPlan } from "../../types/dto";

/** The version the backend suggests (the replacement of an outdated one, else one that's installed). */
export function suggestedVersion(plan: VersionPlan, preferred?: string): string {
  const pick =
    plan.options.find((o) => o.version === preferred) ??
    plan.options.find((o) => o.recommended) ??
    plan.options[0];
  return pick?.version ?? "";
}

/** `o` can't read the data folder of a service that uses the current version (ADR 0038). */
export const losesData = (plan: VersionPlan, o: VersionOption) =>
  plan.databaseServices.length > 0 && !o.keepsData;

function optionLabel(o: VersionOption): string {
  const direction = o.newer ? "newer" : "older";
  return `${o.version} (${direction}, ${o.installed ? "installed" : "will be installed"})`;
}

export function VersionSelect({
  plan,
  value,
  onChange,
  label,
  disabled = false,
}: {
  plan: VersionPlan;
  value: string;
  onChange: (version: string) => void;
  label: string;
  disabled?: boolean;
}) {
  return (
    <select
      aria-label={label}
      value={value}
      disabled={disabled}
      onChange={(e) => onChange(e.target.value)}
      className="rounded-md border border-border bg-surface px-2 py-1.5 text-sm"
    >
      {plan.options.map((o) => (
        <option key={`${o.version}-${o.architecture}`} value={o.version}>
          {optionLabel(o)}
        </option>
      ))}
    </select>
  );
}

/** What moves to `version`, in plain language. */
export function MoveSummary({
  plan,
  version,
  removes,
}: {
  plan: VersionPlan;
  version: string;
  removes: boolean;
}) {
  const nothing =
    !plan.clearsGlobalDefault &&
    plan.pinsCleared.length === 0 &&
    plan.blockingSites.length === 0 &&
    plan.movableServices.length === 0 &&
    plan.databaseServices.length === 0;
  return (
    <ul aria-label="Changes" className="list-inside list-disc space-y-1">
      {plan.clearsGlobalDefault && <li>{version} becomes the default.</li>}
      {plan.pinsCleared.length > 0 && (
        <li>
          Projects that switch to {version}: {plan.pinsCleared.join(", ")}.
        </li>
      )}
      {plan.blockingSites.length > 0 && (
        <li>Sites applied again with their project&apos;s version: {plan.blockingSites.join(", ")}.</li>
      )}
      {plan.movableServices.length + plan.databaseServices.length > 0 && (
        <li>
          Services that switch, restarting if they run:{" "}
          {[...plan.movableServices, ...plan.databaseServices].join(", ")}.
        </li>
      )}
      {nothing && !plan.singleVersion && <li>No project, site or service uses {plan.version}.</li>}
      {plan.packageId === "php" && (
        <li>
          Your php.ini changes are copied, unless {version}&apos;s php.ini was changed too or it rejects them.
        </li>
      )}
      {removes && plan.stops.length > 0 && <li>Stopped first: {plan.stops.join(", ")}.</li>}
      {removes && <li>{plan.version} is removed afterwards.</li>}
      {plan.notes.map((n) => (
        <li key={n}>{n}</li>
      ))}
    </ul>
  );
}
