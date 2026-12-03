// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { StrictMode } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { HOME_TERMINAL } from "@/features/workspace/workspace.ts";
import { setTheme, resetTheme } from "@/design/test-support.tsx";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeSnippets } from "@/ipc/fake-snippets.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type { SessionClient, TerminalSession } from "@/ipc/index.ts";

import { Root } from "./Root.tsx";
import { AppShell } from "./shell.ts";

const bar = () => document.querySelector('footer[aria-label="Status bar"]')?.textContent;

const name = () => document.querySelector<HTMLInputElement>("dialog[open] input[required]");
const dock = () => document.querySelector('aside[aria-label="Hosts"]');
const query = () =>
  document.querySelector<HTMLInputElement>('input[aria-label="Search hosts"]')?.value;

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
  resetTheme();
});

function shell(sessions: SessionClient = fakeSessions, hosts = fakeHosts()): AppShell {
  const made = new AppShell({
    sessions,
    hosts,
    vault: fakeVault(),
    snippets: fakeSnippets(() => []),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(made);
  return made;
}

describe("Root", () => {
  it("opens no session twice and closes none when StrictMode mounts it again", async () => {
    setTheme("light");
    const opened: TerminalSession[] = [];
    const closes: ReturnType<typeof vi.spyOn>[] = [];
    const sessions: SessionClient = {
      async open(spec, size, events) {
        const session = await fakeSessions.open(spec, size, events);
        opened.push(session);
        closes.push(vi.spyOn(session, "close"));
        return session;
      },
    };
    const app = shell(sessions);
    app.workspace.newTab(HOME_TERMINAL);
    const view = await render(
      <StrictMode>
        <Root shell={app} />
      </StrictMode>,
    );
    const terminal = app.workspace.terminal(app.workspace.activeTab!.focused)!;
    await vi.waitFor(() => expect(terminal.getStatus().kind).toBe("running"));
    expect(opened).toHaveLength(1);

    // A remount of the whole root: the terminal and its session stay.
    await view.rerender(
      <StrictMode>
        <Root key="again" shell={app} />
      </StrictMode>,
    );
    await view.unmount();
    await render(
      <StrictMode>
        <Root shell={app} />
      </StrictMode>,
    );
    expect(app.workspace.terminal(app.workspace.activeTab!.focused)).toBe(terminal);
    expect(terminal.getStatus().kind).toBe("running");
    expect(opened).toHaveLength(1);
    for (const close of closes) expect(close).not.toHaveBeenCalled();
  });

  it("shows the frame with one local shell and the status Local shell", async () => {
    const app = shell();
    app.workspace.newTab(HOME_TERMINAL);
    const view = await render(<Root shell={app} />);
    await expect.element(view.getByRole("banner")).toBeVisible();
    await expect.element(view.getByRole("button", { name: "Search commands" })).toBeVisible();
    await expect.element(view.getByRole("tablist", { name: "Terminal tabs" })).toBeVisible();
    await expect
      .element(view.getByRole("contentinfo", { name: "Status bar" }).first())
      .toHaveTextContent("Local shell");
  });

  it("shows the name of the selected host in the status bar", async () => {
    const hosts = fakeHosts();
    await hosts.saveHost({
      label: "db-prod",
      address: "prompt.test",
      protocol: "telnet",
    });
    const app = shell(fakeSessions, hosts);
    await app.hosts.load();
    app.connectHost(app.hosts.getSnapshot().view.hosts[0]!);
    const view = await render(<Root shell={app} />);
    await expect
      .element(view.getByRole("contentinfo", { name: "Status bar" }))
      .toHaveTextContent("db-prod");
    await expect
      .element(view.getByRole("contentinfo", { name: "Status bar" }))
      .not.toHaveTextContent("Local shell");
    // Back to a local tab.
    app.commands.run("tab.new");
    await vi.waitFor(() => expect(bar()).toBe("Local shell"));
  });

  it("lists Open start screen with its reason, Settings and Quit in the app menu", async () => {
    const app = shell();
    app.workspace.newTab(HOME_TERMINAL);
    const view = await render(<Root shell={app} />);
    await userEvent.click(view.getByRole("button", { name: "tauminus" }));
    const menu = view.getByRole("menu", { name: "App menu" });
    const items = menu.getByRole("menuitem");
    await expect.element(items.nth(0)).toBeVisible();
    const text = (n: number) => items.nth(n).element().textContent;
    expect(text(0)).toContain("Open start screen");
    await expect.element(items.nth(0)).toHaveAttribute("aria-disabled", "true");
    expect(text(0)).toContain("M2-15");
    expect(text(1)).toContain("Settings");
    expect(text(2)).toContain("Quit");
  });

  it("opens the palette from the header and lists the legacy dialogs under Host tools", async () => {
    const app = shell();
    app.workspace.newTab(HOME_TERMINAL);
    const view = await render(<Root shell={app} />);
    await userEvent.click(view.getByRole("button", { name: "Search commands" }));
    await expect.element(view.getByRole("dialog", { name: "Command palette" })).toBeVisible();
    await expect.element(view.getByText("Host tools", { exact: true })).toBeVisible();
    await expect.element(view.getByRole("option", { name: /Open the vault/u })).toBeVisible();
    // A command that cannot run shows its reason and is skipped.
    const sync = view.getByRole("option", { name: /Sync hosts and snippets/u });
    await expect.element(sync).toBeVisible();
    expect(sync.element().textContent).toContain("not available in this window");
  });

  it("opens the sidebar sheet of a narrow window from hosts.toggle, and saves no choice", async () => {
    localStorage.setItem("tauminus.sidebar", "1");
    const app = shell();
    app.workspace.newTab(HOME_TERMINAL);
    await render(
      <div style={{ width: 500, height: 600 }}>
        <Root shell={app} />
      </div>,
    );
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("narrow"));
    expect(app.commands.run("hosts.toggle")).toEqual({ status: "ran" });
    await vi.waitFor(() => expect(document.querySelector('[aria-label="Sidebar"]')).not.toBeNull());
    expect(app.getState().navSheet).toBe(true);
    expect(localStorage.getItem("tauminus.sidebar")).toBe("1");
    app.commands.run("hosts.toggle");
    await vi.waitFor(() => expect(document.querySelector('[aria-label="Sidebar"]')).toBeNull());
    // An import shows the list it adds to, in the sheet, and still saves nothing.
    app.commands.run("hosts.importCsv");
    await vi.waitFor(() => expect(document.querySelector('[aria-label="Sidebar"]')).not.toBeNull());
    expect(localStorage.getItem("tauminus.sidebar")).toBe("1");
  });

  it("docks the sidebar in a medium window, where toggling saves the choice the user sees", async () => {
    localStorage.setItem("tauminus.sidebar", "1");
    const app = shell();
    app.workspace.newTab(HOME_TERMINAL);
    await render(
      <div style={{ width: 900, height: 600 }}>
        <Root shell={app} />
      </div>,
    );
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("medium"));
    expect(document.querySelector('aside[aria-label="Hosts"]')).not.toBeNull();
    app.commands.run("hosts.toggle");
    await vi.waitFor(() => expect(document.querySelector('aside[aria-label="Hosts"]')).toBeNull());
    expect(document.querySelector('[aria-label="Sidebar"]')).toBeNull();
    expect(localStorage.getItem("tauminus.sidebar")).toBe("0");
    app.commands.run("hosts.importCsv");
    await vi.waitFor(() =>
      expect(document.querySelector('aside[aria-label="Hosts"]')).not.toBeNull(),
    );
    expect(app.getState().navSheet).toBe(false);
  });

  it("keeps an open host editor and its text through every layout change", async () => {
    const app = shell();
    app.workspace.newTab(HOME_TERMINAL);
    const box = (width: number) => (
      <div style={{ width, height: 700 }}>
        <Root shell={app} />
      </div>
    );
    const view = await render(box(820));
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("medium"));
    await userEvent.click(view.getByRole("button", { name: "Add host" }));
    await vi.waitFor(() => expect(name()).not.toBeNull());
    await userEvent.type(view.getByRole("textbox", { name: "Name" }), "db-prod");
    await userEvent.type(view.getByRole("textbox", { name: "Address" }), "10.0.0.5");
    const addr = view.getByRole("textbox", { name: "Address" }).element();

    await view.rerender(box(770));
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("narrow"));
    // The editor follows the window into the sheet, still modal and still filled.
    await vi.waitFor(() => expect(document.querySelector('[aria-label="Sidebar"]')).not.toBeNull());
    expect(name()?.value).toBe("db-prod");
    expect(document.querySelector("dialog:modal")).not.toBeNull();

    await view.rerender(box(1200));
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("wide"));
    expect(name()?.value).toBe("db-prod");
    expect(document.querySelector("dialog:modal")).not.toBeNull();
    // The caret is still in Address: more keys land there, and Name is untouched.
    expect(document.activeElement).toBe(addr);
    await userEvent.keyboard("0");
    expect(addr instanceof HTMLInputElement && addr.value).toBe("10.0.0.50");
    expect(name()?.value).toBe("db-prod");
  });

  it("keeps the host search text through every layout change, in both directions", async () => {
    const app = shell();
    app.workspace.newTab(HOME_TERMINAL);
    const box = (width: number) => (
      <div style={{ width, height: 700 }}>
        <Root shell={app} />
      </div>
    );
    const view = await render(box(1200));
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("wide"));
    await userEvent.type(view.getByRole("searchbox", { name: "Search hosts" }), "web");
    for (const [width, mode] of [
      [820, "medium"],
      [500, "narrow"],
      [820, "medium"],
      [1200, "wide"],
    ] as const) {
      // oxlint-disable-next-line no-await-in-loop -- each resize settles before the next
      await view.rerender(box(width));
      // oxlint-disable-next-line no-await-in-loop -- see above
      await vi.waitFor(() => expect(app.getState().frameMode).toBe(mode));
      if (mode === "narrow") app.setNavSheet(true);
      // oxlint-disable-next-line no-await-in-loop -- see above
      await vi.waitFor(() => expect(query()).toBe("web"));
    }
  });

  it("keeps an editor open in a hidden sidebar's sheet when the window widens, then hides the sidebar again", async () => {
    localStorage.setItem("tauminus.sidebar", "0");
    try {
      const app = shell();
      app.workspace.newTab(HOME_TERMINAL);
      const box = (width: number) => (
        <div style={{ width, height: 700 }}>
          <Root shell={app} />
        </div>
      );
      const view = await render(box(1200));
      await vi.waitFor(() => expect(app.getState().frameMode).toBe("wide"));
      expect(dock()).toBeNull();

      await view.rerender(box(770));
      await vi.waitFor(() => expect(app.getState().frameMode).toBe("narrow"));
      app.setNavSheet(true);
      await userEvent.click(view.getByRole("button", { name: "Add host" }));
      await vi.waitFor(() => expect(name()).not.toBeNull());
      await userEvent.type(view.getByRole("textbox", { name: "Name" }), "db-prod");
      await userEvent.type(view.getByRole("textbox", { name: "Address" }), "10.0.0.5");
      const addr = view.getByRole("textbox", { name: "Address" }).element();

      await view.rerender(box(1200));
      await vi.waitFor(() => expect(app.getState().frameMode).toBe("wide"));
      // The user hid the sidebar, but the editor has nowhere else to show.
      await vi.waitFor(() => expect(dock()).not.toBeNull());
      expect(name()?.value).toBe("db-prod");
      expect(document.querySelector("dialog:modal")).not.toBeNull();
      expect(document.activeElement).toBe(addr);
      await userEvent.keyboard("0");
      expect(addr instanceof HTMLInputElement && addr.value).toBe("10.0.0.50");
      expect(name()?.value).toBe("db-prod");

      // Closing the editor returns the sidebar to the hidden state the user chose.
      await userEvent.keyboard("{Escape}");
      await vi.waitFor(() => expect(dock()).toBeNull());
      expect(localStorage.getItem("tauminus.sidebar")).toBe("0");
    } finally {
      localStorage.removeItem("tauminus.sidebar");
    }
  });
});
