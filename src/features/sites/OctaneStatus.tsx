import { Link } from "react-router";
import { ServiceStatusBadge } from "../../components/StatusBadge";
import type { SiteView } from "../../types/dto";

/** Laravel Octane of a site: its state, and where to restart it after code changes. */
export function OctaneStatus({ site }: { site: SiteView }) {
  const { octane } = site;
  if (!octane) return null;
  return (
    <span className="flex flex-wrap items-center gap-x-2 gap-y-1 text-xs">
      <span className="text-fg-muted">Laravel Octane</span>
      <ServiceStatusBadge state={octane.state} />
      <Link
        to={`/services/${octane.serviceId}`}
        className="text-accent hover:underline"
        aria-label={`Manage Octane of ${site.domain}`}
      >
        Manage Octane
      </Link>
      <span className="basis-full text-fg-muted">Restart it after changing PHP code or .env.</span>
    </span>
  );
}
