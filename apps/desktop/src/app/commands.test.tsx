// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it, vi } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { ACTIONS, displayChord } from "@/features/keymap/keymap.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type { ProjectsClient } from "@/ipc/index.ts";

import { CommandRegistry } from "./commands.ts";
import { Palette } from "./Palette.tsx";
import { AppShell } from "./shell.ts";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

/** A shell with no optional backend: sync, history, files and the rest are absent. */
function bare(settings = false, userAgent = "test", projects?: ProjectsClient): AppShell {
  const made = new AppShell({
    ...(settings ? { settings: fakeSettings() } : {}),
    ...(projects ? { projects } : {}),
    sessions: fakeSessions,
    hosts: fakeHosts(),
    vault: fakeVault(),
    userAgent,
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(made);
  return made;
}

const stub = (id: string, available?: () => string | undefined, run = () => {}) => ({
  id,
  label: id,
  keywords: [],
  group: "Navigate" as const,
  ...(available ? { available } : {}),
  run,
});

describe("CommandRegistry", () => {
  it("runs an available command", () => {
    const registry = new CommandRegistry();
    const run = vi.fn<() => void>();
    registry.register(stub("a", undefined, run));
    expect(registry.run("a")).toEqual({ status: "ran" });
    expect(run).toHaveBeenCalledOnce();
  });

  it("returns the reason of an unavailable command and does not run it", () => {
    const registry = new CommandRegistry();
    const run = vi.fn<() => void>();
    registry.register(stub("a", () => "Connect a host first", run));
    expect(registry.run("a")).toEqual({
      status: "unavailable",
      reason: "Connect a host first",
    });
    expect(registry.unavailableReason("a")).toBe("Connect a host first");
    expect(run).not.toHaveBeenCalled();
  });

  it("reads availability again on every run", () => {
    const registry = new CommandRegistry();
    let reason: string | undefined = "not yet";
    const run = vi.fn<() => void>();
    registry.register(stub("a", () => reason, run));
    registry.run("a");
    reason = undefined;
    registry.run("a");
    expect(run).toHaveBeenCalledOnce();
  });

  it("reports an unknown id, and refuses a second command under one id", () => {
    const registry = new CommandRegistry();
    expect(registry.run("nope")).toEqual({ status: "unknown" });
    registry.register(stub("a"));
    expect(() => registry.register(stub("a"))).toThrow(/registered twice/u);
  });

  it("logs a failing async handler and still reports ran", async () => {
    const registry = new CommandRegistry();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    registry.register({
      ...stub("a"),
      run: () => Promise.reject(new Error("boom")),
    });
    expect(registry.run("a")).toEqual({ status: "ran" });
    await vi.waitFor(() => expect(warn).toHaveBeenCalled());
    warn.mockRestore();
  });
});

describe("the shell's commands", () => {
  it.each(["Linux", "Macintosh"])(
    "registers a handler for every shortcut action on %s",
    (platform) => {
      const app = bare(false, platform);
      for (const action of ACTIONS) expect(app.commands.get(action)?.run).toBeTypeOf("function");
    },
  );

  it.each(["Linux", "Macintosh"])(
    "renders every command's active binding on %s",
    async (platform) => {
      const app = bare(false, platform);
      app.setPaletteOpen(true);
      await render(<Palette shell={app} />);
      const options = Array.from(document.querySelectorAll('[role="option"]'));
      for (const action of ACTIONS) {
        if (action === "palette.open") continue;
        const row = options.find((option) => option.id.endsWith(`-${action}`));
        const chord = app.keymap.chords(action)[0];
        expect(row).toBeDefined();
        expect(row?.querySelector("kbd")?.textContent).toBe(
          chord ? displayChord(chord, app.platform) : undefined,
        );
      }
    },
  );

  it("shows a project load failure while other commands stay visible", async () => {
    const app = bare(false, "test", {
      ...fakeProjects({ home: "/home/me" }),
      list: () => Promise.reject(new Error("offline")),
    });
    await app.projects.load();
    app.setPaletteOpen(true);
    const view = await render(<Palette shell={app} />);
    await expect
      .element(view.getByRole("status"))
      .toHaveTextContent("Saved projects could not be loaded.");
    await expect.element(view.getByRole("option", { name: /^New local terminal/u })).toBeVisible();
  });

  it("keeps the five latest commands in Recent", async () => {
    const app = bare();
    const labels = ["One", "Two", "Three", "Four", "Five", "Six"].map((label) => `Sample ${label}`);
    for (const label of labels) app.commands.register(stub(label));
    const view = await render(
      <>
        <button type="button" onClick={() => app.setPaletteOpen(true)}>
          Open palette
        </button>
        <Palette shell={app} />
      </>,
    );
    const opener = view.getByRole("button", { name: "Open palette" });
    const search = view.getByRole("combobox", { name: "Search commands" });
    for (const label of labels) {
      // oxlint-disable-next-line no-await-in-loop -- run commands in the order they become recent
      await opener.click();
      // oxlint-disable-next-line no-await-in-loop -- type into the open palette
      await search.fill(label);
      // oxlint-disable-next-line no-await-in-loop -- each command closes the palette
      await userEvent.keyboard("{Enter}");
    }
    await opener.click();
    const recent = view.getByRole("group", { name: "Recent" }).getByRole("option");
    await expect.element(recent.first()).toHaveTextContent("Sample Six");
    expect(recent.elements().map((option) => option.textContent)).toEqual(
      labels.slice(1).toReversed(),
    );
  });

  it("gives every command a label, and lists the legacy dialogs under Host tools", () => {
    const app = bare();
    for (const command of app.commands.list()) expect(command.label.length).toBeGreaterThan(0);
    const hostTools = app.commands
      .list()
      .filter((c) => c.group === "Host tools")
      .map((c) => c.id);
    expect(hostTools).toEqual(
      expect.arrayContaining([
        "ssh.connect",
        "vault.open",
        "sync.open",
        "history.open",
        "forwards.open",
        "files.open",
        "snippets.open",
        "serial.open",
        "recordings.open",
        "triggers.open",
        "captures.open",
      ]),
    );
  });

  it("opens a legacy dialog through the bridge", () => {
    const app = bare();
    expect(app.commands.run("captures.open")).toEqual({ status: "ran" });
    expect(app.legacy.isOpen("captures")).toBe(true);
    expect(app.legacy.anyOpen()).toBe(true);
    app.legacy.close("captures");
    expect(app.legacy.anyOpen()).toBe(false);
  });

  it("does not open a dialog whose backend this window lacks, and says why", () => {
    const app = bare();
    expect(app.commands.run("sync.open")).toEqual({
      status: "unavailable",
      reason: "Sync is not available in this window",
    });
    expect(app.legacy.isOpen("sync")).toBe(false);
    expect(app.commands.run("serial.open").status).toBe("unavailable");
    expect(app.legacy.isOpen("serial")).toBe(false);
  });

  it("does not act on a tab that is not there", () => {
    const app = bare();
    expect(app.commands.run("tab.close")).toEqual({
      status: "unavailable",
      reason: "No tab is open",
    });
    expect(app.commands.run("pane.splitRight").status).toBe("unavailable");
    expect(app.workspace.getSnapshot().tabs).toHaveLength(0);
    expect(app.commands.run("tab.new")).toEqual({ status: "ran" });
    expect(app.workspace.getSnapshot().tabs).toHaveLength(1);
    expect(app.commands.run("pane.splitRight")).toEqual({ status: "ran" });
  });

  it("requires a split tab to switch between maximised and restored panes", () => {
    const app = bare();
    const id = "pane.maximize";
    expect(app.commands.unavailableReason(id)).toBe("No tab is open");
    app.commands.run("tab.new");
    expect(app.commands.unavailableReason(id)).toBe("Split the tab into panes first");
    app.workspace.split("row");
    expect(app.commands.unavailableReason(id)).toBeUndefined();
    expect(app.commands.get(id)?.label).toBe("Maximise pane");
    app.commands.run(id);
    expect(app.commands.get(id)?.label).toBe("Restore panes");
    app.commands.run(id);
    expect(app.commands.get(id)?.label).toBe("Maximise pane");
  });

  it("says why a file view needs a saved host", () => {
    const app = bare();
    app.commands.run("tab.new");
    expect(app.commands.unavailableReason("files.open")).toMatch(/not available/u);
  });

  it("tells the app menu's three entries apart, and Open start screen opens Start", () => {
    const app = bare();
    expect(app.commands.get("app.startScreen")?.label).toBe("Open start screen");
    expect(app.commands.run("app.startScreen")).toEqual({ status: "ran" });
    expect(app.start.getSnapshot().open).toBe(true);
    expect(app.commands.get("app.settings")?.label).toBe("Settings");
    expect(app.commands.get("app.quit")?.label).toBe("Quit Tauminus");
  });

  it("Settings opens the dialog through the registry and Ctrl+comma, and says why it cannot without a store", () => {
    const without = bare();
    expect(without.commands.run("app.settings")).toEqual({
      status: "unavailable",
      reason: "Settings are not available in this window",
    });
    const app = bare(true);
    expect(app.commands.unavailableReason("app.settings")).toBeUndefined();
    expect(app.commands.run("app.settings")).toEqual({ status: "ran" });
    expect(app.settings.controller.request).toEqual({});
    app.settings.controller.close();
    const key = new KeyboardEvent("keydown", {
      key: ",",
      code: "Comma",
      ctrlKey: true,
      bubbles: true,
      cancelable: true,
    });
    expect(app.handleKey(key)).toBe(true);
    expect(key.defaultPrevented).toBe(true);
    expect(app.settings.controller.request).toEqual({});
  });

  it("applies the stored appearance at start and keeps no theme command", async () => {
    const client = fakeSettings();
    await client.set("appearance.theme", "dark");
    await client.set("appearance.density", "compact");
    const root = document.documentElement;
    const app = new AppShell({
      sessions: fakeSessions,
      hosts: fakeHosts(),
      vault: fakeVault(),
      userAgent: "test",
      storage: localStorage,
      root,
      clipboard: undefined,
      settings: client,
    });
    shells.push(app);
    await app.settings.load();
    expect(root.classList.contains("dark")).toBe(true);
    expect(root.getAttribute("data-density")).toBe("compact");
    expect(app.settings.theme).toBe("dark");
    expect(app.commands.get("theme.cycle")).toBeUndefined();
    root.classList.remove("dark");
    root.removeAttribute("data-density");
  });

  it("shows the reason for a key that cannot run, and keeps the key's default off", () => {
    const app = bare();
    const event = new KeyboardEvent("keydown", {
      key: "w",
      ctrlKey: true,
      shiftKey: true,
      bubbles: true,
      cancelable: true,
    });
    expect(app.handleKey(event)).toBe(true);
    expect(event.defaultPrevented).toBe(true);
    expect(app.hosts.getSnapshot().notice).toBe("No tab is open");
  });
});
