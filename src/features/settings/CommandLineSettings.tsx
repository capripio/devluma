import { Link } from "react-router";
import { Snippet } from "../../components/Snippet";
import { SettingsSection } from "./PreferenceSections";

/** The `devluma` command (ADR 0034). Connecting AI tools has a page of its own. */
export function CommandLineSettings() {
  return (
    <SettingsSection id="cli-heading" title="Command line">
      <p className="text-fg-muted">
        In a terminal opened from Devluma, the <code>devluma</code> command starts services, chooses versions,
        and shows logs, mail and dumps. In a project&apos;s folder it knows which project you mean. It works
        while Devluma is open.
      </p>
      <Snippet title="Commands to try" text={"devluma help\ndevluma status\ndevluma use php 8.5"} />
      <p>
        AI tools can use the same actions.{" "}
        <Link to="/mcp" className="text-accent hover:underline">
          Connect an AI tool (MCP)
        </Link>
      </p>
    </SettingsSection>
  );
}
