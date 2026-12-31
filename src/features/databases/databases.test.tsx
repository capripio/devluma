import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { axeViolations, createMockAdapter, defaultHandlers, renderApp } from "../../test/utils";

const pg = {
  serviceId: "pg1",
  name: "pg",
  engine: "postgresql",
  version: "18.6",
  observedState: "running",
  healthStatus: "healthy",
  dataPath: String.raw`C:\Devluma\data\postgresql\pg`,
  dataInitialized: true,
  connection: {
    host: "127.0.0.1",
    port: 5432,
    user: "postgres",
    url: "postgresql://postgres@127.0.0.1:5432/postgres",
    cli: String.raw`"C:\Devluma\packages\postgresql\18.6-x64\bin\psql.exe" -h 127.0.0.1 -p 5432 -U postgres`,
    credentialNote: "postgres signs in without a password from this computer (trust authentication).",
  },
  logicalBackups: true,
};

const backup = {
  id: "b1",
  serviceInstanceId: "pg1",
  serviceName: "pg",
  engine: "postgresql",
  kind: "logical",
  databaseName: "shop",
  path: String.raw`C:\Devluma\backups\databases\pg1\shop-20261012.dump`,
  sizeBytes: 2048,
  sha256: "ab",
  note: null,
  operationId: "op-1",
  createdAt: "2026-10-12T10:00:00Z",
};

const plan = (overwrites: boolean) => ({
  backup,
  serviceId: "pg1",
  serviceName: "pg",
  targetDatabase: overwrites ? "shop" : "shop_copy",
  overwrites,
  effects: overwrites
    ? [
        "The database shop on pg is replaced by the backup's contents.",
        "First, shop is backed up automatically; if the restore fails, that backup is put back.",
      ]
    : ["A new database shop_copy is created on pg from the backup."],
  blocked: null,
});

