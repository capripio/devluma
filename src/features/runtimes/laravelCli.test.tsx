import { act, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import {
  axeViolations,
  catalogView,
  createMockAdapter,
  defaultHandlers,
  packageView,
  renderApp,
  versionView,
} from "../../test/utils";

const installed = (id: string, version: string) => ({
  installation: {
    id,
    status: "installed",
    installPath: `D:\\Devluma\\bin\\laravel-cli\\${version}-x64`,
    isGlobalDefault: true,
    installedAt: "2026-12-07T10:00:00.000Z",
  },
});

const cli = (version: string) =>
  packageView("laravel-cli", [versionView("laravel-cli", version, installed("i-cli", version))], {
    displayName: "Laravel CLI",
    category: "tool",
  });

const status = (overrides: Record<string, unknown> = {}) => ({
  current: {
    installationId: "i-cli",
    version: "0.5.1",
    installPath: "D:\\Devluma\\bin\\laravel-cli\\0.5.1-x64",
  },
  latest: {
    version: "0.5.2",
    published: "2026-12-06",
    releaseUrl: "https://github.com/laravel/cli-releases/releases/tag/v0.5.2",
  },
  updateAvailable: true,
  latestInstalled: false,
  checkedAt: "2026-12-07T10:00:00.000Z",
  checkError: null,
  ...overrides,
});

describe("Laravel CLI updates", () => {
  const progress = {
    operationId: "op-cli",
    operationType: "update_laravel_cli",
    targetId: "laravel-cli",
    startedAt: "2026-12-07T10:00:00.000Z",
  };

  it("says when the installed CLI is outdated and updates it", async () => {
    let current = status();
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_packages: () => catalogView([cli("0.5.1")]),
      get_laravel_cli_status: () => current,
      update_laravel_cli: () => ({ operationId: "op-cli" }),
    });
    const { container } = await renderApp("/runtimes/laravel-cli", mock);
    const section = await screen.findByRole("region", { name: "Using the Laravel CLI" });
    expect(await within(section).findByText(/Laravel CLI 0.5.2 is available/)).toBeInTheDocument();
    expect(section).toHaveTextContent("Devluma's terminals use 0.5.1");
    expect(await axeViolations(container)).toEqual([]);

    await userEvent.click(within(section).getByRole("button", { name: "Update to 0.5.2" }));
    act(() => mock.emit("operation://progress", { ...progress, status: "running", phase: "Downloading" }));
    expect(await within(section).findByText("Downloading")).toBeInTheDocument();

    current = status({
      current: {
        installationId: "i-new",
        version: "0.5.2",
        installPath: "D:\\Devluma\\bin\\laravel-cli\\0.5.2-x64",
      },
      updateAvailable: false,
    });
    act(() => mock.emit("operation://progress", { ...progress, status: "succeeded" }));
    expect(
      await within(section).findByText(/New Devluma terminals use .*the previous version was removed/),
    ).toBeInTheDocument();
    await waitFor(() => expect(section).toHaveTextContent("Up to date: 0.5.2 is the latest release."));
    expect(mock.calls.some((c) => c.command === "update_laravel_cli")).toBe(true);
  });

  it("switches to a release of the user's choice", async () => {
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_packages: () => catalogView([cli("0.5.1")]),
      get_laravel_cli_status: () => status(),
      list_laravel_cli_versions: () => [
        { version: "0.5.2", published: "2026-12-06", installed: false },
        { version: "0.5.1", published: "2026-12-04", installed: true },
        { version: "0.5.0", published: null, installed: false },
      ],
      update_laravel_cli: () => ({ operationId: "op-cli" }),
    });
    await renderApp("/runtimes/laravel-cli", mock);
    const section = await screen.findByRole("region", { name: "Using the Laravel CLI" });
    await userEvent.click(await within(section).findByRole("button", { name: "Choose another version" }));
    const select = await within(section).findByRole("combobox", { name: "Laravel CLI version" });
    expect(within(select).queryByRole("option", { name: /0\.5\.1/ })).toBeNull();
    await userEvent.selectOptions(select, "0.5.0");
    await userEvent.click(within(section).getByRole("button", { name: "Downgrade to 0.5.0" }));
    expect(mock.calls.find((c) => c.command === "update_laravel_cli")?.args).toEqual({ version: "0.5.0" });
  });

  it("reports a failed check without hiding the installed version", async () => {
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_packages: () => catalogView([cli("0.5.1")]),
      get_laravel_cli_status: (args) =>
        status({
          latest: null,
          updateAvailable: false,
          checkError: args?.refresh ? "GitHub answered HTTP 403." : "Couldn't reach GitHub.",
        }),
    });
    await renderApp("/runtimes/laravel-cli", mock);
    const section = await screen.findByRole("region", { name: "Using the Laravel CLI" });
    expect(await within(section).findByText(/Couldn't check for a newer version/)).toBeInTheDocument();
    expect(within(section).queryByRole("button", { name: /Update to/ })).toBeNull();
    await userEvent.click(within(section).getByRole("button", { name: "Check again" }));
    await waitFor(() =>
      expect(mock.calls.some((c) => c.command === "get_laravel_cli_status" && c.args?.refresh === true)).toBe(
        true,
      ),
    );
  });

  it("flags an outdated CLI on the Runtimes & Packages list", async () => {
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_packages: () => catalogView([cli("0.5.1")]),
      get_laravel_cli_status: () => status(),
    });
    await renderApp("/runtimes", mock);
    const table = await screen.findByRole("table");
    const link = await within(table).findByRole("link", { name: "Update available: 0.5.2" });
    expect(link).toHaveAttribute("href", "/runtimes/laravel-cli");
  });
});
