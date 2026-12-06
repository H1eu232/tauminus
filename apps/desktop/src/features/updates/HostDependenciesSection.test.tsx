// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";
import "@/design/tokens.css";
import "@/design/primitives.css";
import { SettingsDialog } from "@/features/settings-dialog/SettingsDialog.tsx";
import { FakeHostDependencies } from "@/ipc/fake-host-dependencies.ts";
import { SessionCommandError } from "@/ipc/index.ts";
import { FakeInstalls } from "@/ipc/fake-install.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import type { HostDependenciesClient, HostDependencyView } from "@/ipc/index.ts";
import { HostDependenciesSection } from "./HostDependenciesSection.tsx";

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<T>((ok, fail) => {
    resolve = ok;
    reject = fail;
  });
  return { promise, resolve, reject };
}

const hosts = [
  { id: "h1", name: "Build server", online: true, ssh: true },
  { id: "h2", name: "Backup", online: true, ssh: true },
];
const tmux = () => page.getByRole("region", { name: "tmux", exact: true });
const button = (name: string) => page.getByRole("button", { name, exact: true });
async function choose(name: string) {
  await button("Dependency host").click();
  await page.getByRole("option", { name, exact: true }).click();
}
async function fixture(overrides: Partial<HostDependencyView> = {}) {
  const deps = new FakeHostDependencies();
  const { rows } = await deps.check("h1");
  deps.saved.set(
    "h1",
    rows.map((r) => (r.id === "tmux" ? Object.assign({}, r, overrides) : r)),
  );
  const installs = new FakeInstalls((host, version) => deps.verified(host, version));
  return { deps, installs };
}

