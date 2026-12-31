import { act, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { expect, it } from "vitest";
import { axeViolations, createMockAdapter, defaultHandlers, renderApp } from "../../test/utils";

it("turns capture on, then shows, filters and clears what arrives", async () => {
  let on = false;
  let goneUntil = 0;
  const run = { id: "r1", kind: "request", label: "GET shop.test/orders" };
  const entry = { run, at: 1798700000, text: "", title: "", details: "", file: null, line: null, ms: null };
  let entries: Record<string, unknown>[] = [];
  const mock = createMockAdapter({
    ...defaultHandlers,
    get_capture: (args) => ({
      on,
      phpVersions: on ? ["8.5.14"] : [],
      goneUntil,
      entries: entries.filter((e) => (e["id"] as number) > (args as { after: number }).after),
    }),
    set_capture: () => ({ operationId: "op-cap" }),
    clear_capture: () => {
      entries = [];
      goneUntil = 3;
      return null;
    },
  });
  const { container } = await renderApp("/dumps", mock);
  await userEvent.click(await screen.findByRole("button", { name: "Turn on" }));
  expect(mock.calls.find((c) => c.command === "set_capture")?.args).toEqual({ enabled: true });
  on = true;
  act(() =>
    mock.emit("operation://progress", {
      operationId: "op-cap",
      operationType: "set_capture",
      startedAt: "2026-12-31T10:00:00.000Z",
      status: "succeeded",
    }),
  );
  expect(
    await screen.findByText("Waiting for a request or command…", {}, { timeout: 3000 }),
  ).toBeInTheDocument();
  entries = [
    {
      ...entry,
      id: 1,
      kind: "query",
      text: "select * from orders where id = ?",
      title: "mysql",
      details: "42",
      ms: 1.5,
    },
    { ...entry, id: 2, kind: "dump", text: "array:1 [ total ]", file: "D:/shop/a.php", line: 8 },
    { ...entry, id: 3, kind: "request", text: run.label, title: "200", ms: 30 },
  ];
  const group = await screen.findByRole("region", { name: run.label }, { timeout: 3000 });
  expect(group).toHaveTextContent("1 query, 1.5 ms");
  expect(group).toHaveTextContent("D:/shop/a.php:8");
  expect(await axeViolations(container)).toEqual([]);
  await userEvent.click(screen.getByLabelText("Queries"));
  expect(within(group).queryByText(/select \* from/)).not.toBeInTheDocument();
  await userEvent.type(screen.getByLabelText("Search"), "nothing");
  expect(screen.getByText("No entries match.")).toBeInTheDocument();
  await userEvent.click(screen.getByRole("button", { name: "Clear" }));
  await waitFor(() => expect(screen.queryByText("No entries match.")).not.toBeInTheDocument());
  // Fetched once each: polling asks only for what's new.
  const after = mock.calls.filter((c) => c.command === "get_capture").map((c) => c.args);
  expect(after.at(0)).toEqual({ after: 0 });
});
