import { act, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { axeViolations, createMockAdapter, defaultHandlers, renderApp } from "../../test/utils";

const project = {
  id: "p1",
  name: "Shop",
  rootPath: String.raw`D:\code\shop`,
  projectType: null,
  localDomain: null,
  notes: null,
  isFavorite: false,
  createdAt: "2026-11-20T10:00:00.000Z",
  updatedAt: "2026-11-20T10:00:00.000Z",
  lastOpenedAt: null,
  serviceIds: ["db"],
  startServiceIds: ["db"],
  detection: {
    kind: "laravel",
    label: "Laravel",
    suggestedDocumentRoot: String.raw`D:\code\shop\public`,
    virtualEnvScripts: null,
  },
  runtimes: [],
};

const dump = {
  id: "b1",
  serviceInstanceId: "db",
  serviceName: "MariaDB",
  engine: "mariadb",
  kind: "logical",
  databaseName: "shop",
  path: String.raw`C:\Devluma\backups\databases\db\shop.sql`,
  sizeBytes: 2048,
  sha256: "abc",
  note: null,
  operationId: "op-1",
  createdAt: "2026-11-25T09:00:00.000Z",
};

const point = {
  id: "rp1",
  projectId: "p1",
  projectName: "Shop",
  name: "Before upgrade",
  path: String.raw`C:\Devluma\backups\projects\p1\20261125-090000`,
  fileCount: 120,
  sizeBytes: 5 * 1024 * 1024,
  skippedDependencies: true,
  operationId: "op-1",
  createdAt: "2026-11-25T09:00:00.000Z",
  databases: [dump],
  filesPresent: true,
};

function mockWith(points: unknown[] = []) {
  let stored = points;
  const mock = createMockAdapter({
    ...defaultHandlers,
    list_projects: () => [project],
    list_restore_points: () => stored,
    list_restore_point_databases: () => [
      {
        serviceId: "db",
        serviceName: "MariaDB",
        engine: "mariadb",
        running: true,
        usedByProject: true,
        databases: ["shop", "shop_test"],
        unavailable: null,
      },
      {
        serviceId: "pg",
        serviceName: "PostgreSQL",
        engine: "postgresql",
        running: false,
        usedByProject: false,
        databases: [],
        unavailable: "Start PostgreSQL to choose its databases.",
      },
    ],
    create_restore_point: () => ({ operationId: "op-2" }),
    preview_restore_point: () => ({
      restorePoint: { ...point, filesPresent: undefined },
      projectFolder: project.rootPath,
      effects: [
        "The database shop on MariaDB is replaced by the backup. It's backed up automatically first.",
        String.raw`The current project folder is moved to D:\code\shop.before-restore-20261125-100000 and kept; Devluma never deletes it.`,
      ],
      blocked: null,
    }),
    restore_restore_point: () => ({ operationId: "op-3" }),
    delete_restore_point: () => null,
  });
  return { mock, setPoints: (p: unknown[]) => (stored = p) };
}

const section = async () =>
  (await screen.findByRole("heading", { name: "Restore points" })).closest("section")!;

describe("Project restore points", () => {
  it("creates one with the chosen databases and lists it when it's done", async () => {
    const { mock, setPoints } = mockWith();
    const { container } = await renderApp("/projects/p1", mock);
    const s = await section();
    expect(await within(s).findByText("No restore points yet.")).toBeInTheDocument();

    await userEvent.click(within(s).getByRole("button", { name: "Create restore point" }));
    const form = within(s).getByRole("form", { name: "Create restore point" });
    expect(await within(form).findByText("Start PostgreSQL to choose its databases.")).toBeInTheDocument();
    expect(within(form).getByText("(used by this project)")).toBeInTheDocument();
    await userEvent.type(within(form).getByLabelText("Name (optional)"), "Before upgrade");
    await userEvent.click(within(form).getByRole("checkbox", { name: "shop" }));
    expect(within(form).getByRole("checkbox", { name: /Leave out node_modules and vendor/ })).toBeChecked();
    expect(await axeViolations(container)).toEqual([]);
    await userEvent.click(within(form).getByRole("button", { name: "Create restore point" }));

    await waitFor(() =>
      expect(mock.calls.find((c) => c.command === "create_restore_point")?.args).toEqual({
        request: {
          projectId: "p1",
          name: "Before upgrade",
          databases: [{ serviceId: "db", database: "shop" }],
          skipDependencies: true,
        },
      }),
    );
    const progress = {
      operationId: "op-2",
      operationType: "create_restore_point",
      targetId: "p1",
      startedAt: "2026-11-25T09:00:00.000Z",
    };
    act(() =>
      mock.emit("operation://progress", {
        ...progress,
        status: "running",
        phase: "Copying the project folder",
        current: 40,
        total: 120,
      }),
    );
    expect(await within(s).findByText(/Copying the project folder \(40 of 120 files\)/)).toBeInTheDocument();
    setPoints([point]);
    act(() => mock.emit("operation://progress", { ...progress, status: "succeeded" }));
    const list = await within(s).findByRole("list", { name: "Restore points of Shop" });
    expect(list).toHaveTextContent("Before upgrade");
    expect(list).toHaveTextContent("5.0 MB");
    expect(list).toHaveTextContent("Files and database shop (MariaDB)");
    expect(list).toHaveTextContent("without node_modules and vendor");
  });

  it("restores after showing what changes and an explicit confirmation", async () => {
    const { mock } = mockWith([point]);
    await renderApp("/projects/p1", mock);
    const s = await section();
    await userEvent.click(await within(s).findByRole("button", { name: "Restore Before upgrade" }));
    const dialog = await screen.findByRole("dialog");
    const steps = await within(dialog).findByRole("list", { name: "Restore steps" });
    expect(steps).toHaveTextContent("The database shop on MariaDB is replaced");
    expect(steps).toHaveTextContent("moved to");
    const restore = within(dialog).getByRole("button", { name: "Restore" });
    expect(restore).toBeDisabled();
    await userEvent.click(within(dialog).getByRole("checkbox", { name: /go back to this restore point/ }));
    await userEvent.click(restore);
    await waitFor(() =>
      expect(mock.calls.find((c) => c.command === "restore_restore_point")?.args).toEqual({
        restorePointId: "rp1",
        confirm: true,
      }),
    );
    // How it ended is shown with the restore points.
    act(() =>
      mock.emit("operation://progress", {
        operationId: "op-3",
        operationType: "restore_restore_point",
        targetId: "p1",
        startedAt: "2026-11-25T10:00:00.000Z",
        status: "failed",
        safeMessage:
          "Could not move the project folder aside (access denied). Close programs that use it and try again. The databases were put back as they were.",
      }),
    );
    expect(await within(s).findByText(/The databases were put back as they were/)).toBeInTheDocument();
  });

  it("deletes a restore point after confirmation", async () => {
    const { mock, setPoints } = mockWith([point]);
    await renderApp("/projects/p1", mock);
    const s = await section();
    await userEvent.click(await within(s).findByRole("button", { name: "Delete Before upgrade" }));
    const dialog = await screen.findByRole("dialog");
    expect(dialog).toHaveTextContent("its database backups are deleted");
    setPoints([]);
    await userEvent.click(within(dialog).getByRole("button", { name: "Delete restore point" }));
    expect(await within(s).findByText('Deleted the restore point "Before upgrade".')).toBeInTheDocument();
    expect(await within(s).findByText("No restore points yet.")).toBeInTheDocument();
    expect(mock.calls.find((c) => c.command === "delete_restore_point")?.args).toEqual({
      restorePointId: "rp1",
    });
  });
});
