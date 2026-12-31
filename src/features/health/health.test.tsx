import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { axeViolations, createMockAdapter, defaultHandlers, renderApp } from "../../test/utils";

const update = (overrides: Record<string, unknown> = {}) => ({
  installationId: "i1",
  packageId: "php",
  packageName: "PHP",
  from: "8.5.13",
  to: "8.5.14",
  architecture: "x64",
  blocked: null,
  ...overrides,
});

describe("health", () => {
  it("lists what needs attention with a way to fix it", async () => {
    const mock = createMockAdapter({
      ...defaultHandlers,
      get_health: () => ({
        level: "down",
        problems: [
          { message: "db stopped unexpectedly.", page: "/services/s1" },
          { message: "Not in the hosts file, so browsers can't open: a.test.", page: "/sites" },
        ],
      }),
    });
    const { container } = await renderApp("/", mock);
    const banner = await screen.findByRole("region", { name: "Needs attention" });
    expect(within(banner).getByRole("link", { name: "Open service" })).toHaveAttribute(
      "href",
      "/services/s1",
    );
    expect(screen.getByRole("link", { name: "2 problems need attention" })).toHaveAttribute("href", "/");
    expect(await axeViolations(container)).toEqual([]);
  });
});

describe("updates", () => {
  it("installs every update that isn't blocked", async () => {
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_updates: () => [
        update(),
        update({ installationId: "i2", packageName: "Meilisearch", blocked: "It can't read the data." }),
      ],
      install_updates: () => ({ operationId: "op-u" }),
    });
    await renderApp("/runtimes", mock);
    expect(await screen.findByRole("heading", { name: "2 updates available" })).toBeInTheDocument();
    expect(screen.getByText("It can't read the data.")).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "Install all updates (1)" }));
    expect(mock.calls.some((c) => c.command === "install_updates")).toBe(true);
  });
});

describe("service versions", () => {
  const db = {
    id: "s1",
    packageInstallationId: "i1",
    instanceName: "db",
    serviceType: "database",
    lifecycleAdapter: "mariadb",
    desiredState: "running",
    observedState: "running",
    port: 3306,
    adminPort: null,
    bindAddress: "127.0.0.1",
    configPath: null,
    dataPath: String.raw`C:\Devluma\data\mariadb\db`,
    pid: 10,
    processStartedAt: null,
    healthStatus: "healthy",
    lastExitCode: null,
    lastErrorCode: null,
    jobName: null,
    updatedAt: "2026-12-31T00:00:00Z",
    role: "database",
    packageId: "mariadb",
    packageName: "MariaDB",
    version: "11.8.9",
    portConflicts: [],
  };

  it("says what happens to the data before switching", async () => {
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_services: () => [db],
      list_service_versions: () => [
        { installationId: "i1", version: "11.8.9", current: true, sameData: true, hasData: false },
        { installationId: "i2", version: "11.4.13", current: false, sameData: false, hasData: false },
      ],
      switch_service_version: () => ({ operationId: "op-s" }),
    });
    await renderApp("/services/s1", mock);
    const user = userEvent.setup();
    await user.click(await screen.findByRole("button", { name: "Switch…" }));
    const dialog = await screen.findByRole("dialog");
    expect(dialog).toHaveTextContent("new, empty data folder");
    expect(dialog).toHaveTextContent("comes back when you switch back");
    await user.click(within(dialog).getByRole("button", { name: "Switch to 11.4.13" }));
    expect(mock.calls.find((c) => c.command === "switch_service_version")?.args).toEqual({
      serviceId: "s1",
      installationId: "i2",
    });
  });
});
