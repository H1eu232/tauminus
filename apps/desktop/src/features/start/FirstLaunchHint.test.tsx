// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { afterEach, describe, expect, it, vi } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { Root } from "@/app/Root.tsx";
import { AppShell } from "@/app/shell.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeRecents } from "@/ipc/fake-recents.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeSnippets } from "@/ipc/fake-snippets.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import type { HostsClient, SettingsClient } from "@/ipc/index.ts";
import { HOME_TERMINAL } from "@/features/workspace/workspace.ts";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

/** A shell as main.tsx makes it: settings read before the workspace. */
async function launch(
  options: { settings?: SettingsClient; hosts?: HostsClient; storage?: Storage } = {},
): Promise<AppShell> {
  const made = new AppShell({
    sessions: fakeSessions,
    hosts: options.hosts ?? fakeHosts(),
    vault: fakeVault(),
    snippets: fakeSnippets(() => []),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
    settings: options.settings ?? fakeSettings(),
    recents: fakeRecents(),
  });
  shells.push(made);
  await made.settings.load();
  await made.restoreWorkspace(fakeWorkspace(options.storage ? { storage: options.storage } : {}));
  return made;
}

const hint = () => document.querySelector('section[aria-label="Getting started"]');

/** A Storage that lives in the test, for a "restart" that keeps it. */
class MemoryStorage implements Storage {
  readonly #items = new Map<string, string>();
  get length(): number {
    return this.#items.size;
  }
  clear(): void {
    this.#items.clear();
  }
  getItem(key: string): string | null {
    return this.#items.get(key) ?? null;
  }
  key(index: number): string | null {
    return [...this.#items.keys()][index] ?? null;
  }
  removeItem(key: string): void {
    this.#items.delete(key);
  }
  setItem(key: string, value: string): void {
    this.#items.set(key, value);
  }
}

describe("first-launch hint", () => {
  it("offers to connect a host, import ~/.ssh/config or open a project over the first local terminal", async () => {
    const app = await launch();
    const view = await render(<Root shell={app} />);
    const region = view.getByRole("region", { name: "Getting started" });
    await expect.element(region).toBeVisible();
    expect(hint()!.textContent).toMatch(/^Local shell ready\. Optional:/u);
    await expect
      .element(region.getByRole("button", { name: "Import from ~/.ssh/config" }))
      .toBeVisible();
    expect([...hint()!.querySelectorAll("button")].map((b) => b.textContent)).toEqual([
      "Connect SSH host",
      "Import from ~/.ssh/config",
      "Open a project",
      "",
    ]);
  });

  it("each button only opens something: no host connects and no tab opens", async () => {
    const app = await launch();
    // Recorded, not run: what each command opens has tests of its own.
    const run = vi.spyOn(app.commands, "run").mockReturnValue({ status: "ran" });
    const connect = vi.spyOn(app.workspace, "newTab");
    const view = await render(<Root shell={app} />);
    const region = view.getByRole("region", { name: "Getting started" });
    await userEvent.click(region.getByRole("button", { name: "Connect SSH host" }));
    expect(run).toHaveBeenLastCalledWith("hosts.add");
    await userEvent.click(region.getByRole("button", { name: "Import from ~/.ssh/config" }));
    expect(run).toHaveBeenLastCalledWith("hosts.import");
    await userEvent.click(region.getByRole("button", { name: "Open a project" }));
    expect(run).toHaveBeenLastCalledWith("palette.projects");
    expect(run).toHaveBeenCalledTimes(3);
    expect(connect).not.toHaveBeenCalled();
    expect(app.workspace.getSnapshot().tabs).toHaveLength(1);
  });

  it("leaves out the import when ~/.ssh/config names no host", async () => {
    const hosts = fakeHosts();
    hosts.configAliases = () => Promise.resolve(0);
    const app = await launch({ hosts });
    const view = await render(<Root shell={app} />);
    await expect.element(view.getByRole("region", { name: "Getting started" })).toBeVisible();
    expect(hint()!.textContent).toContain("Connect SSH host");
    expect(app.hosts.getSnapshot().configAliases).toBe(0);
    expect(hint()!.textContent).not.toContain("ssh/config");
  });

  it("shows on the first launch only", async () => {
    const storage = new MemoryStorage();
    const first = await launch({ storage });
    expect(first.start.getSnapshot().firstLaunch).toBe(true);
    const view = await render(<Root shell={first} />);
    await expect.element(view.getByRole("region", { name: "Getting started" })).toBeVisible();
    await view.unmount();
    first.dispose();

    // The next launch finds the tab the first one saved.
    const second = await launch({ storage });
    await render(<Root shell={second} />);
    expect(second.workspace.getSnapshot().tabs).toHaveLength(1);
    expect(hint()).toBeNull();
  });

  it("stays dismissed after a restart, even one that finds nothing saved", async () => {
    const kept = new MemoryStorage();
    const settings = fakeSettings(kept);
    const app = await launch({ settings });
    const view = await render(<Root shell={app} />);
    await userEvent.click(
      view
        .getByRole("region", { name: "Getting started" })
        .getByRole("button", { name: "Dismiss hint" }),
    );
    expect(hint()).toBeNull();
    // Focus goes back to the terminal it covered.
    await expect.poll(() => document.activeElement?.closest(".xterm")).not.toBeNull();
    await expect
      .poll(async () => (await settings.list()).find((s) => s.id === "start.hintShown")?.value)
      .toEqual({ bool: true });
    await view.unmount();
    app.dispose();

    // A new settings client over the same storage: the app started again.
    const again = await launch({ settings: fakeSettings(kept) });
    expect(again.start.getSnapshot().firstLaunch).toBe(true);
    await render(<Root shell={again} />);
    expect(hint()).toBeNull();
  });

  it("hides at once and says so when it cannot be kept closed", async () => {
    const settings = fakeSettings();
    settings.set = () => Promise.reject(new Error("settings.json is read-only"));
    const app = await launch({ settings });
    const toasts: string[] = [];
    app.onToast((message) => toasts.push(message));
    const view = await render(<Root shell={app} />);
    await userEvent.click(
      view
        .getByRole("region", { name: "Getting started" })
        .getByRole("button", { name: "Dismiss hint" }),
    );
    expect(hint()).toBeNull();
    await expect
      .poll(() => toasts)
      .toEqual(["The hint may show again on the next launch: settings.json is read-only"]);
  });

  it("shows once: a later launch that again finds nothing saved does not bring it back", async () => {
    const kept = new MemoryStorage();
    const settings = fakeSettings(kept);
    const first = await launch({ settings });
    const view = await render(<Root shell={first} />);
    await expect.element(view.getByRole("region", { name: "Getting started" })).toBeVisible();
    // Showing it marks it, before any dismissal.
    await expect
      .poll(async () => (await settings.list()).find((s) => s.id === "start.hintShown")?.value)
      .toEqual({ bool: true });
    // The hint stays for the rest of this window.
    expect(hint()).not.toBeNull();
    await view.unmount();
    first.dispose();

    // Every tab was closed, so the next launch finds nothing saved.
    const again = await launch({ settings: fakeSettings(kept) });
    expect(again.start.getSnapshot().firstLaunch).toBe(true);
    await render(<Root shell={again} />);
    expect(hint()).toBeNull();
  });

  it("stays hidden when the settings could not be read", async () => {
    const settings = fakeSettings();
    settings.list = () => Promise.reject(new Error("settings.json is not valid JSON"));
    const app = await launch({ settings });
    expect(app.start.getSnapshot().firstLaunch).toBe(true);
    await render(<Root shell={app} />);
    expect(hint()).toBeNull();
  });

  it("shows only while the shown tab is on This computer", async () => {
    const app = await launch();
    const view = await render(<Root shell={app} />);
    await expect.element(view.getByRole("region", { name: "Getting started" })).toBeVisible();
    app.workspace.newTab(HOME_TERMINAL, {
      kind: "host",
      hostId: "web",
      label: "web",
      target: {
        destination: { user: "me", host: "web.test", port: 22 },
        route: { kind: "direct" },
      },
    });
    await expect.poll(hint).toBeNull();
  });

  it("does not show on a launch with saved hosts", async () => {
    const hosts = fakeHosts();
    await hosts.saveHost({ label: "web", address: "web.test" });
    const app = await launch({ hosts });
    await render(<Root shell={app} />);
    expect(app.start.getSnapshot().firstLaunch).toBe(false);
    expect(hint()).toBeNull();
  });
});