describe("databases", () => {
  it("shows connection details honestly and backs up a database", async () => {
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_database_services: () => [pg],
      list_databases: () => ["postgres", "shop"],
      backup_database: () => backup,
    });
    const { container } = await renderApp("/databases", mock);
    const card = await screen.findByRole("region", { name: /pg/ });
    expect(card).toHaveTextContent("postgresql://postgres@127.0.0.1:5432/postgres");
    expect(card).toHaveTextContent("without a password");
    expect(await axeViolations(container)).toEqual([]);

    await userEvent.selectOptions(await within(card).findByLabelText("Database"), "shop");
    await userEvent.click(within(card).getByRole("button", { name: "Back up shop on pg" }));
    await waitFor(() =>
      expect(mock.calls.find((c) => c.command === "backup_database")?.args).toEqual({
        serviceId: "pg1",
        database: "shop",
      }),
    );
    expect(await within(card).findByText(/Saved to/)).toBeInTheDocument();
  });

  it("creates a database, selects it and fills in its .env settings", async () => {
    const names = ["postgres"];
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_database_services: () => [pg],
      list_databases: () => [...names],
      create_database: (args) => {
        names.push(args?.name as string);
        return null;
      },
    });
    const { container } = await renderApp("/databases", mock);
    const form = await screen.findByRole("form", { name: "New database on pg" });
    const create = within(form).getByRole("button", { name: "Create database" });
    expect(create).toBeDisabled();
    await userEvent.type(within(form).getByLabelText("New database"), "shop");
    await userEvent.click(create);
    expect(await within(form).findByText("Created shop.")).toBeInTheDocument();
    expect(mock.calls.find((c) => c.command === "create_database")?.args).toEqual({
      serviceId: "pg1",
      name: "shop",
    });
    await waitFor(() => expect(screen.getByLabelText("Database")).toHaveValue("shop"));
    expect(screen.getByText(/DB_CONNECTION=pgsql/)).toHaveTextContent("DB_DATABASE=shop");
    expect(await axeViolations(container)).toEqual([]);
  });

  it("can't create a database while the server is stopped", async () => {
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_database_services: () => [{ ...pg, observedState: "stopped" }],
    });
    await renderApp("/databases", mock);
    const form = await screen.findByRole("form", { name: "New database on pg" });
    expect(within(form).getByLabelText("New database")).toBeDisabled();
  });

  it("requires an explicit confirmation before a restore replaces data", async () => {
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_database_services: () => [pg],
      list_databases: () => ["shop"],
      list_database_backups: () => [backup],
      preview_restore: (args) =>
        plan(((args?.request as { targetDatabase?: string }).targetDatabase ?? "shop") === "shop"),
      restore_database: () => plan(true),
    });
    await renderApp("/databases", mock);
    await userEvent.click(await screen.findByRole("button", { name: /Restore backup from/ }));
    const dialog = await screen.findByRole("dialog", { name: "Restore shop?" });
    expect(await within(dialog).findByText(/replaced by the backup's contents/)).toBeInTheDocument();
    expect(dialog).toHaveTextContent("backed up automatically");
    const restore = within(dialog).getByRole("button", { name: "Restore" });
    expect(restore).toBeDisabled();
    await userEvent.click(within(dialog).getByLabelText(/I understand this replaces/));
    expect(restore).toBeEnabled();
    await userEvent.click(restore);
    await waitFor(() =>
      expect(mock.calls.find((c) => c.command === "restore_database")?.args).toEqual({
        request: { backupId: "b1", serviceId: "pg1", targetDatabase: "shop", confirmOverwrite: true },
      }),
    );
  });

  it("starts a stopped server from the restore dialog without losing the choices", async () => {
    let state = "stopped";
    const pgService = () => ({
      id: "pg1",
      packageInstallationId: "i-pg1",
      instanceName: "pg",
      serviceType: "database",
      lifecycleAdapter: "postgresql",
      desiredState: state,
      observedState: state,
      port: 5432,
      bindAddress: "127.0.0.1",
      configPath: null,
      dataPath: null,
      pid: null,
      processStartedAt: null,
      healthStatus: "unknown",
      lastExitCode: null,
      lastErrorCode: null,
      jobName: null,
      adminPort: null,
      updatedAt: "2026-10-11T10:00:00.000Z",
      role: "database",
      packageId: "postgresql",
      packageName: "PostgreSQL",
      version: "18.6",
      portConflicts: [],
    });
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_database_services: () => [{ ...pg, observedState: state }],
      list_services: () => [pgService()],
      list_database_backups: () => [backup],
      preview_restore: () =>
        state === "running" ? plan(false) : { ...plan(false), effects: [], blocked: "Start pg first." },
      start_service: () => ({ operationId: "op-start" }),
    });
    await renderApp("/databases", mock);
    // The card offers Start too.
    const card = await screen.findByRole("region", { name: /pg/ });
    expect(await within(card).findByRole("button", { name: "Start pg" })).toBeInTheDocument();

    await userEvent.click(await screen.findByRole("button", { name: /Restore backup from/ }));
    const dialog = await screen.findByRole("dialog");
    const target = within(dialog).getByLabelText("Into database");
    await userEvent.clear(target);
    await userEvent.type(target, "shop_copy");
    expect(await within(dialog).findByText("Start pg first.")).toBeInTheDocument();
    expect(within(dialog).getByRole("button", { name: "Restore" })).toBeDisabled();

    await userEvent.click(within(dialog).getByRole("button", { name: "Start pg" }));
    await waitFor(() =>
      expect(mock.calls.find((c) => c.command === "start_service")?.args).toEqual({ serviceId: "pg1" }),
    );
    state = "running";
    mock.emit("service://state", {
      serviceId: "pg1",
      observedState: "running",
      healthStatus: "healthy",
      pid: 42,
      lastExitCode: null,
      lastErrorCode: null,
    });
    expect(await within(dialog).findByText(/A new database shop_copy is created/)).toBeInTheDocument();
    expect(within(dialog).getByLabelText("Into database")).toHaveValue("shop_copy");
    expect(within(dialog).queryByText("Start pg first.")).not.toBeInTheDocument();
    expect(within(dialog).getByRole("button", { name: "Restore" })).toBeEnabled();
  });

  it("restoring into a new database needs no overwrite confirmation", async () => {
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_database_services: () => [pg],
      list_databases: () => ["shop"],
      list_database_backups: () => [backup],
      preview_restore: (args) =>
        plan(((args?.request as { targetDatabase?: string }).targetDatabase ?? "shop") === "shop"),
    });
    await renderApp("/databases", mock);
    await userEvent.click(await screen.findByRole("button", { name: /Restore backup from/ }));
    const dialog = await screen.findByRole("dialog");
    const target = within(dialog).getByLabelText("Into database");
    await userEvent.clear(target);
    await userEvent.type(target, "shop_copy");
    expect(await within(dialog).findByText(/A new database shop_copy is created/)).toBeInTheDocument();
    expect(within(dialog).queryByLabelText(/I understand this replaces/)).not.toBeInTheDocument();
    expect(within(dialog).getByRole("button", { name: "Restore" })).toBeEnabled();
  });
  it("opens database tools and says what's missing for the others", async () => {
    const maria = {
      ...pg,
      serviceId: "m1",
      name: "maria",
      engine: "mariadb",
      version: "11.8.9",
      observedState: "stopped",
      connection: {
        ...pg.connection,
        port: 3306,
        user: "root",
        url: "mysql://root@127.0.0.1:3306/",
        credentialNote: "root has no password.",
      },
    };
    const choice = (serviceId: string, tool: string, name: string, extra: object = {}) => ({
      serviceId,
      tool,
      name,
      web: tool === "phpmyadmin" || tool === "adminer",
      user: serviceId === "pg1" ? "postgres" : "root",
      available: true,
      reason: null,
      installPackageId: null,
      url: null,
      ...extra,
    });
    const mock = createMockAdapter({
      ...defaultHandlers,
      list_database_services: () => [maria, pg],
      list_databases: () => [],
      list_db_tools: () => [
        choice("m1", "phpmyadmin", "phpMyAdmin"),
        choice("m1", "adminer", "Adminer", {
          available: false,
          reason: "Install Adminer from Runtimes & Packages first.",
          installPackageId: "adminer",
        }),
        choice("m1", "heidisql", "HeidiSQL"),
        choice("pg1", "pgadmin", "pgAdmin 4", {
          available: false,
          reason: "This PostgreSQL package doesn't include pgAdmin 4.",
        }),
      ],
      open_db_tool: () => ({
        tool: "phpmyadmin",
        operationId: "op-9",
        url: "http://127.0.0.1:8100/",
        note: "phpMyAdmin supports PHP 7.2 to 8.3; no such version is installed, so it runs on PHP 8.5.12-1.",
      }),
    });
    const { container } = await renderApp("/databases", mock);
    const card = await screen.findByRole("region", { name: /maria/ });
    const tools = await within(card).findByRole("group", { name: "Database tools for maria" });
    expect(within(tools).getByRole("button", { name: "Open maria in phpMyAdmin" })).toBeEnabled();
    expect(within(tools).getByRole("button", { name: "Open maria in HeidiSQL" })).toBeEnabled();
    expect(within(tools).queryByRole("button", { name: /Adminer/ })).not.toBeInTheDocument();
    expect(tools).toHaveTextContent("Install Adminer from Runtimes & Packages first.");
    expect(within(tools).getByRole("link", { name: "Go to Adminer" })).toHaveAttribute(
      "href",
      "/runtimes/adminer",
    );
    expect(tools).toHaveTextContent("The server is started first.");
    expect(tools).toHaveTextContent("signed in as root without a password");
    // pgAdmin's reason is shown on the PostgreSQL card only.
    const pgCard = screen.getByRole("region", { name: /^pg/ });
    expect(pgCard).toHaveTextContent("doesn't include pgAdmin 4");
    expect(card).not.toHaveTextContent("pgAdmin");
    expect(await axeViolations(container)).toEqual([]);

    await userEvent.click(within(tools).getByRole("button", { name: "Open maria in phpMyAdmin" }));
    await waitFor(() =>
      expect(mock.calls.find((c) => c.command === "open_db_tool")?.args).toEqual({
        tool: "phpmyadmin",
        serviceId: "m1",
      }),
    );
    const status = await within(tools).findByRole("status");
    expect(status).toHaveTextContent("phpMyAdmin is open at http://127.0.0.1:8100/");
    expect(status).toHaveTextContent("runs on PHP 8.5.12-1");
  });
});
