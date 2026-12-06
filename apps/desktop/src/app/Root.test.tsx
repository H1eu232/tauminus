// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { StrictMode } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { HOME_TERMINAL } from "@/features/workspace/workspace.ts";
import { setTheme, resetTheme } from "@/design/test-support.tsx";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeSnippets } from "@/ipc/fake-snippets.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeLayout } from "@/ipc/fake-layout.ts";
import type { SessionClient, TerminalSession } from "@/ipc/index.ts";
import type { LayoutClient } from "@/ipc/layout.ts";

import { Root } from "./Root.tsx";
import { AppShell } from "./shell.ts";

const bar = () => document.querySelector('footer[aria-label="Status bar"]')?.textContent;

/** The Name field of the open Add host dialog. */
const name = () => {
  const label = [...document.querySelectorAll('[role="dialog"] label')].find(
    (l) => l.textContent === "Name",
  );
  const control = label instanceof HTMLLabelElement ? label.control : null;
  return control instanceof HTMLInputElement ? control : null;
};
const modal = () => document.querySelector('[role="dialog"][aria-modal="true"]');
const dock = () => document.querySelector('aside[aria-label="Hosts"]');
const rail = () => document.querySelector('nav[aria-label="Hosts (collapsed)"]');
const openFlyout = () => document.querySelector("dialog.tm-flyout");
const query = () =>
  document.querySelector<HTMLInputElement>('input[aria-label="Search hosts"]')?.value;

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
  resetTheme();
});

