import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import {
  axeViolations,
  createMockAdapter,
  defaultHandlers,
  preferencesView,
  renderApp,
} from "../../test/utils";

describe("AI tools page", () => {
  it("writes a setup prompt once the user agreed", async () => {
    const { container } = await renderApp("/mcp");
    const user = userEvent.setup();
    expect(screen.getByRole("link", { name: "AI Tools (MCP)" })).toHaveAttribute("aria-current", "page");
    const generate = await screen.findByRole("button", { name: "Generate Prompt" });
    expect(generate).toBeDisabled();
    await user.click(screen.getByRole("checkbox", { name: /sent to its AI service/ }));
    await user.click(generate);
    const box = screen.getByRole("region", { name: "Setup prompt" });
    expect(box).toHaveTextContent(
      'claude mcp add --scope user devluma -- "C:\\Devluma\\devluma-cli.exe" mcp',
    );
    expect(await navigator.clipboard.readText()).toContain("claude mcp add");
    expect(await screen.findByText(/Copied/)).toBeInTheDocument();
    expect(await axeViolations(container)).toEqual([]);
  });

  it("shows manual configuration with a path that survives JSON and TOML", async () => {
    await renderApp("/mcp");
    const user = userEvent.setup();
    await user.click(await screen.findByRole("tab", { name: "Cursor" }));
    await user.click(screen.getByRole("button", { name: "Prefer manual configuration?" }));
    const panel = screen.getByRole("tabpanel");
    expect(panel).toHaveTextContent('"command": "C:\\\\Devluma\\\\devluma-cli.exe"');
    await user.click(screen.getByRole("tab", { name: "Codex" }));
    await user.click(screen.getByRole("button", { name: "Prefer manual configuration?" }));
    expect(screen.getByRole("tabpanel")).toHaveTextContent("command = 'C:\\Devluma\\devluma-cli.exe'");
    await user.click(screen.getByRole("tab", { name: "Claude Desktop" }));
    expect(screen.getByRole("button", { name: "Generate Configuration" })).toBeInTheDocument();
  });

  it("shows only a way to turn it on while access is off", async () => {
    let on = true;
    const mock = createMockAdapter({
      ...defaultHandlers,
      get_preferences: () => preferencesView({ mcpEnabled: on, domainSuffix: "local" }),
      set_preferences: (args) => {
        on = (args as { preferences: { mcpEnabled: boolean } }).preferences.mcpEnabled;
        return preferencesView({ mcpEnabled: on });
      },
    });
    const { container } = await renderApp("/mcp", mock);
    const user = userEvent.setup();
    const access = await screen.findByRole("region", { name: "Turn off MCP access" });
    await user.click(within(access).getByRole("button", { name: "Turn off" }));
    const turnOn = await screen.findByRole("button", { name: "Turn on Devluma MCP" });
    expect(screen.queryByRole("tab")).not.toBeInTheDocument();
    expect(await axeViolations(container)).toEqual([]);
    // Other preferences are kept.
    expect(mock.calls.find((c) => c.command === "set_preferences")?.args).toMatchObject({
      preferences: { mcpEnabled: false, domainSuffix: "local" },
    });
    await user.click(turnOn);
    expect(await screen.findByRole("tab", { name: "Claude Code" })).toBeInTheDocument();
  });

  it("says so when the program is missing", async () => {
    const info = { name: "Devluma", version: "1.0.0", os: "windows", arch: "x86_64", debugBuild: false };
    await renderApp("/mcp", createMockAdapter({ ...defaultHandlers, get_app_info: () => info }));
    expect(await screen.findByText(/devluma-cli.exe is missing/)).toBeInTheDocument();
  });
});
