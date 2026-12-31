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

const catalog = catalogView([
  packageView(
    "mariadb",
    [
      versionView("mariadb", "11.8.9", {
        installation: {
          id: "i-db",
          status: "installed",
          installPath: String.raw`C:\Devluma\packages\mariadb\11.8.9-x64`,
          isGlobalDefault: false,
          installedAt: null,
        },
      }),
    ],
    { displayName: "MariaDB", category: "database" },
  ),
]);

const plan = (overrides: Record<string, unknown> = {}) => ({
  installationId: "i-db",
  packageId: "mariadb",
  version: "11.8.9",
  installPath: String.raw`C:\Devluma\packages\mariadb\11.8.9-x64`,
  blockingServices: [],
  blockingSites: [],
  pinsCleared: [],
  clearsGlobalDefault: false,
  backendsRemoved: 0,
  kept: ["Database data folders", "Your projects and their files", "Backups, certificates and logs"],
  canUninstall: true,
  packageName: "MariaDB",
  singleVersion: false,
  movableServices: [],
  databaseServices: [],
  stops: [],
  notes: [],
  options: [],
  ...overrides,
});

describe("uninstall", () => {
  it("is blocked while a service uses the version", async () => {
    await renderApp(
      "/runtimes/mariadb",
      createMockAdapter({
        ...defaultHandlers,
        list_packages: () => catalog,
        preview_uninstall: () => plan({ blockingServices: ["db"], canUninstall: false }),
      }),
    );
    await userEvent.click(await screen.findByRole("button", { name: "Uninstall MariaDB 11.8.9" }));
    const dialog = screen.getByRole("dialog");
    expect(await within(dialog).findByText(/Service db — remove it first/)).toBeInTheDocument();
    expect(within(dialog).getByRole("button", { name: "Uninstall" })).toBeDisabled();
  });

  it("says data is kept, then uninstalls", async () => {
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_packages: () => catalog,
      preview_uninstall: () => plan(),
      uninstall_package: () => ({}),
    });
    await renderApp("/runtimes/mariadb", mock);
    await userEvent.click(await screen.findByRole("button", { name: "Uninstall MariaDB 11.8.9" }));
    const dialog = screen.getByRole("dialog");
    expect(await within(dialog).findByText(/Kept: Database data folders/)).toBeInTheDocument();
    await userEvent.click(within(dialog).getByRole("button", { name: "Uninstall" }));
    await waitFor(() =>
      expect(mock.calls.find((c) => c.command === "uninstall_package")?.args).toEqual({
        installationId: "i-db",
      }),
    );
  });
});

const php = (version: string, id: string | null, overrides: Record<string, unknown> = {}) =>
  versionView("php", version, {
    ...(id && {
      installation: {
        id,
        status: "installed",
        installPath: `D:/Devluma/bin/php/${version}-x64`,
        isGlobalDefault: false,
        installedAt: null,
      },
    }),
    ...overrides,
  });

const option = (version: string, overrides: Record<string, unknown> = {}) => ({
  version,
  architecture: "x64",
  installed: false,
  newer: true,
  keepsData: true,
  recommended: false,
  sizeBytes: 1000,
  ...overrides,
});

const phpPlan = (overrides: Record<string, unknown> = {}) =>
  plan({
    installationId: "i-84",
    packageId: "php",
    packageName: "PHP",
    version: "8.4.28",
    pinsCleared: ["Shop"],
    blockingSites: ["shop.test"],
    canUninstall: false,
    options: [
      option("8.5.14"),
      option("8.4.29", { keepsData: true, recommended: true }),
      option("8.3.38", { newer: false }),
    ],
    ...overrides,
  });

