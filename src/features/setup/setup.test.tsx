import { act, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import {
  axeViolations,
  catalogView,
  createMockAdapter,
  defaultHandlers,
  operation,
  packageView,
  renderApp,
  versionView,
} from "../../test/utils";

const firstRun = (overrides: Record<string, unknown> = {}) => ({
  completed: false,
  storage: {
    root: String.raw`D:\Tools\Devluma`,
    mode: "portable",
    exeDir: String.raw`D:\Tools\Devluma`,
    exeDirWritable: true,
  },
  canChangeStorage: true,
  freeBytes: 50_000_000_000,
  missingPrerequisite: null,
  catalogVersion: "2026.10.3",
  catalogProblems: 0,
  installedPackages: 0,
  ...overrides,
});

const catalog = catalogView([
  packageView("php", [versionView("php", "8.5.11"), versionView("php", "8.4.26")], { displayName: "PHP" }),
  packageView("nginx", [versionView("nginx", "1.30.5", { sizeBytes: 2_776_622 })], {
    displayName: "Nginx",
    category: "web_server",
  }),
  packageView("apache", [versionView("apache", "2.4.70")], {
    displayName: "Apache httpd",
    category: "web_server",
  }),
  packageView("caddy", [versionView("caddy", "2.11.9")], { displayName: "Caddy", category: "web_server" }),
  packageView("mariadb", [versionView("mariadb", "11.8.9", { sizeBytes: 97_016_251 })], {
    displayName: "MariaDB",
    category: "database",
  }),
  packageView("mailpit", [versionView("mailpit", "1.29.2")], { displayName: "Mailpit", category: "tool" }),
  packageView("adminer", [versionView("adminer", "6.3.1")], { displayName: "Adminer", category: "tool" }),
  packageView("node", [versionView("node", "24.21.0")], { displayName: "Node.js" }),
]);

const mockSetup = (handlers: Record<string, (args?: Record<string, unknown>) => unknown> = {}) =>
  createMockAdapter({
    ...defaultHandlers,
    get_setup_status: () => firstRun(),
    list_packages: () => catalog,
    choose_storage: () => ({ restartNeeded: false }),
    run_setup: () => ({ operationId: "setup-1" }),
    complete_setup: () => null,
    ...handlers,
  });

/** Accepts the folder and returns the second step. */
async function openTools() {
  await userEvent.click(screen.getByRole("button", { name: "Next" }));
  return screen.findByRole("region", { name: "What will you build?" });
}

const planOf = (mock: ReturnType<typeof createMockAdapter>) =>
  mock.calls.filter((c) => c.command === "run_setup").at(-1)?.args;

const setupOperation = (overrides: Record<string, unknown>) =>
  operation({ operationId: "setup-1", operationType: "first_run_setup", total: 7, ...overrides });

describe("first-run setup", () => {
  it("sets up the standard services and HTTPS with two clicks, then opens Add project", async () => {
    const mock = mockSetup();
    const { container, router } = await renderApp("/", mock);
    expect(await axeViolations(container)).toEqual([]);
    const folder = screen.getByRole("region", { name: "Where should Devluma keep everything?" });
    expect(within(folder).getByLabelText(/Devluma's own folder/)).toBeChecked();
    expect(folder).toHaveTextContent(String.raw`D:\Tools\Devluma`);

    const tools = await openTools();
    expect(mock.calls.find((c) => c.command === "choose_storage")?.args).toEqual({ folder: null });
    expect(within(tools).getByRole("radio", { name: /PHP websites/ })).toBeChecked();
    expect(within(tools).getByLabelText("HTTPS without browser warnings")).toBeChecked();
    expect(tools).toHaveTextContent("Windows asks you to confirm trusting it");
    expect(tools).toHaveTextContent("From downloads.example.org");
    expect(await axeViolations(container)).toEqual([]);
    await userEvent.click(within(tools).getByRole("button", { name: "Download and set up" }));
    await waitFor(() =>
      expect(planOf(mock)).toEqual({
        plan: {
          items: [
            { packageId: "php", version: "8.5.11" },
            { packageId: "nginx", version: "1.30.5" },
            { packageId: "mariadb", version: "11.8.9" },
            { packageId: "mailpit", version: "1.29.2" },
            { packageId: "adminer", version: "6.3.1" },
          ],
          nodePackageManagers: [],
          trustCertificate: true,
        },
      }),
    );

    act(() =>
      mock.emit("operation://progress", setupOperation({ phase: "Installing PHP 8.5.11", current: 1 })),
    );
    const steps = screen.getAllByRole("list", { name: "Setup steps" }).at(-1)!;
    await waitFor(() => expect(within(steps).getByText("Installing PHP 8.5.11")).toBeInTheDocument());
    const items = within(steps).getAllByRole("listitem");
    expect(items).toHaveLength(7);
    expect(items[0]).toHaveTextContent("Set up HTTPS (done)");
    expect(items[6]).toHaveTextContent("Start the services");
    act(() =>
      mock.emit(
        "operation://progress",
        operation({
          operationId: "i1",
          operationType: "install_package",
          targetId: "php@8.5.11@x64",
          phase: "Downloading",
          current: 10_485_760,
          total: 31_457_280,
        }),
      ),
    );
    await waitFor(() => expect(items[1]).toHaveTextContent("Downloading: 10 MB of 30 MB"));
    expect(await axeViolations(container)).toEqual([]);

    act(() => mock.emit("operation://progress", setupOperation({ status: "succeeded", current: 7 })));
    expect(await screen.findByRole("heading", { name: "All set" })).toHaveFocus();
    await userEvent.click(screen.getByRole("button", { name: "Add your first project" }));
    expect(await screen.findByRole("heading", { name: "What are you building?" })).toBeInTheDocument();
    expect(router.state.location.pathname).toBe("/projects/new");
    expect(mock.calls.some((c) => c.command === "complete_setup")).toBe(true);
  });

  it("lets the user decline trust and pick tools and versions", async () => {
    const mock = mockSetup();
    await renderApp("/", mock);
    const tools = await openTools();
    await userEvent.click(within(tools).getByLabelText("HTTPS without browser warnings"));
    expect(tools).toHaveTextContent("browsers warn that they aren't secure");
    await userEvent.click(within(tools).getByRole("radio", { name: "Node.js" }));
    await userEvent.click(within(tools).getByRole("button", { name: "Choose tools and versions myself" }));
    expect(within(tools).getByLabelText("pnpm")).not.toBeChecked();
    await userEvent.click(within(tools).getByLabelText("pnpm"));
    await userEvent.click(within(tools).getByRole("checkbox", { name: "PHP" }));
    await userEvent.selectOptions(within(tools).getByLabelText("PHP version"), "8.4.26");
    // Web servers are pick-one.
    await userEvent.click(within(tools).getByRole("checkbox", { name: "Apache httpd" }));
    await userEvent.click(within(tools).getByRole("checkbox", { name: "Caddy" }));
    expect(within(tools).getByRole("checkbox", { name: "Apache httpd" })).not.toBeChecked();
    await userEvent.click(within(tools).getByRole("button", { name: "Download and set up" }));
    await waitFor(() =>
      expect(planOf(mock)).toEqual({
        plan: {
          items: [
            { packageId: "php", version: "8.4.26" },
            { packageId: "node", version: "24.21.0" },
            { packageId: "caddy", version: "2.11.9" },
          ],
          nodePackageManagers: ["pnpm"],
          trustCertificate: false,
        },
      }),
    );
  });

  it("shows what failed and tries again with the same choices", async () => {
    const mock = mockSetup();
    await renderApp("/", mock);
    const tools = await openTools();
    await userEvent.click(within(tools).getByRole("button", { name: "Download and set up" }));
    await screen.findByRole("heading", { name: "Setting up…" });
    const first = planOf(mock);
    act(() => {
      mock.emit(
        "operation://progress",
        operation({
          operationId: "i1",
          operationType: "install_package",
          status: "failed",
          targetId: "php@8.5.11@x64",
        }),
      );
      mock.emit("operation://progress", setupOperation({ phase: "Installing Nginx", current: 2 }));
    });
    expect(await screen.findByText("Install PHP 8.5.11")).toHaveTextContent("didn't finish");
    act(() =>
      mock.emit(
        "operation://progress",
        setupOperation({ status: "failed", safeMessage: "1 step(s) didn't finish: PHP 8.5.11" }),
      ),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent("PHP 8.5.11");
    await userEvent.click(screen.getByRole("button", { name: "Try again" }));
    await userEvent.click(await screen.findByRole("button", { name: "Download and set up" }));
    await waitFor(() => expect(mock.calls.filter((c) => c.command === "run_setup")).toHaveLength(2));
    expect(planOf(mock)).toEqual(first);
  });

  it("can be skipped, and then the app opens", async () => {
    const mock = mockSetup();
    await renderApp("/", mock);
    await userEvent.click(screen.getByRole("button", { name: "Skip setup" }));
    await waitFor(() => expect(mock.calls.some((c) => c.command === "complete_setup")).toBe(true));
    expect(await screen.findByRole("navigation")).toBeInTheDocument();
    expect(mock.calls.some((c) => c.command === "run_setup")).toBe(false);
  });

  it("choosing another folder explains the restart and moves nothing", async () => {
    await renderApp(
      "/",
      createMockAdapter({
        ...defaultHandlers,
        get_setup_status: () => firstRun(),
        choose_storage: () => ({ restartNeeded: true }),
      }),
    );
    const storage = screen.getByRole("region", { name: "Where should Devluma keep everything?" });
    await userEvent.type(within(storage).getByLabelText("Folder path"), String.raw`E:\DevData`);
    expect(within(storage).getByLabelText("Another folder")).toBeChecked();
    await userEvent.click(within(storage).getByRole("button", { name: "Next" }));
    expect(await within(storage).findByText(/needs to restart/)).toHaveTextContent(
      "Nothing already in the current folder is moved",
    );
    expect(within(storage).getByRole("button", { name: "Restart Devluma" })).toBeInTheDocument();
  });

  it("asks for the missing Microsoft runtime before downloading what needs it", async () => {
    let missing: string | null = "Microsoft Visual C++ 2015–2022 Redistributable (x64)";
    await renderApp("/", mockSetup({ get_setup_status: () => firstRun({ missingPrerequisite: missing }) }));
    const tools = await openTools();
    expect(within(tools).getByRole("alert")).toHaveTextContent(/Redistributable \(x64\) isn't installed/);
    expect(within(tools).getByRole("button", { name: "Download and set up" })).toBeDisabled();
    missing = null;
    await userEvent.click(within(tools).getByRole("button", { name: "Check again" }));
    await waitFor(() => expect(within(tools).queryByRole("alert")).not.toBeInTheDocument());
    expect(within(tools).getByRole("button", { name: "Download and set up" })).toBeEnabled();
  });
});
