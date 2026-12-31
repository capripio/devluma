import { act, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { axeViolations, createMockAdapter, defaultHandlers, renderApp } from "../../test/utils";
import type { PhpExtension } from "../../types/dto";

const extension = (id: string, overrides: Partial<PhpExtension> = {}): PhpExtension => ({
  id,
  displayName: id.charAt(0).toUpperCase() + id.slice(1),
  description: `What ${id} does.`,
  version: "6.4.0",
  license: "PHP-3.01",
  homepageUrl: "https://example.com",
  onRequest: false,
  sizeBytes: 993_721,
  sourceHost: "downloads.php.net",
  installed: false,
  installedVersion: null,
  enabled: false,
  updateAvailable: false,
  ...overrides,
});

const details = {
  installPath: "D:\\Devluma\\bin\\php\\8.5.14-x64",
  iniPath: "D:\\Devluma\\bin\\php\\8.5.14-x64\\php.ini",
  iniExists: false,
  availableTemplates: [],
  extensionDir: "D:\\Devluma\\bin\\php\\8.5.14-x64\\ext",
  loadedModules: ["Core"],
  availableExtensions: [],
  startupWarnings: [],
};

describe("PHP extension pack", () => {
  it("installs an extension and shows its state", async () => {
    let list = [
      extension("redis"),
      extension("xdebug", { installed: true, installedVersion: "3.5.3", onRequest: true }),
      extension("igbinary", { sizeBytes: null }),
      extension("apcu", { installed: true }),
    ];
    const mock = createMockAdapter({
      ...defaultHandlers,
      get_php_details: () => details,
      list_php_extensions: () => list,
      install_php_extension: () => ({ operationId: "op-ext" }),
    });
    const { container } = await renderApp("/runtimes/php/installations/i85", mock);
    const section = await screen.findByRole("region", { name: "Add extensions" });
    const install = await within(section).findByRole("button", { name: "Install Redis" });
    expect(section).toHaveTextContent("it isn't loaded for every request");
    expect(section).toHaveTextContent("There is no official build for this PHP version yet.");
    // A DLL the user added: neither installed nor removed by Devluma.
    expect(within(section).queryByRole("button", { name: /Apcu/ })).toBeNull();
    expect(await axeViolations(container)).toEqual([]);

    await userEvent.click(install);
    expect(mock.calls.find((c) => c.command === "install_php_extension")?.args).toEqual({
      installationId: "i85",
      extension: "redis",
    });
    list = [extension("redis", { installed: true, installedVersion: "6.4.0", enabled: true })];
    act(() =>
      mock.emit("operation://progress", {
        operationId: "op-ext",
        operationType: "install_php_extension",
        targetId: "i85",
        startedAt: "2026-12-31T10:00:00.000Z",
        status: "succeeded",
      }),
    );
    expect(await within(section).findByText("Redis is installed and on.")).toBeInTheDocument();
    expect(await within(section).findByRole("button", { name: "Remove Redis" })).toBeEnabled();
  });

  it("turns debugging on and says how to use it", async () => {
    let enabled = false;
    const mock = createMockAdapter({
      ...defaultHandlers,
      get_php_details: () => details,
      get_php_debugging: () => ({
        available: true,
        enabled,
        editorPort: 9003,
        sites: ["shop.test"],
        editorListening: false,
      }),
      set_php_debugging: () => ({ operationId: "op-debug" }),
    });
    const { container } = await renderApp("/runtimes/php/installations/i85", mock);
    const section = await screen.findByRole("region", { name: "Debugging with Xdebug: off" });
    expect(section).toHaveTextContent("Applies to shop.test.");
    await userEvent.click(within(section).getByRole("button", { name: "Turn on" }));
    expect(mock.calls.find((c) => c.command === "set_php_debugging")?.args).toEqual({
      installationId: "i85",
      enabled: true,
    });
    enabled = true;
    act(() =>
      mock.emit("operation://progress", {
        operationId: "op-debug",
        operationType: "set_php_debugging",
        targetId: "i85",
        startedAt: "2026-12-31T10:00:00.000Z",
        status: "succeeded",
      }),
    );
    const on = await screen.findByRole("region", { name: "Debugging with Xdebug: on" });
    expect(on).toHaveTextContent("?XDEBUG_TRIGGER=1");
    expect(on).toHaveTextContent("Nothing is listening there yet.");
    expect(await axeViolations(container)).toEqual([]);
  });

  it("says why an installation failed", async () => {
    const mock = createMockAdapter({
      ...defaultHandlers,
      get_php_details: () => details,
      list_php_extensions: () => [extension("redis")],
      install_php_extension: () => ({ operationId: "op-ext" }),
    });
    await renderApp("/runtimes/php/installations/i85", mock);
    await userEvent.click(await screen.findByRole("button", { name: "Install Redis" }));
    act(() =>
      mock.emit("operation://progress", {
        operationId: "op-ext",
        operationType: "install_php_extension",
        targetId: "i85",
        startedAt: "2026-12-31T10:00:00.000Z",
        status: "failed",
        safeMessage: "The download failed.",
      }),
    );
    await waitFor(() =>
      expect(screen.getByRole("alert")).toHaveTextContent("Redis wasn't installed: The download failed."),
    );
  });
});
