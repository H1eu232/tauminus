// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it } from "vitest";

import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeLayout } from "@/ipc/fake-layout.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type { LayoutClient, SidebarSpec } from "@/ipc/layout.ts";

import { AppShell } from "./shell.ts";

const LEGACY = "tauminus.sidebar";
const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
  localStorage.removeItem(LEGACY);
});

function shell(layout: LayoutClient | undefined, storage: Storage = localStorage): AppShell {
  const made = new AppShell({
    sessions: fakeSessions,
    hosts: fakeHosts(),
    ...(layout ? { layout } : {}),
    vault: fakeVault(),
    userAgent: "test",
    storage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(made);
  return made;
}

/** A layout whose sidebar reads and saves wait until the test lets them go. */
function heldLayout() {
  const inner = fakeLayout();
  const waiting: (() => void)[] = [];
  const written: SidebarSpec[] = [];
  let reads: ((value: SidebarSpec | null) => void) | undefined;
  const client: LayoutClient = {
    ...inner,
    sidebar: () =>
      new Promise((resolve) => {
        reads = resolve;
      }),
    saveSidebar: (spec) =>
      new Promise((resolve) => {
        waiting.push(() => {
          written.push(spec);
          resolve();
        });
      }),
  };
  return {
    client,
    written,
    answer: (value: SidebarSpec | null) => reads?.(value),
    /** Lets the oldest waiting save finish. */
    release: async () => {
      waiting.shift()?.();
      await new Promise((r) => setTimeout(r, 0));
    },
    get pending() {
      return waiting.length;
    },
  };
}

describe("AppShell sidebar", () => {
  it("loads this device's sidebar from state.db, clamped", async () => {
    const layout = fakeLayout();
    await layout.saveSidebar({ form: "rail", width: 300 });
    const app = shell(layout);
    expect(app.getState().sidebar).toEqual({ form: "tree", width: 256 });
    await app.loadSidebar();
    expect(app.getState().sidebar).toEqual({ form: "rail", width: 300 });
  });

  it("clamps a corrupt saved width instead of hiding the sidebar", async () => {
    const corrupt: LayoutClient = {
      ...fakeLayout(),
      sidebar: async () => ({ form: "tree", width: 9000 }),
    };
    const app = shell(corrupt);
    await app.loadSidebar();
    expect(app.getState().sidebar).toEqual({ form: "tree", width: 420 });
    const unknown: LayoutClient = {
      ...fakeLayout(),
      // An older or edited store; the type allows no such form.
      sidebar: async () => JSON.parse('{"form":"hidden","width":10}'),
    };
    const other = shell(unknown);
    await other.loadSidebar();
    expect(other.getState().sidebar).toEqual({ form: "tree", width: 256 });
  });

  it("moves an older build's hidden sidebar into state.db once, as the rail", async () => {
    localStorage.setItem(LEGACY, "0");
    const layout = fakeLayout();
    const app = shell(layout);
    expect(app.getState().sidebar).toEqual({ form: "rail", width: 256 });
    await app.loadSidebar();
    await expect.poll(() => layout.sidebar()).toEqual({ form: "rail", width: 256 });
    // The old key is read, never written.
    app.setSidebarForm("tree");
    expect(localStorage.getItem(LEGACY)).toBe("0");
    // Once state.db holds a sidebar, the old key no longer counts.
    await expect.poll(() => layout.sidebar()).toEqual({ form: "tree", width: 256 });
    const again = shell(layout);
    await again.loadSidebar();
    expect(again.getState().sidebar.form).toBe("tree");
  });

  it("starts with the tree when an older build left the sidebar shown or nothing", async () => {
    localStorage.setItem(LEGACY, "1");
    const layout = fakeLayout();
    const app = shell(layout);
    await app.loadSidebar();
    expect(app.getState().sidebar).toEqual({ form: "tree", width: 256 });
    await expect.poll(() => layout.sidebar()).toEqual({ form: "tree", width: 256 });
  });

  it("keeps a change made while the sidebar loads", async () => {
    const held = heldLayout();
    const app = shell(held.client);
    const loading = app.loadSidebar();
    app.setSidebar({ form: "tree", width: 320 });
    held.answer({ form: "rail", width: 200 });
    await loading;
    expect(app.getState().sidebar).toEqual({ form: "tree", width: 320 });
  });

  it("says why when the sidebar cannot be read or saved, and keeps it showing", async () => {
    const layout = fakeLayout();
    layout.fail(true);
    const app = shell(layout);
    await app.loadSidebar();
    expect(app.hosts.getSnapshot().notice).toMatch(/^The sidebar layout could not be read: /u);
    expect(app.getState().sidebar).toEqual({ form: "tree", width: 256 });
    app.setSidebarForm("rail");
    expect(app.getState().sidebar.form).toBe("rail");
    await expect
      .poll(() => app.hosts.getSnapshot().notice)
      .toMatch(/^The sidebar layout could not be saved: /u);
  });

  it("clamps a width it sets, and writes saves one at a time, keeping only the latest waiting one", async () => {
    const held = heldLayout();
    const app = shell(held.client);
    app.setSidebar({ form: "tree", width: 9000 });
    expect(app.getState().sidebar).toEqual({ form: "tree", width: 420 });
    app.setSidebar({ form: "tree", width: 300 });
    app.setSidebar({ form: "rail", width: 300 });
    app.setSidebar({ form: "tree", width: 250 });
    // One save runs; the rest wait as one.
    expect(held.pending).toBe(1);
    await held.release();
    expect(held.pending).toBe(1);
    await held.release();
    expect(held.written).toEqual([
      { form: "tree", width: 420 },
      { form: "tree", width: 250 },
    ]);
    expect(held.pending).toBe(0);
    // The same layout again saves nothing.
    app.setSidebar({ form: "tree", width: 250 });
    expect(held.pending).toBe(0);
  });

  it("toggles between the tree and the rail, or the sheet of a narrow window", () => {
    const layout = fakeLayout();
    const app = shell(layout);
    app.setFrameMode("wide");
    app.toggleSidebar();
    expect(app.getState().sidebar.form).toBe("rail");
    app.toggleSidebar();
    expect(app.getState().sidebar.form).toBe("tree");
    app.setFrameMode("narrow");
    app.toggleSidebar();
    expect(app.getState().navSheet).toBe(true);
    expect(app.getState().sidebar.form).toBe("tree");
    app.toggleSidebar();
    expect(app.getState().navSheet).toBe(false);
    // showTree opens the sheet in a narrow window and docks the tree elsewhere.
    app.setSidebarForm("rail");
    app.showTree();
    expect(app.getState().navSheet).toBe(true);
    expect(app.getState().sidebar.form).toBe("rail");
    app.setFrameMode("medium");
    expect(app.getState().navSheet).toBe(false);
    app.showTree();
    expect(app.getState().sidebar.form).toBe("tree");
  });

  it("holds the tree for Add host until its editor closes, in the sheet of a narrow window", () => {
    const app = shell(fakeLayout());
    app.setFrameMode("wide");
    app.setSidebarForm("rail");
    app.addHost();
    expect(app.getState()).toMatchObject({ addingHost: true, navSheet: false });
    // The user's form is kept for when the editor closes.
    expect(app.getState().sidebar.form).toBe("rail");
    app.addHostDone();
    expect(app.getState().addingHost).toBe(false);
    app.setFrameMode("narrow");
    app.addHost();
    expect(app.getState()).toMatchObject({ addingHost: true, navSheet: true });
  });
});