describe("changing versions", () => {
  const setup = async (planData: Record<string, unknown>, versions: ReturnType<typeof php>[]) => {
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_packages: () =>
        catalogView([packageView("php", versions, { displayName: "PHP", category: "runtime" })]),
      preview_uninstall: () => planData,
      change_version: () => ({ operationId: "op-change" }),
      uninstall_package: () => ({}),
    });
    const { container } = await renderApp("/runtimes/php", mock);
    return { mock, container };
  };
  const requested = (mock: ReturnType<typeof createMockAdapter>) =>
    mock.calls.find((c) => c.command === "change_version")?.args;

  it("asks which version projects switch to when uninstalling one that's in use", async () => {
    const { mock } = await setup(phpPlan(), [php("8.5.14", null), php("8.4.28", "i-84")]);
    await userEvent.click(await screen.findByRole("button", { name: "Uninstall PHP 8.4.28" }));
    const dialog = screen.getByRole("dialog");
    const select = await within(dialog).findByRole("combobox", { name: "Version to switch to" });
    expect(select).toHaveValue("8.4.29");
    expect(within(dialog).getByRole("radio", { name: /Don't switch/ })).toBeDisabled();
    await userEvent.selectOptions(select, "8.5.14");
    expect(dialog).toHaveTextContent("Projects that switch to 8.5.14: Shop.");
    expect(dialog).toHaveTextContent("shop.test");
    expect(await axeViolations(dialog)).toEqual([]);
    await userEvent.click(within(dialog).getByRole("button", { name: "Switch and uninstall" }));
    await waitFor(() =>
      expect(requested(mock)).toEqual({
        request: { installationId: "i-84", version: "8.5.14", architecture: "x64", removeOld: true },
      }),
    );
    const progress = {
      operationId: "op-change",
      operationType: "change_version",
      targetId: "i-84",
      startedAt: "2026-12-22T10:00:00.000Z",
    };
    act(() =>
      mock.emit("operation://progress", { ...progress, status: "running", phase: "Applying shop.test" }),
    );
    expect(await screen.findByText(/Changing version: Applying shop.test/)).toBeInTheDocument();
    act(() =>
      mock.emit("operation://progress", {
        ...progress,
        status: "failed",
        safeMessage: "shop.test: rejected.",
      }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent("PHP 8.4.28 → 8.5.14: shop.test: rejected.");
  });

  it("can uninstall without switching when only projects or the default use it", async () => {
    const { mock } = await setup(phpPlan({ blockingSites: [], canUninstall: true }), [php("8.4.28", "i-84")]);
    await userEvent.click(await screen.findByRole("button", { name: "Uninstall PHP 8.4.28" }));
    const dialog = screen.getByRole("dialog");
    await userEvent.click(await within(dialog).findByRole("radio", { name: /Don't switch/ }));
    expect(dialog).toHaveTextContent("These projects lose their pin and follow the default again: Shop.");
    await userEvent.click(within(dialog).getByRole("button", { name: "Uninstall" }));
    await waitFor(() => expect(mock.calls.some((c) => c.command === "uninstall_package")).toBe(true));
    expect(requested(mock)).toBeUndefined();
  });

  it("updates a replaced version, keeping the old one if asked", async () => {
    const { mock } = await setup(phpPlan(), [
      php("8.4.29", null),
      php("8.4.28", "i-84", { supersededBy: "8.4.29" }),
    ]);
    await userEvent.click(await screen.findByRole("button", { name: "Update PHP 8.4.28 to 8.4.29" }));
    const dialog = screen.getByRole("dialog");
    await userEvent.click(await within(dialog).findByRole("checkbox", { name: "Remove 8.4.28 afterwards" }));
    await userEvent.click(within(dialog).getByRole("button", { name: "Upgrade to 8.4.29" }));
    await waitFor(() =>
      expect(requested(mock)).toEqual({
        request: { installationId: "i-84", version: "8.4.29", architecture: "x64", removeOld: false },
      }),
    );
  });

  it("offers a tool's other version as an upgrade or downgrade that replaces it", async () => {
    const tool = (version: string, id: string | null) => ({
      ...php(version, id),
      key: `composer@${version}@x64`,
    });
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_packages: () =>
        catalogView([
          packageView("composer", [tool("2.11.2", "i-c"), tool("2.10.0", null)], {
            displayName: "Composer",
            category: "tool",
          }),
        ]),
      preview_uninstall: () =>
        plan({
          installationId: "i-c",
          packageId: "composer",
          packageName: "Composer",
          version: "2.11.2",
          singleVersion: true,
          options: [option("2.10.0", { newer: false })],
        }),
      change_version: () => ({ operationId: "op-change" }),
    });
    await renderApp("/runtimes/composer", mock);
    await userEvent.click(await screen.findByRole("button", { name: "Downgrade Composer to 2.10.0" }));
    const dialog = screen.getByRole("dialog");
    expect(await within(dialog).findByText("Only one version of Composer is kept.")).toBeInTheDocument();
    expect(within(dialog).queryByRole("checkbox")).toBeNull();
    await userEvent.click(within(dialog).getByRole("button", { name: "Downgrade to 2.10.0" }));
    await waitFor(() => expect(requested(mock)).toMatchObject({ request: { removeOld: true } }));
  });
});
