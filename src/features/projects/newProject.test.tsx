import { act, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import type { ProjectSetupPlan, ProjectSetupRequest } from "../../types/dto";
import { axeViolations, createMockAdapter, defaultHandlers, renderApp } from "../../test/utils";

const MB = 1_048_576;
const option = (value: string, label: string, overrides: Record<string, unknown> = {}) => ({
  value,
  label,
  need: "ready",
  downloadBytes: 0,
  port: null,
  problem: null,
  ...overrides,
});

/** What the backend answers for `r`: a PHP project on a computer with only Nginx. */
function plan(r: ProjectSetupRequest, overrides: Partial<ProjectSetupPlan> = {}): ProjectSetupPlan {
  const folder = r.folder ?? (r.name.trim().toLowerCase().replace(/ /g, "-") || "my-project");
  const domain = r.domain ?? `${folder}.test`;
  return {
    kind: r.kind,
    folder,
    targetPath: ["C:", "Devluma", "www", folder].join("\\"),
    folderState: "new",
    detected: null,
    domain,
    url: `${(r.https ?? true) ? "https" : "http"}://${domain}/`,
    starterPage: r.starterPage ?? true,
    runtime: {
      label: "PHP",
      value: r.runtimeVersion ?? "8.6.1",
      optional: false,
      options: [
        option("8.6.1", "8.6.1", { need: "download", downloadBytes: 34 * MB }),
        option("8.5.14", "8.5.14", { need: "download", downloadBytes: 33 * MB }),
      ],
    },
    webServer: {
      label: "Web server",
      value: r.webServer ?? "service:w1",
      optional: false,
      options: [option("service:w1", "Nginx (web)", { port: 80 }), option("package:caddy", "Caddy 2.11.9")],
    },
    database: {
      label: "Database",
      value: r.database ?? "package:mariadb",
      optional: true,
      options: [
        option("package:mariadb", "MariaDB 11.8.9", { need: "download", downloadBytes: 93 * MB, port: 3306 }),
      ],
    },
    mail: {
      label: "Email catcher",
      value: r.mail ? "package:mailpit" : "none",
      optional: true,
      options: [option("package:mailpit", "Mailpit 1.31.5", { need: "download", downloadBytes: 12 * MB })],
    },
    databaseInfo:
      r.database === "none"
        ? null
        : { engine: "MariaDB", host: "127.0.0.1", port: 3306, user: "root", name: folder.replace(/-/g, "_") },
    https: r.https ?? true,
    httpsNote: null,
    certificateTrusted: false,
    databaseManager: option("6.3.1", "Adminer 6.3.1", { need: "download", downloadBytes: 600_000 }),
    steps: [
      { label: "Download PHP 8.6.1", detail: null, downloadBytes: 34 * MB },
      { label: `Create the project folder ${folder}`, detail: null, downloadBytes: 0 },
      {
        label: `Create the website ${domain}`,
        detail: `Windows may ask for permission to add ${domain} to its hosts file.`,
        downloadBytes: 0,
      },
    ],
    downloadBytes: 127 * MB,
    problem: null,
    ...overrides,
  } as ProjectSetupPlan;
}

const root = ["C:", "Devluma", "www", "my-shop"].join("\\");
const at = "2026-12-22T10:00:00.000Z";
const addedProject = {
  id: "p1",
  name: "My Shop",
  rootPath: root,
  projectType: "php",
  localDomain: null,
  notes: null,
  isFavorite: false,
  lastOpenedAt: null,
  serviceIds: [],
  startServiceIds: [],
  createdAt: at,
  updatedAt: at,
  detection: {
    kind: "php",
    label: "PHP",
    suggestedDocumentRoot: root,
    virtualEnvScripts: null,
    empty: false,
  },
  runtimes: [],
};
const site = {
  id: "s1",
  projectId: "p1",
  domain: "my-shop.test",
  documentRoot: root,
  webServerServiceId: "w1",
  phpInstallationId: null,
  httpPort: 80,
  httpsPort: null,
  sslEnabled: false,
  configPath: "s1.conf",
  configHash: null,
  status: "active",
  hostsManaged: true,
  createdAt: at,
  updatedAt: at,
  projectName: "My Shop",
  webServerName: "web",
  webServerRunning: true,
  url: "https://my-shop.test/",
  httpsUrl: null,
  phpVersion: null,
  embeddedPhp: null,
  phpOutdated: false,
  configPresent: true,
};

function setup(
  handlers: Record<string, (args?: Record<string, unknown>) => unknown> = {},
  overrides: (r: ProjectSetupRequest) => Partial<ProjectSetupPlan> = () => ({}),
) {
  const mock = createMockAdapter({
    ...defaultHandlers,
    preview_project_setup: (args) => {
      const r = args!.request as ProjectSetupRequest;
      return plan(r, overrides(r));
    },
    start_project_setup: () => ({ operationId: "op-1", projectId: "p1" }),
    ...handlers,
  });
  const progress = (event: Record<string, unknown>) =>
    act(() =>
      mock.emit("operation://progress", {
        operationId: "op-1",
        operationType: "set_up_project",
        targetId: "p1",
        startedAt: at,
        ...event,
      }),
    );
  const started = () => mock.calls.find((c) => c.command === "start_project_setup")?.args?.request;
  return { mock, progress, started };
}

const create = () => screen.findByRole("button", { name: "Create project" });
const clickCreate = async () => {
  await waitFor(async () => expect(await create()).toBeEnabled());
  await userEvent.click(await create());
};
const startPhp = async (name: string) => {
  await userEvent.click(await screen.findByRole("button", { name: "PHP" }));
  await userEvent.type(screen.getByLabelText("Name"), name);
};

describe("Add project", () => {
  it("goes from a kind and a name to a running website", async () => {
    let done = false;
    const { mock, progress, started } = setup({
      list_db_tools: () => [
        {
          serviceId: "db1",
          tool: "adminer",
          name: "Adminer",
          web: true,
          user: "root",
          available: true,
          reason: null,
          installPackageId: null,
          url: null,
        },
      ],
      list_projects: () => (done ? [{ ...addedProject, serviceIds: ["db1"] }] : []),
      list_sites: () => (done ? [site] : []),
      open_site: () => "https://my-shop.test/",
    });
    const { container } = await renderApp("/projects/new", mock);
    expect(
      await screen.findByRole("heading", { level: 1, name: "What are you building?" }),
    ).toBeInTheDocument();
    expect(await axeViolations(container)).toEqual([]);

    await userEvent.click(screen.getByRole("button", { name: "PHP" }));
    expect(screen.getByRole("heading", { level: 1, name: "New PHP project" })).toBeInTheDocument();
    // Only the name is missing; the stack is chosen, with what it costs.
    expect(screen.getByLabelText("Name")).toHaveFocus();
    expect(await screen.findByLabelText("PHP")).toHaveValue("8.6.1");
    expect(screen.getByLabelText("Web server")).toHaveValue("service:w1");
    expect(screen.getByText("Ready")).toBeInTheDocument();
    expect(screen.getByText("Download, 93 MB")).toBeInTheDocument();
    expect(await create()).toBeDisabled();

    await userEvent.type(screen.getByLabelText("Name"), "My Shop");
    expect(await screen.findByText("https://my-shop.test/")).toBeInTheDocument();
    expect(screen.getByText("Downloads about 127 MB.")).toBeInTheDocument();
    expect(await axeViolations(container)).toEqual([]);
    await clickCreate();
    // Only what the user said: the backend decides the rest.
    expect(started()).toEqual({ kind: "php", name: "My Shop", trustCertificate: true });

    progress({ status: "running", phase: "PHP: 10 of 34 MB", current: 0, total: 3 });
    const steps = await screen.findByRole("list", { name: "Setup steps" });
    expect(within(steps).getByText("PHP: 10 of 34 MB")).toBeInTheDocument();
    progress({ status: "running", phase: "Creating the website", current: 2, total: 3 });
    expect(within(steps).getAllByText("(done)")).toHaveLength(2);
    expect(within(steps).getByText(/Windows may ask for permission/)).toBeInTheDocument();
    expect(await axeViolations(container)).toEqual([]);

    done = true;
    progress({ status: "succeeded" });
    expect(await screen.findByText("Your project is ready.")).toBeInTheDocument();
    expect(screen.getByText("my_shop")).toBeInTheDocument();
    expect(await screen.findByRole("button", { name: "Open MariaDB in Adminer" })).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Go to the project" })).toHaveAttribute("href", "/projects/p1");
    expect(await axeViolations(container)).toEqual([]);
    await userEvent.click(screen.getByRole("button", { name: "Open website" }));
    expect(await screen.findByText("Opened https://my-shop.test/ in your browser.")).toBeInTheDocument();
  });

  it("sends what the user changed", async () => {
    const { mock, started } = setup();
    const { container } = await renderApp("/projects/new", mock);
    await startPhp("Shop");
    await userEvent.selectOptions(await screen.findByLabelText("PHP"), "8.5.14");
    await userEvent.selectOptions(screen.getByLabelText("Database"), "none");
    await userEvent.click(screen.getByLabelText("Email"));
    await userEvent.click(screen.getByLabelText(/Browse and edit the database/));
    // HTTPS is on, and trusting the certificate is part of it; no other page is needed.
    expect(screen.getByLabelText(/secure https/)).toBeChecked();
    expect(screen.getByLabelText(/Trust Devluma's certificates/)).toBeChecked();
    expect(screen.getByText(/Windows asks you to confirm/)).toBeInTheDocument();
    // The rest is out of the way until asked for.
    expect(screen.queryByLabelText("Folder in www")).not.toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "More options" }));
    await userEvent.type(screen.getByLabelText("Folder in www"), "clients-shop");
    await userEvent.type(screen.getByLabelText("Domain"), "store.test");
    await userEvent.click(screen.getByLabelText(/small start page/));
    expect(await axeViolations(container)).toEqual([]);
    await clickCreate();
    expect(started()).toEqual({
      kind: "php",
      name: "Shop",
      runtimeVersion: "8.5.14",
      database: "none",
      mail: true,
      folder: "clients-shop",
      domain: "store.test",
      trustCertificate: true,
      databaseManager: true,
      starterPage: false,
    });
  });

  it("never asks for trust twice, and lets the user decline it", async () => {
    let trusted = false;
    const { mock, started } = setup({}, () => ({ certificateTrusted: trusted }));
    await renderApp("/projects/new", mock);
    await startPhp("Shop");
    await userEvent.click(await screen.findByLabelText(/Trust Devluma's certificates/));
    expect(screen.getByText(/browsers warn/)).toBeInTheDocument();
    trusted = true;
    await userEvent.type(screen.getByLabelText("Name"), " 2");
    expect(await screen.findByText(/already trusts/)).toBeInTheDocument();
    expect(screen.queryByLabelText(/Trust Devluma's certificates/)).not.toBeInTheDocument();
    await clickCreate();
    expect(started()).toEqual({ kind: "php", name: "Shop 2", trustCertificate: false });
  });

  it("lets HTTPS be turned off, and says why when it can't work", async () => {
    const { mock, started } = setup({}, (r) =>
      r.name === "Shop" && r.https === undefined
        ? { https: false, httpsNote: "Port 443 is used by another program." }
        : {},
    );
    await renderApp("/projects/new", mock);
    await startPhp("Shop");
    expect(await screen.findByText("Off: Port 443 is used by another program.")).toBeInTheDocument();
    expect(screen.getByLabelText(/secure https/)).not.toBeChecked();
    await userEvent.type(screen.getByLabelText("Name"), " 2");
    await waitFor(() => expect(screen.getByLabelText(/secure https/)).toBeChecked());
    await userEvent.click(screen.getByLabelText(/secure https/));
    expect(screen.queryByLabelText(/Trust Devluma's certificates/)).not.toBeInTheDocument();
    await clickCreate();
    expect(started()).toMatchObject({ name: "Shop 2", https: false });
  });

  it("says what's in the way before anything is downloaded", async () => {
    const { mock } = setup({}, (r) =>
      r.name === "Shop"
        ? { problem: { field: "folder", message: "shop is already the folder of Shop." } }
        : {},
    );
    await renderApp("/projects/new", mock);
    await startPhp("Shop");
    expect(await screen.findByRole("alert")).toHaveTextContent("already the folder of Shop");
    expect(screen.getByLabelText("Name")).toBeInvalid();
    expect(await create()).toBeDisabled();
    await userEvent.type(screen.getByLabelText("Name"), " 2");
    await waitFor(async () => expect(await create()).toBeEnabled());
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("keeps the choices when the setup fails, so trying again is one click", async () => {
    const { mock, progress } = setup();
    await renderApp("/projects/new", mock);
    await startPhp("Shop");
    await clickCreate();
    progress({ status: "failed", safeMessage: "Download PHP 8.6.1: timed out. No project was added." });
    expect(await screen.findByText("The project wasn't added")).toBeInTheDocument();
    expect(screen.getByRole("alert")).toHaveTextContent("timed out");
    await userEvent.click(screen.getByRole("button", { name: "Back to the options" }));
    expect(screen.getByLabelText("Name")).toHaveValue("Shop");
    await waitFor(async () => expect(await create()).toBeEnabled());
  });

  it("shows a project that was added with a problem as added", async () => {
    const { mock, progress } = setup({ list_projects: () => [addedProject] });
    await renderApp("/projects/new", mock);
    await startPhp("My Shop");
    await clickCreate();
    progress({ status: "failed", safeMessage: "My Shop was added, but web isn't running." });
    expect(await screen.findByText("Added, with something left to fix")).toBeInTheDocument();
    expect(screen.getByRole("alert")).toHaveTextContent("web isn't running");
    expect(screen.getByRole("link", { name: "Go to the project" })).toBeInTheDocument();
    // No site was created, so none is offered.
    expect(screen.queryByRole("button", { name: "Open website" })).not.toBeInTheDocument();
  });

  it("offers code that's already in www, asking for the kind only when it's unclear", async () => {
    const { mock } = setup(
      {
        list_unadded_folders: () => [
          { folder: "blog", label: "Laravel", kind: "php" },
          { folder: "stuff", label: "Unknown", kind: null },
        ],
      },
      () => ({ folderState: "has_files" }),
    );
    await renderApp("/projects/new", mock);
    await userEvent.click(await screen.findByRole("button", { name: "Add stuff" }));
    expect(screen.getByRole("heading", { level: 1, name: "What kind of project is stuff?" })).toHaveFocus();
    // Apps need an empty folder, so they aren't offered for one with files.
    expect(screen.queryByRole("button", { name: "WordPress" })).not.toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "Back" }));

    await userEvent.click(await screen.findByRole("button", { name: "Add blog" }));
    expect(screen.getByLabelText("Name")).toHaveValue("blog");
    await waitFor(() => expect(screen.getByRole("button", { name: "Add project" })).toBeEnabled());
    expect(mock.calls.filter((c) => c.command === "preview_project_setup").at(-1)?.args?.request).toEqual({
      kind: "php",
      name: "blog",
      folder: "blog",
      trustCertificate: true,
    });
  });
});
