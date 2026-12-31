import { Link } from "react-router";
import { ServiceStatusBadge } from "../../components/StatusBadge";
import type { SiteView } from "../../types/dto";

/** The Node.js app Devluma runs for a site, linking to its start/stop buttons and output. */
export function NodeAppStatus({ app, domain }: { app: NonNullable<SiteView["nodeApp"]>; domain: string }) {
  return (
    <span className="flex flex-wrap items-center gap-x-2 gap-y-1 text-xs">
      <span className="font-mono text-fg-muted">npm run {app.script}</span>
      <ServiceStatusBadge state={app.state} />
      <Link
        to={`/services/${app.serviceId}`}
        className="text-accent hover:underline"
        aria-label={`Manage the app of ${domain}`}
      >
        Manage app
      </Link>
      <span className="basis-full text-fg-muted">
        {app.state === "running" || app.state === "degraded"
          ? "Stops after 30 minutes without use."
          : app.state === "stopped" && "Starts on the next visit, unless you stopped it yourself."}
      </span>
    </span>
  );
}
