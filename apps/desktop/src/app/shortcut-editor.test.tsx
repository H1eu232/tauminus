// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeSnippets } from "@/ipc/fake-snippets.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type { SettingsClient } from "@/ipc/index.ts";

import { Root } from "./Root.tsx";
import { AppShell } from "./shell.ts";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

async function shell(settings: SettingsClient = fakeSettings()): Promise<AppShell> {
  const made = new AppShell({
    sessions: fakeSessions,
    hosts: fakeHosts(),
    vault: fakeVault(),
    snippets: fakeSnippets(() => []),
    settings,
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(made);
  await made.settings.load();
  return made;
}

const press = (
  code: string,
  key: string,
  mods: { ctrl?: boolean; alt?: boolean; shift?: boolean },
) => ({
  code,
  key,
  ctrlKey: mods.ctrl ?? false,
  altKey: mods.alt ?? false,
  shiftKey: mods.shift ?? false,
  metaKey: false,
});

describe("a binding recorded in Settings", () => {
  it("changes the key that runs the action and every label that shows it", async () => {
    const app = await shell();
    const screen = await render(<Root shell={app} />);
    expect(app.keymap.match(press("KeyT", "T", { ctrl: true, shift: true }))).toBe("tab.new");

    app.settings.open({ group: "shortcuts" });
    const key = screen.getByRole("button", {
      name: /^(Edit shortcut|Recording a shortcut) for New local terminal\b/,
    });
    await key.click();
    await userEvent.keyboard("{Control>}{Alt>}n{/Alt}{/Control}");
    await expect.element(key).toHaveTextContent("Ctrl+Alt+N");

    // The match: the new chord runs it, the old one runs nothing.
    await expect
      .poll(() => app.keymap.match(press("KeyN", "n", { ctrl: true, alt: true })))
      .toBe("tab.new");
    expect(app.keymap.match(press("KeyT", "T", { ctrl: true, shift: true }))).toBeUndefined();
    // An input method that hides the letter still matches by the physical key.
    expect(app.keymap.match(press("KeyN", "Process", { ctrl: true, alt: true }))).toBe("tab.new");

    // The labels: the palette row and the new tab button read the binding in effect.
    app.settings.controller.close();
    app.setPaletteOpen(true);
    const row = screen.getByRole("option", { name: /New local terminal/ });
    await expect.element(row).toBeVisible();
    expect(row.element().querySelector("kbd")?.textContent).toBe("Ctrl+Alt+N");
    app.setPaletteOpen(false);
    await expect
      .element(screen.getByRole("button", { name: "New tab", exact: true }))
      .toHaveAttribute("data-kbd", "Ctrl+Alt+N for a local terminal");
  });
});

describe("the keymap the shell matches", () => {
  it("opens Settings with the key bound to it and no other", async () => {
    const settings = fakeSettings();
    await settings.set("input.keymap", JSON.stringify({ other: { "app.settings": ["f9"] } }));
    const app = await shell(settings);
    const screen = await render(<Root shell={app} />);
    await userEvent.keyboard("{Control>},{/Control}");
    expect(app.settings.controller.request).toBeUndefined();
    await userEvent.keyboard("{F9}");
    await expect.element(screen.getByRole("dialog", { name: "Settings" })).toBeVisible();
  });

  it("starts with the bindings the store holds", async () => {
    const settings = fakeSettings();
    await settings.set("input.keymap", JSON.stringify({ other: { "tab.new": ["f7"] } }));
    const app = await shell(settings);
    expect(app.keymap.match(press("F7", "F7", {}))).toBe("tab.new");
    expect(app.keymap.chords("tab.new")).toEqual(["f7"]);
  });

  it("follows a change the store reports and tells the views", async () => {
    const settings = fakeSettings();
    const app = await shell(settings);
    let told = 0;
    const stop = app.subscribe(() => {
      told += 1;
    });
    const views = await settings.set("input.keymap", JSON.stringify({ other: { "tab.new": [] } }));
    app.settings.take(views);
    stop();
    expect(app.keymap.chords("tab.new")).toEqual([]);
    expect(app.keymap.match(press("KeyT", "T", { ctrl: true, shift: true }))).toBeUndefined();
    expect(told).toBeGreaterThan(0);
  });

  it("ignores the old webview copy and reads only the store", async () => {
    localStorage.setItem("tauminus.keymap", JSON.stringify({ "tab.new": ["f8"] }));
    try {
      const app = await shell();
      expect(app.keymap.chords("tab.new")).toEqual(["ctrl+shift+t"]);
    } finally {
      localStorage.removeItem("tauminus.keymap");
    }
  });
});
