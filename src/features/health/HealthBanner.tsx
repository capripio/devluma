import { TriangleAlert } from "lucide-react";
import { Link } from "react-router";
import { useHealth } from "./useHealth";

/** What needs attention and where to fix it; nothing while all is well. */
export function HealthBanner() {
  const health = useHealth();
  if (!health || health.problems.length === 0) return null;
  const down = health.level === "down";
  return (
    <section
      aria-labelledby="health-heading"
      className={`flex gap-3 rounded-md border p-4 text-sm ${down ? "border-danger/40 bg-danger-subtle" : "border-warning/40 bg-warning-subtle"}`}
    >
      <TriangleAlert
        aria-hidden
        className={`mt-0.5 size-5 shrink-0 ${down ? "text-danger" : "text-warning"}`}
      />
      <div className="flex flex-col gap-1">
        <h2 id="health-heading" className="font-semibold">
          Needs attention
        </h2>
        <ul className="flex flex-col gap-1">
          {health.problems.map((p) => (
            <li key={p.message}>
              {p.message}{" "}
              <Link to={p.page} className="font-medium underline">
                {p.page.startsWith("/services/") ? "Open service" : "Open sites"}
              </Link>
            </li>
          ))}
        </ul>
      </div>
    </section>
  );
}
