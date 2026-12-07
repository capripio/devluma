import { act, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { axeViolations, createMockAdapter, defaultHandlers, renderApp } from "../../test/utils";

const exe = String.raw`C:\Tools\frankenphp\frankenphp.exe`;

const status = (overrides: Record<string, unknown> = {}) => ({
  path: null,
  verifiedDownload: false,
  version: null,
  phpVersion: null,
  installationId: null,
  problem: null,
  services: [],
  detected: [exe],
  ...overrides,
});

const chosen = status({ path: exe, version: "1.13.5", phpVersion: "8.5.12", installationId: "i-fp" });

describe("FrankenPHP one-click download", () => {
  const progress = {
    operationId: "op-fp",
    operationType: "install_frankenphp",
    targetId: "frankenphp",
    startedAt: "2026-11-15T10:00:00.000Z",
  };

  it("downloads the latest release, shows progress and then the verified copy", async () => {
    const downloaded = String.raw`C:\Devluma\bin\frankenphp\1.13.5-8a7b3013ca37\frankenphp.exe`;
    let current = status({ detected: [] });
    const mock = createMockAdapter({
      ...defaultHandlers,
      get_frankenphp_status: () => current,
      download_frankenphp: () => ({ operationId: "op-fp" }),
    });
    const { container } = await renderApp("/settings/frankenphp", mock);
    const section = await screen.findByRole("region", { name: "FrankenPHP" });
    expect(section).toHaveTextContent("signed build record");
    expect(await axeViolations(container)).toEqual([]);

    await userEvent.click(within(section).getByRole("button", { name: "Download the latest FrankenPHP" }));
    act(() =>
      mock.emit("operation://progress", {
        ...progress,
        status: "running",
        phase: "Downloading",
        current: 30,
        total: 60,
      }),
    );
    expect(await within(section).findByText(/Downloading · 50%/)).toBeInTheDocument();
    act(() =>
      mock.emit("operation://progress", {
        ...progress,
        status: "running",
        phase: "Checking the build attestation",
      }),
    );
    expect(await within(section).findByText(/Checking the build attestation/)).toBeInTheDocument();

    current = status({
      path: downloaded,
      verifiedDownload: true,
      version: "1.13.5",
      phpVersion: "8.5.12",
      installationId: "i-fp",
      detected: [],
    });
    act(() => mock.emit("operation://progress", { ...progress, status: "succeeded" }));
    expect(await within(section).findByText(/build attestation was verified/)).toBeInTheDocument();
    await waitFor(() =>
      expect(section).toHaveTextContent("Downloaded by Devluma, build attestation verified"),
    );
    expect(section).toHaveTextContent(downloaded);
    expect(within(section).getByRole("button", { name: "Update to the latest FrankenPHP" })).toBeEnabled();
  });

  it("says nothing was installed when the attestation doesn't verify", async () => {
    const mock = createMockAdapter({
      ...defaultHandlers,
      get_frankenphp_status: () => status({ detected: [] }),
      download_frankenphp: () => ({ operationId: "op-fp" }),
    });
    await renderApp("/settings/frankenphp", mock);
    const section = await screen.findByRole("region", { name: "FrankenPHP" });
    await userEvent.click(within(section).getByRole("button", { name: "Download the latest FrankenPHP" }));
    act(() =>
      mock.emit("operation://progress", {
        ...progress,
        status: "failed",
        errorCode: "INTEGRITY_ERROR",
        safeMessage: "The build attestation didn't verify: identity mismatch.",
      }),
    );
    expect(await within(section).findByRole("alert")).toHaveTextContent(
      "Not installed: The build attestation didn't verify: identity mismatch. Nothing was changed.",
    );
  });
});

describe("FrankenPHP (user-provided)", () => {
  it("explains why it isn't downloaded and uses the frankenphp.exe the user picks", async () => {
    let current = status();
    const mock = createMockAdapter({
      ...defaultHandlers,
      get_frankenphp_status: () => current,
      set_frankenphp_path: (args) => {
        expect(args).toEqual({ path: exe });
        current = chosen;
        return current;
      },
    });
    const { container } = await renderApp("/settings/frankenphp", mock);
    const section = await screen.findByRole("region", { name: "FrankenPHP" });
    expect(section).toHaveTextContent("rebuilds its Windows release every day");
    expect(section).toHaveTextContent("Not chosen");
    expect(await axeViolations(container)).toEqual([]);

    await userEvent.click(within(section).getByRole("button", { name: `Use ${exe}` }));
    await waitFor(() => expect(section).toHaveTextContent("FrankenPHP 1.13.5 with PHP 8.5.12"));
    expect(section).toHaveTextContent("Your own copy (not verified by Devluma)");
    expect(section).toHaveTextContent("Create a FrankenPHP service");
  });

  it("shows why a chosen copy can't be used, and can't be forgotten while services use it", async () => {
    await renderApp(
      "/settings/frankenphp",
      createMockAdapter({
        ...defaultHandlers,
        get_frankenphp_status: () => ({
          ...chosen,
          services: ["fp"],
          problem: "frankenphp.exe no longer exists.",
        }),
      }),
    );
    const section = await screen.findByRole("region", { name: "FrankenPHP" });
    expect(section).toHaveTextContent("frankenphp.exe no longer exists.");
    expect(within(section).getByRole("button", { name: "Forget FrankenPHP" })).toBeDisabled();
    expect(section).toHaveTextContent("Remove its services first");
  });

  it("is offered in Add service once chosen, with its admin API port", async () => {
    const mock = createMockAdapter({
      ...defaultHandlers,
      get_frankenphp_status: () => chosen,
      create_service: () => ({ operationId: "op-fp" }),
    });
    await renderApp("/services", mock);
    await userEvent.click((await screen.findAllByRole("button", { name: "Add service" }))[0]!);
    const form = await screen.findByRole("form", { name: "Add service" });
    expect(within(form).getByLabelText("Installed version")).toHaveTextContent(
      "FrankenPHP 1.13.5 (your own copy)",
    );
    expect(form).toHaveTextContent("projects' PHP pins don't apply");
    expect(within(form).getByLabelText("Admin API port")).toHaveAttribute("placeholder", "2019");
    await userEvent.click(within(form).getByRole("button", { name: "Create service" }));
    await waitFor(() =>
      expect(mock.calls.find((c) => c.command === "create_service")?.args).toEqual({
        request: {
          installationId: "i-fp",
          name: "frankenphp",
          port: 80,
          adminPort: 2019,
          useExistingData: false,
        },
      }),
    );
  });

  it("isn't offered while the chosen copy has a problem", async () => {
    await renderApp(
      "/services",
      createMockAdapter({
        ...defaultHandlers,
        get_frankenphp_status: () => ({
          ...chosen,
          problem: "It doesn't report a FrankenPHP and PHP version.",
        }),
      }),
    );
    await userEvent.click((await screen.findAllByRole("button", { name: "Add service" }))[0]!);
    expect(
      await screen.findByText(/No web server, database or Mailpit is installed yet/),
    ).toBeInTheDocument();
  });
});
