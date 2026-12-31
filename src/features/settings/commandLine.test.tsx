import { screen } from "@testing-library/react";
import { expect, it } from "vitest";
import { axeViolations, renderApp } from "../../test/utils";

it("explains the command and points to the AI tools page", async () => {
  const { container } = await renderApp("/settings/command-line");
  expect(await screen.findByRole("region", { name: "Command line" })).toHaveTextContent("devluma status");
  expect(screen.getByRole("link", { name: "Connect an AI tool (MCP)" })).toHaveAttribute("href", "/mcp");
  expect(await axeViolations(container)).toEqual([]);
});