function shell(
  sessions: SessionClient = fakeSessions,
  hosts = fakeHosts(),
  layout?: LayoutClient,
): AppShell {
  const made = new AppShell({
    sessions,
    hosts,
    ...(layout ? { layout } : {}),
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
    await expect
      .element(view.getByRole("banner").getByRole("button", { name: "Search commands" }))
      .toBeVisible();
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

  it("lists Open start screen, Settings and Quit in the app menu", async () => {
    const app = shell();
    app.workspace.newTab(HOME_TERMINAL);
    const view = await render(<Root shell={app} />);
    await userEvent.click(view.getByRole("button", { name: "tauminus" }));
    const menu = view.getByRole("menu", { name: "App menu" });
    const items = menu.getByRole("menuitem");
    await expect.element(items.nth(0)).toBeVisible();
    const text = (n: number) => items.nth(n).element().textContent;
    expect(text(0)).toContain("Open start screen");
    await expect.element(items.nth(0)).not.toHaveAttribute("aria-disabled");
    expect(text(1)).toContain("Settings");
    expect(text(2)).toContain("Quit");
    // Choosing it shows Start in place of the work area.
    await userEvent.click(items.nth(0));
    await expect.element(view.getByRole("main", { name: "Start" })).toBeVisible();
  });

  it("opens the palette from the header and lists the legacy dialogs under Host tools", async () => {
    const app = shell();
    app.workspace.newTab(HOME_TERMINAL);
    const view = await render(<Root shell={app} />);
    await userEvent.click(
      view.getByRole("banner").getByRole("button", { name: "Search commands" }),
    );
    await expect.element(view.getByRole("dialog", { name: "Command palette" })).toBeVisible();
    await expect.element(view.getByText("Host tools", { exact: true })).toBeVisible();
    await expect.element(view.getByRole("option", { name: /Open the vault/u })).toBeVisible();
    const sync = view.getByRole("option", { name: /Sync hosts and snippets/u });
    await expect.element(sync).toBeVisible();
    await expect.element(sync).toHaveAttribute("aria-disabled", "true");
    await expect
      .element(sync.getByText("Sync is not available in this window", { exact: true }))
      .toBeVisible();
    await view.getByRole("combobox", { name: "Search commands" }).fill("Sync hosts and snippets");
    await userEvent.keyboard("{Enter}");
    await expect
      .element(view.getByRole("status"))
      .toHaveTextContent("Sync is not available in this window");
  });

  it("gives the view over the pane the keyboard before a palette command, so Add host goes back to it", async () => {
    const app = shell();
    app.workspace.newTab(HOME_TERMINAL);
    // A view over the work area, as the editor is, that takes the pane's focus.
    const over = document.createElement("textarea");
    over.setAttribute("aria-label", "Edit notes.txt");
    document.body.append(over);
    const uncover = app.coverWorkArea(() => {
      over.focus();
      return true;
    });
    try {
      // The tree docked, as the editor's e2e has it: Add host opens over it.
      const view = await render(
        <div style={{ width: 900, height: 600 }}>
          <Root shell={app} />
        </div>,
      );
      await vi.waitFor(() => expect(dock()).not.toBeNull());
      await userEvent.click(
        view.getByRole("banner").getByRole("button", { name: "Search commands" }),
      );
      await view.getByRole("combobox", { name: "Search commands" }).fill("Add host");
      await userEvent.keyboard("{Enter}");
      const dialog = page.getByRole("dialog", { name: "Add host" });
      await expect.element(dialog).toBeVisible();
      await userEvent.keyboard("{Escape}");
      await expect.element(dialog).not.toBeInTheDocument();
      // Not the header's button that opened the palette.
      await expect.element(page.getByRole("textbox", { name: "Edit notes.txt" })).toHaveFocus();
    } finally {
      uncover();
      over.remove();
    }
  });

  it("opens the tree as a sheet over the rail of a narrow window from hosts.toggle, and saves no choice", async () => {
    const layout = fakeLayout();
    const app = shell(fakeSessions, fakeHosts(), layout);
    app.workspace.newTab(HOME_TERMINAL);
    await render(
      <div style={{ width: 500, height: 600 }}>
        <Root shell={app} />
      </div>,
    );
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("narrow"));
    expect(rail()).not.toBeNull();
    expect(app.commands.run("hosts.toggle")).toEqual({ status: "ran" });
    await vi.waitFor(() => expect(document.querySelector('[aria-label="Sidebar"]')).not.toBeNull());
    expect(app.getState().navSheet).toBe(true);
    // The rail stays docked beside the sheet.
    expect(rail()).not.toBeNull();
    app.commands.run("hosts.toggle");
    await vi.waitFor(() => expect(document.querySelector('[aria-label="Sidebar"]')).toBeNull());
    expect(rail()).not.toBeNull();
    // An import shows the list it adds to, in the sheet, and still saves nothing.
    app.commands.run("hosts.importCsv");
    await vi.waitFor(() => expect(document.querySelector('[aria-label="Sidebar"]')).not.toBeNull());
    expect(app.getState().sidebar).toEqual({ form: "tree", width: 232 });
    expect(layout.saves).toBe(0);
  });

  it("switches a docked sidebar between the tree and the rail from hosts.toggle, and saves the form", async () => {
    const layout = fakeLayout();
    const app = shell(fakeSessions, fakeHosts(), layout);
    app.workspace.newTab(HOME_TERMINAL);
    await render(
      <div style={{ width: 900, height: 600 }}>
        <Root shell={app} />
      </div>,
    );
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("medium"));
    expect(dock()).not.toBeNull();
    expect(rail()).toBeNull();
    app.commands.run("hosts.toggle");
    await vi.waitFor(() => expect(dock()).toBeNull());
    // The sidebar never disappears: the rail takes the tree's place.
    expect(rail()).not.toBeNull();
    expect(document.querySelector('[aria-label="Sidebar"]')).toBeNull();
    await vi.waitFor(async () =>
      expect(await layout.sidebar()).toEqual({ form: "rail", width: 232 }),
    );
    app.commands.run("hosts.importCsv");
    await vi.waitFor(() => expect(dock()).not.toBeNull());
    expect(rail()).toBeNull();
    expect(app.getState().navSheet).toBe(false);
    await vi.waitFor(async () =>
      expect(await layout.sidebar()).toEqual({ form: "tree", width: 232 }),
    );
  });

  it("resets the layout from the sidebar's More menu, names what it reset in a toast, and keeps the tabs", async () => {
    setTheme("light");
    const layout = fakeLayout();
    const app = shell(fakeSessions, fakeHosts(), layout);
    app.workspace.newTab(HOME_TERMINAL);
    app.workspace.newTab(HOME_TERMINAL);
    app.setSidebar({ form: "tree", width: 380 });
    app.setInspectorWidth(420);
    const view = await render(
      <div style={{ width: 1400, height: 700 }}>
        <Root shell={app} />
      </div>,
    );
    await userEvent.click(view.getByRole("button", { name: "More sidebar actions" }));
    // The menu opens over the window, outside the rendered root.
    const reset = page.getByRole("menuitem", { name: "Reset layout" });
    await expect.element(reset).toHaveAccessibleDescription("sizes only");
    await userEvent.click(reset);
    await expect
      .element(view.getByRole("status").filter({ hasText: "Layout reset" }))
      .toHaveTextContent(
        "Layout reset: the sidebar, the Inspector and every split are back to their default sizes. Your tabs stay open.",
      );
    expect(app.getState().sidebar).toEqual({ form: "tree", width: 232 });
    expect(app.getState().inspectorWidth).toBe(248);
    expect(app.workspace.getSnapshot().tabs).toHaveLength(2);
    await vi.waitFor(async () =>
      expect(await layout.sidebar()).toEqual({ form: "tree", width: 232 }),
    );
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
    await userEvent.type(view.getByRole("textbox", { name: "Name", exact: true }), "db-prod");
    await userEvent.type(view.getByRole("textbox", { name: "Host name or IP" }), "10.0.0.5");
    const addr = view.getByRole("textbox", { name: "Host name or IP" }).element();

    await view.rerender(box(740));
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("narrow"));
    // Add host is over the whole window: it stays modal and filled as the tree goes.
    expect(name()?.value).toBe("db-prod");
    expect(modal()).not.toBeNull();

    await view.rerender(box(1200));
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("wide"));
    expect(name()?.value).toBe("db-prod");
    expect(modal()).not.toBeNull();
    // The caret is still in the host name: more keys land there, and Name is untouched.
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

  it("keeps a rail flyout open and inside the window as the window turns narrow and back", async () => {
    const app = shell();
    app.setSidebar({ form: "rail", width: 256 });
    app.workspace.newTab(HOME_TERMINAL);
    const box = (width: number) => (
      <div style={{ width, height: 700 }}>
        <Root shell={app} />
      </div>
    );
    const view = await render(box(1200));
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("wide"));
    const local = view
      .getByRole("navigation", { name: "Hosts (collapsed)" })
      .getByRole("button", { name: "This computer, local" });
    await userEvent.click(local);
    const flyout = view.getByRole("dialog", { name: "This computer projects and tabs" });
    await expect.element(flyout).toBeVisible();
    const inside = async () => {
      const el = flyout.element();
      await Promise.all(el.getAnimations().map((a) => a.finished));
      const at = el.getBoundingClientRect();
      expect(at.left).toBeGreaterThanOrEqual(8);
      expect(at.right).toBeLessThanOrEqual(window.innerWidth - 8 + 0.5);
    };
    for (const [width, mode] of [
      [740, "narrow"],
      [1200, "wide"],
    ] as const) {
      // oxlint-disable-next-line no-await-in-loop -- each resize settles before the next
      await view.rerender(box(width));
      // oxlint-disable-next-line no-await-in-loop -- see above
      await vi.waitFor(() => expect(app.getState().frameMode).toBe(mode));
      // oxlint-disable-next-line no-await-in-loop -- see above
      await expect.element(flyout).toBeVisible();
      // oxlint-disable-next-line no-await-in-loop -- see above
      await inside();
      expect(local.element().getAttribute("aria-expanded")).toBe("true");
    }
    await userEvent.keyboard("{Escape}");
    await vi.waitFor(() => expect(document.activeElement).toBe(local.element()));
  });

  it("gives the tree's search the keyboard when Pin on a flyout is pressed by key", async () => {
    const app = shell();
    app.setSidebar({ form: "rail", width: 256 });
    app.workspace.newTab(HOME_TERMINAL);
    const view = await render(
      <div style={{ width: 1200, height: 700 }}>
        <Root shell={app} />
      </div>,
    );
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("wide"));
    await userEvent.click(
      view
        .getByRole("navigation", { name: "Hosts (collapsed)" })
        .getByRole("button", { name: "This computer, local" }),
    );
    const flyout = view.getByRole("dialog", { name: "This computer projects and tabs" });
    const pin = flyout.getByRole("button", { name: "Pin sidebar open" });
    pin.element().focus();
    await userEvent.keyboard("{Enter}");
    await vi.waitFor(() => expect(dock()).not.toBeNull());
    expect(rail()).toBeNull();
    await vi.waitFor(() =>
      expect(document.activeElement?.getAttribute("aria-label")).toBe("Search hosts"),
    );
  });

  it("runs hosts.toggle from a key pressed inside a flyout, and the flyout gives way", async () => {
    const app = shell();
    app.setSidebar({ form: "rail", width: 256 });
    app.workspace.newTab(HOME_TERMINAL);
    const box = (width: number) => (
      <div style={{ width, height: 700 }}>
        <Root shell={app} />
      </div>
    );
    const view = await render(box(1200));
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("wide"));
    const local = () =>
      view
        .getByRole("navigation", { name: "Hosts (collapsed)" })
        .getByRole("button", { name: "This computer, local" });
    await userEvent.click(local());
    await vi.waitFor(() => expect(openFlyout()?.contains(document.activeElement)).toBe(true));
    await userEvent.keyboard("{Control>}{Shift>}H{/Shift}{/Control}");
    // The docked sidebar turns into the tree; the rail and its flyout go.
    await vi.waitFor(() => expect(dock()).not.toBeNull());
    expect(openFlyout()).toBeNull();
    expect(app.getState().sidebar.form).toBe("tree");

    // In a narrow window the toggle opens the tree's sheet in the flyout's place.
    app.setSidebar({ form: "rail", width: 256 });
    await view.rerender(box(700));
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("narrow"));
    await userEvent.click(local());
    await vi.waitFor(() => expect(openFlyout()?.contains(document.activeElement)).toBe(true));
    await userEvent.keyboard("{Control>}{Shift>}H{/Shift}{/Control}");
    await vi.waitFor(() => expect(app.getState().navSheet).toBe(true));
    await vi.waitFor(() => expect(openFlyout()).toBeNull());
  });

  it("closes the sheet when the window widens past narrow, and the rail's form holds", async () => {
    const app = shell();
    app.setSidebar({ form: "rail", width: 256 });
    app.workspace.newTab(HOME_TERMINAL);
    const box = (width: number) => (
      <div style={{ width, height: 700 }}>
        <Root shell={app} />
      </div>
    );
    const view = await render(box(500));
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("narrow"));
    app.commands.run("hosts.toggle");
    await vi.waitFor(() => expect(document.querySelector('[aria-label="Sidebar"]')).not.toBeNull());
    await view.rerender(box(1200));
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("wide"));
    await vi.waitFor(() => expect(document.querySelector('[aria-label="Sidebar"]')).toBeNull());
    expect(app.getState().navSheet).toBe(false);
    expect(rail()).not.toBeNull();
    expect(dock()).toBeNull();
  });

  it("keeps an editor opened from the rail of a narrow window when the window widens, then shows the rail again", async () => {
    const app = shell();
    app.setSidebar({ form: "rail", width: 256 });
    app.workspace.newTab(HOME_TERMINAL);
    const box = (width: number) => (
      <div style={{ width, height: 700 }}>
        <Root shell={app} />
      </div>
    );
    const view = await render(box(1200));
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("wide"));
    expect(dock()).toBeNull();
    expect(rail()).not.toBeNull();

    await view.rerender(box(740));
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("narrow"));
    // Add host on the rail opens the tree's sheet and its editor.
    await userEvent.click(
      view.getByRole("navigation", { name: "Hosts (collapsed)" }).getByRole("button", {
        name: "Add host",
      }),
    );
    await vi.waitFor(() => expect(name()).not.toBeNull());
    expect(document.querySelector('[aria-label="Sidebar"]')).not.toBeNull();
    await userEvent.type(view.getByRole("textbox", { name: "Name", exact: true }), "db-prod");
    await userEvent.type(view.getByRole("textbox", { name: "Host name or IP" }), "10.0.0.5");
    const addr = view.getByRole("textbox", { name: "Host name or IP" }).element();

    await view.rerender(box(1200));
    await vi.waitFor(() => expect(app.getState().frameMode).toBe("wide"));
    // The user chose the rail, but the editor has nowhere else to show.
    await vi.waitFor(() => expect(dock()).not.toBeNull());
    expect(name()?.value).toBe("db-prod");
    expect(modal()).not.toBeNull();
    expect(document.activeElement).toBe(addr);
    await userEvent.keyboard("0");
    expect(addr instanceof HTMLInputElement && addr.value).toBe("10.0.0.50");
    expect(name()?.value).toBe("db-prod");

    // Closing the editor returns the sidebar to the rail the user chose. What
    // was typed is asked about first.
    await userEvent.keyboard("{Escape}");
    await userEvent.click(view.getByRole("button", { name: "Discard" }));
    await vi.waitFor(() => expect(dock()).toBeNull());
    expect(rail()).not.toBeNull();
    expect(app.getState().sidebar.form).toBe("rail");
  });
});