describe("Host dependencies in Settings", () => {
  it("waits for an explicit host, reads only saved data on selection and offers source instructions for an agent", async () => {
    const { deps, installs } = await fixture();
    const get = vi.spyOn(deps, "get");
    const check = vi.spyOn(deps, "check");
    await render(
      <SettingsDialog
        client={fakeSettings()}
        hosts={hosts}
        dependencies={deps}
        installs={installs}
        onClose={() => undefined}
      />,
    );
    await button("Updates & dependencies").click();
    await expect.element(button("Dependency host")).toBeVisible();
    expect(get).not.toHaveBeenCalled();
    await choose("Build server");
    await expect.element(tmux().getByText("3.3a", { exact: true })).toBeVisible();
    expect(get).toHaveBeenCalledWith("h1");
    expect(check).not.toHaveBeenCalled();
    expect(installs.calls).toEqual([]);
    const codex = page.getByRole("region", { name: "Codex", exact: true });
    await codex.getByText("Open instructions").click();
    await expect.element(codex.getByText(/original installation instructions/)).toBeVisible();
    expect(codex.getByRole("button", { name: "Update" }).query()).toBeNull();
  });

  it("keeps the old version on check failure and blocks Update while checking and after failure", async () => {
    const { deps, installs } = await fixture();
    const pending = deferred<Awaited<ReturnType<typeof deps.check>>>();
    vi.spyOn(deps, "check").mockReturnValueOnce(pending.promise);
    await render(
      <HostDependenciesSection client={deps} installs={installs} hosts={hosts} scope="h1" />,
    );
    await button("Check dependencies").click();
    await expect
      .element(tmux().getByRole("button", { name: "Update" }))
      .toHaveAttribute("data-reason", "A dependency check is running");
    pending.reject(new Error("Connection dropped"));
    await expect.element(tmux().getByText("Check failed", { exact: true })).toBeVisible();
    await expect.element(tmux().getByText("3.3a", { exact: true })).toBeVisible();
    expect(tmux().getByText("Not installed", { exact: true }).query()).toBeNull();
    await button("Check dependencies").click();
    await expect.element(tmux().getByText("Update available", { exact: true })).toBeVisible();
  });

  it.each([
    ["offline", false, {}, "Host is offline"],
    [
      "manual installation",
      true,
      { action: null, reason: "Update from the original source" },
      "Update from the original source",
    ],
    [
      "missing permission",
      true,
      { action: null, reason: "Passwordless sudo is required" },
      "Passwordless sudo is required",
    ],
    ["no update", true, { action: null, status: "upToDate" }, "Up to date"],
  ] as const)("blocks an update for %s with the reason", async (_case, online, row, reason) => {
    const { deps, installs } = await fixture(row);
    await render(
      <HostDependenciesSection
        client={deps}
        installs={installs}
        hosts={[{ id: "h1", name: "Build server", ssh: true, online }]}
        scope="h1"
      />,
    );
    await expect
      .element(tmux().getByRole("button", { name: "Update" }))
      .toHaveAttribute("data-reason", reason);
    expect(installs.calls).toEqual([]);
  });

  it("shows both sessions before Postpone or Update now, enforces the typed name and reads the verified version and log", async () => {
    const { deps, installs } = await fixture();
    installs.script = {
      sessions: ["editor", "build"],
      confirmName: "Build server",
      log: ["Updating tmux"],
      end: { kind: "succeeded", version: "3.4" },
    };
    await render(
      <HostDependenciesSection client={deps} installs={installs} hosts={hosts} scope="h1" />,
    );
    await tmux().getByRole("button", { name: "Update" }).click();
    await expect.element(page.getByText("These sessions will keep running:")).toBeVisible();
    await expect.element(page.getByText("editor", { exact: true })).toBeVisible();
    await expect.element(page.getByText("build", { exact: true })).toBeVisible();
    await button("Postpone").click();
    expect(installs.calls.some((c) => c.startsWith("run"))).toBe(false);
    await tmux().getByRole("button", { name: "Update" }).click();
    await expect.element(button("Update now")).toHaveAttribute("aria-disabled", "true");
    await page.getByRole("textbox", { name: "Type Build server to confirm" }).fill("Build server");
    await button("Update now").click();
    await expect.element(button("Done")).toBeVisible();
    await page.getByText("Log", { exact: true }).click();
    await expect.element(page.getByLabelText("Update log")).toBeVisible();
    expect(
      page.getByLabelText("Update log").element().textContent?.trimEnd().split("\n").at(-1),
    ).toBe("Verified tmux 3.4.");
    await button("Done").click();
    await expect.element(tmux().getByRole("status")).toHaveTextContent("Up to date");
    expect(installs.calls.filter((c) => c.startsWith("run"))).toHaveLength(1);
  });

  it("lists sessions at risk before approval and retries a failed update using a fresh update plan", async () => {
    const { deps, installs } = await fixture();
    installs.script = {
      sessionsAtRisk: true,
      sessions: ["work"],
      end: { kind: "failed", message: "Package manager failed", exit: 1 },
    };
    await render(
      <HostDependenciesSection client={deps} installs={installs} hosts={hosts} scope="h1" />,
    );
    await tmux().getByRole("button", { name: "Update" }).click();
    await expect.element(page.getByText("These sessions would be lost:")).toBeVisible();
    await expect.element(page.getByText("work", { exact: true })).toBeVisible();
    await button("Update now").click();
    await expect.element(page.getByText("Package manager failed")).toBeVisible();
    expect((await deps.get("h1")).rows[0]?.version).toBe("3.3a");
    installs.script.end = { kind: "succeeded", version: "3.4" };
    await button("Retry").click();
    await button("Update now").click();
    await button("Done").click();
    await expect.element(tmux().getByRole("status")).toHaveTextContent("Up to date");
    expect(installs.calls.filter((c) => c.startsWith("updatePlan"))).toHaveLength(2);
  });

  it("preserves the saved version when a failed check overtakes the first inventory read", async () => {
    const { deps, installs } = await fixture();
    const first = deferred<Awaited<ReturnType<typeof deps.get>>>();
    vi.spyOn(deps, "get").mockReturnValueOnce(first.promise);
    vi.spyOn(deps, "check").mockRejectedValueOnce(new Error("Connection lost"));
    await render(
      <HostDependenciesSection client={deps} installs={installs} hosts={hosts} scope="h1" />,
    );
    await button("Check dependencies").click();
    await expect.element(tmux().getByRole("status")).toHaveTextContent("Check failed");
    await expect.element(tmux().getByText("3.3a", { exact: true })).toBeVisible();
    first.resolve({ rows: [] });
    await expect.element(tmux().getByRole("status")).toHaveTextContent("Check failed");
  });

  it("rejoins a check after returning to the host and never runs it twice", async () => {
    const { deps, installs } = await fixture();
    const pending = deferred<Awaited<ReturnType<typeof deps.check>>>();
    const check = vi.spyOn(deps, "check").mockReturnValueOnce(pending.promise);
    await render(<HostDependenciesSection client={deps} installs={installs} hosts={hosts} />);
    await choose("Build server");
    await button("Check dependencies").click();
    await choose("Backup");
    await choose("Build server");
    await expect.element(tmux().getByText("3.3a", { exact: true })).toBeVisible();
    await expect
      .element(tmux().getByRole("button", { name: "Update" }))
      .toHaveAttribute("data-reason", "A dependency check is running");
    deps.verified("h1", "3.5");
    pending.resolve(await deps.get("h1"));
    await expect.element(tmux().getByRole("status")).toHaveTextContent("Up to date");
    expect(check).toHaveBeenCalledTimes(1);
  });

  it("postponing an old review leaves a newly claimed run alone", async () => {
    const { deps, installs } = await fixture();
    const stop = deferred<void>();
    installs.script.hold = stop.promise;
    await render(
      <HostDependenciesSection client={deps} installs={installs} hosts={hosts} scope="h1" />,
    );
    await tmux().getByRole("button", { name: "Update" }).click();
    await expect.element(button("Postpone")).toBeVisible();
    const plan = (await installs.status("h1")).plan;
    if (!plan) throw new Error("Missing plan");
    const run = installs.run("h1", plan.id, null, () => undefined);
    await button("Postpone").click();
    expect((await installs.status("h1")).phase).toBe("running");
    expect(installs.calls).toContain("postpone h1 " + plan.id);
    stop.resolve();
    await run;
  });

  it("preserves the inventory and reveals the operation when another window wins the host slot", async () => {
    const { deps, installs } = await fixture();
    await render(
      <HostDependenciesSection client={deps} installs={installs} hosts={hosts} scope="h1" />,
    );
    await expect.element(tmux().getByRole("status")).toHaveTextContent("Update available");
    await installs.plan("h1", "tmux", "update");
    vi.spyOn(deps, "check").mockRejectedValueOnce(
      new SessionCommandError({
        code: "busy",
        message: "Another operation is active on this host.",
      }),
    );
    await button("Check dependencies").click();
    await expect.element(button("View operation")).toBeVisible();
    await expect.element(tmux().getByRole("status")).toHaveTextContent("Update available");
    await button("View operation").click();
    await expect.element(button("Postpone")).toBeVisible();
    expect(installs.calls.filter((c) => c.startsWith("run"))).toEqual([]);
  });

  it("never creates a plan when a hidden operation disappears before it is reopened", async () => {
    const { deps, installs } = await fixture();
    await installs.plan("h1", "tmux", "update");
    await render(
      <HostDependenciesSection client={deps} installs={installs} hosts={hosts} scope="h1" />,
    );
    await expect.element(button("View operation")).toBeVisible();
    await installs.cancel("h1");
    await button("View operation").click();
    await expect.element(page.getByText(/This operation is no longer active/)).toBeVisible();
    await page
      .getByRole("dialog")
      .getByRole("button", { name: "Close", exact: true })
      .last()
      .click();
    expect(installs.calls).toEqual(["updatePlan h1 tmux", "cancel h1"]);
    await expect
      .element(tmux().getByRole("button", { name: "Update" }))
      .not.toHaveAttribute("aria-disabled", "true");
  });

  it("shows a recovered outcome without a plan and requires a fresh choice", async () => {
    const { deps, installs } = await fixture();
    installs.hold("h1", "Checking the interrupted package manager.");
    installs.script.held = { gone: true, note: "" };
    await render(
      <HostDependenciesSection client={deps} installs={installs} hosts={hosts} scope="h1" />,
    );
    await button("View operation").click();
    await button("Check again").click();
    await expect
      .element(page.getByText("Check dependencies again before choosing an operation."))
      .toBeVisible();
    expect(button("Retry").query()).toBeNull();
    await button("Done").click();
    expect(installs.calls).toEqual(["recheck h1", "dismiss h1"]);
  });

  it("ignores a late check after selecting a different host, and clears a removed selection", async () => {
    const { deps, installs } = await fixture();
    const late = deferred<Awaited<ReturnType<typeof deps.get>>>();
    const client: HostDependenciesClient = { get: (h) => deps.get(h), check: () => late.promise };
    const section = (available: typeof hosts) => (
      <HostDependenciesSection client={client} hosts={available} installs={installs} />
    );
    const screen = await render(section(hosts));
    await choose("Build server");
    await button("Check dependencies").click();
    await choose("Backup");
    late.resolve(await deps.get("h1"));
    await expect.element(tmux().getByText("Never", { exact: true })).toBeVisible();
    expect(tmux().getByText("3.3a", { exact: true }).query()).toBeNull();
    await screen.rerender(section(hosts.slice(0, 1)));
    await expect.element(button("Dependency host")).toHaveTextContent("Choose a host");
    expect(tmux().query()).toBeNull();
  });
});
