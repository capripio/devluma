import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { axeViolations, createMockAdapter, defaultHandlers, renderApp } from "../../test/utils";

const web = {
  id: "w1",
  packageInstallationId: "i1",
  instanceName: "nginx",
  serviceType: "web_server",
  lifecycleAdapter: "nginx",
  desiredState: "running",
  observedState: "running",
  port: 80,
  bindAddress: "127.0.0.1",
  configPath: null,
  dataPath: null,
  pid: 1,
  processStartedAt: null,
  healthStatus: "healthy",
  lastExitCode: null,
  lastErrorCode: null,
  jobName: null,
  adminPort: null,
  updatedAt: "2026-12-31T10:00:00.000Z",
  role: "web_server",
  packageId: "nginx",
  packageName: "Nginx",
  version: "1.30.5",
  portConflicts: [],
};
const folder = (name: string, extra = {}) => ({
  folder: name,
  label: "Laravel",
  kind: "php",
  domain: `${name}.test`,
  problem: null,
  ...extra,
});

describe("new folders in www", () => {
  it("gives the chosen folders a site in one go", async () => {
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_services: () => [web],
      list_unadded_folders: () => [
        folder("blog"),
        folder("shop"),
        folder("notes", { label: "Unknown", kind: null, problem: "Devluma doesn't recognize it." }),
      ],
      add_folder_sites: () => ({ operationId: "op1" }),
    });
    const { container } = await renderApp("/projects", mock);
    const panel = await screen.findByRole("region", { name: "New folders in www" });
    expect(within(panel).getByRole("checkbox", { name: /notes/ })).toBeDisabled();
    expect(await within(panel).findByRole("button", { name: "Create 2 sites" })).toBeEnabled();
    expect(await axeViolations(container)).toEqual([]);
    await userEvent.click(within(panel).getByRole("checkbox", { name: /shop/ }));
    await userEvent.click(within(panel).getByRole("button", { name: "Create site" }));
    await waitFor(() => expect(mock.calls.some((c) => c.command === "add_folder_sites")).toBe(true));
    const sent = mock.calls.find((c) => c.command === "add_folder_sites")?.args as { request: object };
    expect(sent.request).toMatchObject({ folders: ["blog"], webServerServiceId: "w1" });
  });

  it("shows nothing without new folders", async () => {
    await renderApp("/projects");
    expect(await screen.findByText("No projects yet")).toBeInTheDocument();
    expect(screen.queryByText("New folders in www")).not.toBeInTheDocument();
  });
});
