import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { axeViolations, createMockAdapter, defaultHandlers, renderApp } from "../../test/utils";

const project = (id: string, name: string) => ({
  id,
  name,
  rootPath: String.raw`C:\www\shop`,
  projectType: null,
  localDomain: null,
  notes: null,
  isFavorite: false,
  createdAt: "2026-12-31T10:00:00.000Z",
  updatedAt: "2026-12-31T10:00:00.000Z",
  lastOpenedAt: null,
  serviceIds: [],
  startServiceIds: [],
  detection: {
    kind: "static",
    label: "Static",
    suggestedDocumentRoot: String.raw`C:\www\shop`,
    virtualEnvScripts: null,
  },
  runtimes: [],
});

const worktree = {
  path: String.raw`C:\www\shop-login`,
  branch: "login",
  missing: false,
  projectId: "p2",
  projectName: "Shop (login)",
  url: "https://login.shop.test/",
  managed: true,
  ownDatabase: "shop_login",
};

const overview = {
  gitInstalled: true,
  repository: true,
  parentId: null,
  parentName: null,
  worktrees: [
    worktree,
    { ...worktree, path: String.raw`D:\side`, branch: "side", projectId: null, managed: false },
  ],
  branches: ["old"],
  problem: null,
};

function mock(view: object = overview) {
  return createMockAdapter({
    ...defaultHandlers,
    list_projects: () => [project("p1", "Shop"), project("p2", "Shop (login)")],
    list_worktrees: () => view,
    preview_worktree: (args) => {
      const r = (args as { request: { branch: string; database: string } }).request;
      return {
        folder: String.raw`C:\www\shop-new`,
        branch: r.branch,
        domain: "new.shop.test",
        database: "shop on MariaDB",
        newDatabase: r.database === "shared" ? null : "shop_new",
        steps: ["Create the site new.shop.test"],
        notes: [],
        problems: r.branch === "taken" ? ["There is already a branch named taken."] : [],
      };
    },
    setup_worktree: () => ({ operationId: "op1" }),
    preview_worktree_removal: () => ({
      folder: worktree.path,
      branch: "login",
      changes: 2,
      detached: false,
      database: "shop_login",
      needsConfirmation: true,
    }),
    remove_worktree: () => ({ operationId: "op2" }),
  });
}

describe("git worktrees", () => {
  it("adds one after showing what happens", async () => {
    const m = mock();
    const { container } = await renderApp("/projects/p1", m);
    const user = userEvent.setup();
    const section = await screen.findByRole("region", { name: "Git worktrees" });
    expect(section).toHaveTextContent("https://login.shop.test/");
    await user.click(within(section).getByRole("button", { name: "Add worktree" }));
    const form = screen.getByRole("form", { name: "Add worktree" });
    const submit = within(form).getByRole("button", { name: "Add worktree" });
    expect(submit).toBeDisabled();
    await user.type(within(form).getByLabelText("Name"), "taken");
    expect(await within(form).findByText(/already a branch/)).toBeInTheDocument();
    expect(submit).toBeDisabled();
    await user.clear(within(form).getByLabelText("Name"));
    await user.type(within(form).getByLabelText("Name"), "new");
    await user.selectOptions(await within(form).findByLabelText(/^Database/), "copy");
    expect(await within(form).findByText(/Named shop_new/)).toBeInTheDocument();
    expect(await axeViolations(container)).toEqual([]);
    await waitFor(() => expect(submit).toBeEnabled());
    await user.click(submit);
    await waitFor(() =>
      expect(m.calls.find((c) => c.command === "setup_worktree")?.args).toEqual({
        request: { projectId: "p1", branch: "new", createBranch: true, path: null, database: "copy" },
      }),
    );
  });

  it("sets up one made outside Devluma", async () => {
    const m = mock();
    await renderApp("/projects/p1", m);
    const user = userEvent.setup();
    await user.click(await screen.findByRole("button", { name: "Set up side" }));
    const form = screen.getByRole("form", { name: "Set up worktree" });
    const submit = within(form).getByRole("button", { name: "Set up worktree" });
    await waitFor(() => expect(submit).toBeEnabled());
    await user.click(submit);
    await waitFor(() =>
      expect(m.calls.find((c) => c.command === "setup_worktree")?.args).toMatchObject({
        request: { path: String.raw`D:\side` },
      }),
    );
  });

  it("deletes uncommitted changes only after a separate choice", async () => {
    const m = mock({ ...overview, parentId: "p1", parentName: "Shop", worktrees: [] });
    await renderApp("/projects/p2", m);
    const user = userEvent.setup();
    await user.click(await screen.findByRole("button", { name: "Remove worktree" }));
    const dialog = await screen.findByRole("dialog");
    expect(await within(dialog).findByText(/2 files have changes/)).toBeInTheDocument();
    expect(dialog).toHaveTextContent("shop_login is backed up");
    const confirm = within(dialog).getByRole("button", { name: "Remove worktree" });
    expect(confirm).toBeDisabled();
    await user.click(within(dialog).getByRole("checkbox", { name: "Delete them too" }));
    await user.click(confirm);
    await waitFor(() =>
      expect(m.calls.find((c) => c.command === "remove_worktree")?.args).toEqual({
        projectId: "p2",
        discardChanges: true,
      }),
    );
  });

  it("isn't offered outside a repository", async () => {
    await renderApp("/projects/p1", mock({ ...overview, repository: false, worktrees: [] }));
    await screen.findByRole("heading", { name: "Restore points" });
    expect(screen.queryByRole("region", { name: "Git worktrees" })).not.toBeInTheDocument();
  });
});
