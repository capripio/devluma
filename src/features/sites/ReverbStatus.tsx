import { Link } from "react-router";
import { EnvLines } from "../../components/EnvLines";
import { ServiceStatusBadge } from "../../components/StatusBadge";
import { reverbEnv } from "../../lib/laravelEnv";
import type { SiteView } from "../../types/dto";

/** Laravel Reverb of a site: its state, and the `.env` lines that connect the app to it. */
export function ReverbStatus({ site }: { site: SiteView }) {
  const { reverb } = site;
  if (!reverb) return null;
  return (
    <span className="flex flex-wrap items-center gap-x-2 gap-y-1 text-xs">
      <span className="text-fg-muted">Laravel Reverb</span>
      <ServiceStatusBadge state={reverb.state} />
      <Link
        to={`/services/${reverb.serviceId}`}
        className="text-accent hover:underline"
        aria-label={`Manage Reverb of ${site.domain}`}
      >
        Manage Reverb
      </Link>
      {reverb.port !== null && (
        <span className="basis-full">
          <EnvLines
            lines={reverbEnv(reverb.port, site.httpsUrl ?? site.url)}
            label={`.env settings for Reverb on ${site.domain}`}
            hint="Replace the same lines in the project's .env, then build its scripts again (npm run build)."
          />
        </span>
      )}
    </span>
  );
}
