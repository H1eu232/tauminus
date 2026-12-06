// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The discovered sessions in the host tree (spec 6.3, 6.4, issue #141): a
// session a project takes is a proposed row under it, the others wait in the
// host's Unassigned list with their reason, and Attach opens either by the
// session's verified key. The shell, the tree, the runtime tabs and the
// inventory store are the real ones; the host, its sessions and the scans are
// fakes.

import "@/app/styles.css";

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { Root } from "@/app/Root.tsx";
import { AppShell } from "@/app/shell.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { FakeSessionMappings } from "@/ipc/fake-inventory.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeRuntimeClient, fakeRuntimeControls } from "@/ipc/fake-runtime.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import type {
  HostView,
  SessionInventoryClient,
  SessionInventoryView,
  SessionKeyView,
} from "@/ipc/index.ts";

type Listed = SessionInventoryView["sessions"][number];

const OUTSIDE = "Window 0 is outside every project";
const SPAN = "Windows span 2 projects";

/** A host whose scans answer what the test last set; every scan is counted. */
class ScriptedInventory implements SessionInventoryClient {
  readonly mappings = new FakeSessionMappings();
  async setMapping(host: string, key: SessionKeyView, project: string | null): Promise<void> {
    this.mappings.set(host, key, project);
  }
  scans = 0;
  sessions: Listed[] = [];
  spaces: SessionInventoryView["spaces"] = [];
  failure: string | null = null;
  #view(): SessionInventoryView {
    return {
      scanning: false,
      scannedMs: 1,
      runtimes: [{ kind: "tmux", state: "running", version: "3.4", reason: null }],
      sessions: this.sessions,
      skipped: 0,
      unassigned: null,
      new: 0,
      spaces: this.spaces,
      failure: this.failure === null ? null : { message: this.failure, atMs: 2 },
    };
  }
  get(host: string): Promise<SessionInventoryView> {
    return Promise.resolve(this.mappings.place(host, this.#view()));
  }
  scan(host: string): Promise<SessionInventoryView> {
    this.scans += 1;
    return this.get(host);
  }
}

const shells: AppShell[] = [];
beforeEach(() => fakeRuntimeControls.reset());
afterEach(async () => {
  // An attach the fake host is still answering would log into the next test:
  // let every one finish before the shell goes.
  await new Promise((resolve) => setTimeout(resolve, 60));
  for (const made of shells.splice(0)) made.dispose();
});

/** The fake host's own session, as the inventory lists it for `placement`. */
function listed(hostId: string, id: string, placement: Listed["placement"]): Listed {
  const found = fakeRuntimeControls.sessions(hostId).find((s) => s.id === id);
  if (!found) throw new Error(`no session ${id}`);
  return {
    runtime: "tmux",
    instance: fakeRuntimeControls.instance(hostId),
    id,
    witness: found.witness,
    name: found.name,
    attached: 0,
    space: null,
    metadataUnavailable: false,
    windows: found.windows.map((w) => ({
      index: w.index,
      id: w.index,
      name: w.name,
      panes: w.panes,
      startDir: null,
      currentDir: null,
    })),
    paneDirectories: [],
    placement,
  };
}

/** Host dev with the project ops; the fake host holds sessions build, logs and ops. */
async function setup() {
  const hosts = fakeHosts();
  await hosts.saveHost({ label: "dev", address: "dev.test", tags: [] });
  const [dev] = await hosts.list().then((list) => list.hosts);
  if (!dev) throw new Error("no host");
  const projects = fakeProjects({
    home: "/home/me",
    folders: [
      { host: null, path: "/home/me" },
      { host: dev.id, path: "/srv/ops" },
      { host: dev.id, path: "/srv/ops " },
      { host: dev.id, path: "/srv/work" },
      { host: "foreign", path: "/srv/ops" },
      { host: dev.id, path: "/srv/train" },
    ],
    hosts: () => [dev.id, "foreign"],
  });
  const { added: ops } = await projects.add({ host: dev.id, path: "/srv/ops", name: "ops" });
  await projects.add({ host: "foreign", path: "/srv/ops", name: "Foreign project" });
  const inventory = new ScriptedInventory();
  const app = new AppShell({
    sessions: fakeSessions,
    runtime: fakeRuntimeClient,
    projects,
    hosts,
    vault: fakeVault(),
    inventory,
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(app);
  await app.hosts.load();
  await app.restoreWorkspace(fakeWorkspace());
  await Promise.all([app.projects.load(), app.tree.load()]);
  const host = app.hosts.getSnapshot().view.hosts.find((h) => h.id === dev.id);
  if (!host) throw new Error("host not listed");
  inventory.sessions = [
    listed(dev.id, "$2", { kind: "project", projectId: ops.id, confirmed: false }),
    listed(dev.id, "$1", { kind: "unassigned", reason: OUTSIDE }),
    listed(dev.id, "$0", { kind: "unassigned", reason: SPAN }),
  ];
  return { app, inventory, host, ops };
}

async function show(app: AppShell, host: HostView) {
  const screen = await render(
    <div style={{ width: 1200, height: 700 }}>
      <Root shell={app} />
    </div>,
  );
  await app.inventory?.scan(host.id);
  return screen;
}

const reasons = () =>
  page
    .getByTestId("session-reason")
    .elements()
    .map((el) => el.textContent);

/** Gives a row the keyboard focus, as a Tab into the tree would. */
function focus(row: { element(): Element }): void {
  const el = row.element();
  if (el instanceof HTMLElement) el.focus();
}
/** Sessions the host does not have, listed with `placement`, for what a page holds. */
function fillers(
  hostId: string,
  count: number,
  placement: Listed["placement"],
  from = 0,
): Listed[] {
  const base = listed(hostId, "$2", placement);
  return Array.from({ length: count }, (_, i) => ({
    ...base,
    id: `$f${from + i}`,
    name: `filler ${from + i}`,
  }));
}
const rowNames = (prefix: string) =>
  page
    .getByRole("treeitem")
    .elements()
    .map((el) => el.getAttribute("aria-label") ?? "")
    .filter((label) => label.startsWith(prefix));
const proposedRows = () => rowNames("tmux session").filter((l) => l.includes(", proposed for"));
const waitingRows = () => rowNames("tmux session").filter((l) => l.includes(", waiting: "));
const entry = (name: string) => page.getByRole("menuitem", { name });
const item = (name: string | RegExp) => page.getByRole("treeitem", { name });
const attach = (name: string) => page.getByRole("button", { name: `Attach tmux session ${name}` });
const tabs = (app: AppShell) => app.workspace.getSnapshot().tabs;
const herdrCommands = () => fakeRuntimeControls.commands().filter((c) => c.startsWith("herdr"));
const herdrAttach = (name: string) =>
  page.getByRole("button", { name: `Attach herdr session ${name}` });
const labels = () =>
  page
    .getByRole("treeitem")
    .elements()
    .map((el) => el.getAttribute("aria-label"));

describe("a session a project takes", () => {
  it("shows under its project as proposed and becomes a tab on Attach", async () => {
    const { app, host, ops } = await setup();
    await show(app, host);
    // Under the project's tabs, once the project is open.
    await expect.element(item(/tmux session ops/u)).not.toBeInTheDocument();
    await page.getByRole("button", { name: "Show tabs in ops" }).click();
    const row = item("tmux session ops, 6 windows, proposed for ops");
    await expect.element(row).toBeInTheDocument();
    await expect.element(row).toHaveAttribute("aria-level", "3");
    const before = tabs(app).length;
    await attach("ops").click();
    // A tab of the session, in the project, and no second client for it.
    await expect.poll(() => tabs(app).length).toBe(before + 1);
    const tab = app.workspace.activeTab;
    expect(tab).toMatchObject({ host: host.id, project: ops.id });
    await expect.element(item(/tmux session ops/u)).not.toBeInTheDocument();
    await expect
      .poll(() => fakeRuntimeControls.commands().filter((c) => c.startsWith("attach")))
      .toEqual(["attach $2"]);
  });

  it("opens one tab however often it is attached", async () => {
    const { app, host } = await setup();
    await show(app, host);
    await page.getByRole("button", { name: "Show tabs in ops" }).click();
    const before = tabs(app).length;
    const button = attach("ops");
    await button.click();
    // The row left with the open key: nothing is left to attach a second time.
    await expect.element(button).not.toBeInTheDocument();
    await expect.poll(() => tabs(app).length).toBe(before + 1);
    // The tab's key selects when it is attached again from elsewhere.
    app.attachRuntimeSession(
      host.id,
      { instance: fakeRuntimeControls.instance(host.id), runtimeId: "$2" },
      fakeRuntimeControls.sessions(host.id).find((s) => s.id === "$2")?.witness ?? 0,
    );
    expect(tabs(app).length).toBe(before + 1);
  });
});

describe("the Unassigned list", () => {
  it("shows each waiting session with its reason", async () => {
    const { app, host } = await setup();
    await show(app, host);
    await expect.element(item("Unassigned, 2 sessions")).toBeInTheDocument();
    // Each reason is on its row, as text.
    await expect.poll(reasons).toEqual([OUTSIDE, SPAN]);
    const row = item(`tmux session logs, 1 window, waiting: ${OUTSIDE}`);
    await expect.element(row).toHaveAttribute("aria-level", "3");
    // The reason is also its description.
    await expect.element(row).toHaveAccessibleDescription(OUTSIDE);
  });

  it("is hidden when nothing waits, and is never a project", async () => {
    const { app, host, inventory } = await setup();
    inventory.sessions = inventory.sessions.slice(0, 1);
    await show(app, host);
    await expect.element(item(/^Unassigned/u)).not.toBeInTheDocument();
    inventory.sessions = [listed(host.id, "$1", { kind: "unassigned", reason: OUTSIDE })];
    await app.inventory?.scan(host.id);
    const group = item("Unassigned, 1 session");
    await expect.element(group).toBeInTheDocument();
    // A click, Enter and Space select nothing: it is not a project, and it opens no tab.
    const tabsBefore = tabs(app).length;
    await group.click();
    expect(app.getState().pickedProject).toBeUndefined();
    await expect.element(group).not.toHaveAttribute("aria-selected", "true");
    focus(group);
    await userEvent.keyboard("{Enter}");
    await userEvent.keyboard(" ");
    expect(app.getState().pickedProject).toBeUndefined();
    expect(tabs(app)).toHaveLength(tabsBefore);
    // No project of the list carries its name.
    expect(app.projects.getSnapshot().projects.map((p) => p.name)).not.toContain("Unassigned");
  });

  it("attaches a waiting session in the host's own tabs and stores no mapping", async () => {
    const { app, host, inventory } = await setup();
    await show(app, host);
    const projectsBefore = app.projects.getSnapshot().projects.map((p) => p.id);
    const before = tabs(app).length;
    await attach("logs").click();
    await expect.poll(() => tabs(app).length).toBe(before + 1);
    const tab = app.workspace.activeTab;
    if (!tab) throw new Error("no tab");
    // It lists under the host with no project there (the host's place row).
    expect(app.tabPlace(tab)).toMatchObject({ host: host.id, project: null });
    // Nothing about it was stored: the projects are as they were, and the only
    // calls were the scan and the attach.
    expect(app.projects.getSnapshot().projects.map((p) => p.id)).toEqual(projectsBefore);
    expect(inventory.scans).toBe(1);
    expect(
      fakeRuntimeControls.commands().filter((c) => !c.startsWith("attach")),
    ).not.toContainEqual(expect.stringMatching(/assign|map|store/u));
    // The session left the rows: its tab is its place now.
    await expect.element(item(/tmux session logs/u)).not.toBeInTheDocument();
    await expect.element(item("Unassigned, 1 session")).toBeInTheDocument();
  });

  it("shows the group, its reason and a working Attach when 300 sessions match a project", async () => {
    const { app, host, inventory, ops } = await setup();
    // 300 sessions a project takes come first; the one that waits is the 301st.
    inventory.sessions = [
      ...fillers(host.id, 300, { kind: "project", projectId: ops.id, confirmed: false }),
      listed(host.id, "$1", { kind: "unassigned", reason: OUTSIDE }),
    ];
    await show(app, host);
    // The group is there with its true count, and its row has the reason.
    await expect.element(item("Unassigned, 1 session")).toBeInTheDocument();
    const row = item(`tmux session logs, 1 window, waiting: ${OUTSIDE}`);
    await expect.element(row).toBeInTheDocument();
    await expect.poll(reasons).toEqual([OUTSIDE]);
    // The proposed rows are paged: the first 256 show, the rest are one row away.
    await page.getByRole("button", { name: "Show tabs in ops" }).click();
    expect(proposedRows()).toHaveLength(256);
    await item("Show 44 more proposed sessions").click();
    await expect.poll(() => proposedRows().length).toBe(300);
    await expect.element(item(/^Show \d+ more/u)).not.toBeInTheDocument();
    // Attach on the waiting row works.
    const before = tabs(app).length;
    await attach("logs").click();
    await expect.poll(() => tabs(app).length).toBe(before + 1);
    await expect
      .poll(() => fakeRuntimeControls.commands().filter((c) => c.startsWith("attach")))
      .toEqual(["attach $1"]);
  });

  it("shows more than a page of waiting sessions a page at a time and attaches one beyond the first", async () => {
    const { app, host, inventory } = await setup();
    inventory.sessions = [
      ...fillers(host.id, 300, { kind: "unassigned", reason: SPAN }),
      listed(host.id, "$1", { kind: "unassigned", reason: OUTSIDE }),
    ];
    await show(app, host);
    // The count is the true one, the first page shows and logs is on the next.
    await expect.element(item("Unassigned, 301 sessions")).toBeInTheDocument();
    expect(waitingRows()).toHaveLength(256);
    await expect.element(item(/tmux session logs/u)).not.toBeInTheDocument();
    const more = item("Show 45 more unassigned sessions");
    await expect.element(more).toHaveAttribute("aria-level", "3");
    // It is the last child of the group, and Enter on it shows the next page.
    focus(more);
    await userEvent.keyboard("{Enter}");
    await expect.poll(() => waitingRows().length).toBe(301);
    await expect.element(more).not.toBeInTheDocument();
    const before = tabs(app).length;
    await attach("logs").click();
    await expect.poll(() => tabs(app).length).toBe(before + 1);
    await expect
      .poll(() => fakeRuntimeControls.commands().filter((c) => c.startsWith("attach")))
      .toEqual(["attach $1"]);
  });

  it("shows the next page of waiting sessions on a click, and pages each list apart", async () => {
    const { app, host, inventory, ops } = await setup();
    inventory.sessions = [
      ...fillers(host.id, 260, { kind: "project", projectId: ops.id, confirmed: false }),
      ...fillers(host.id, 260, { kind: "unassigned", reason: SPAN }, 1000),
    ];
    await show(app, host);
    await expect.element(item("Show 4 more proposed sessions")).toBeInTheDocument();
    await expect.element(item("Show 4 more unassigned sessions")).toBeInTheDocument();
    // The second list's page does not move the first.
    await item("Show 4 more unassigned sessions").click();
    await expect.poll(() => waitingRows().length).toBe(260);
    await expect.element(item("Show 4 more proposed sessions")).toBeInTheDocument();
  });
});

describe("a session row", () => {
  it("is a tree item with its own menu: Attach, Assign, Session info and End session", async () => {
    const { app, host } = await setup();
    await show(app, host);
    const row = item(`tmux session logs, 1 window, waiting: ${OUTSIDE}`);
    await row.click({ button: "right" });
    const menu = page.getByRole("menu", { name: /Actions for/u });
    await expect.element(menu).toBeInTheDocument();
    await expect.element(entry("Attach")).toBeEnabled();
    await expect.element(entry("Assign…")).not.toHaveAttribute("aria-disabled", "true");
    await expect.element(entry("Session info")).not.toHaveAttribute("aria-disabled", "true");
    await expect.element(entry("End session")).toHaveAttribute("aria-disabled", "true");
    await expect
      .element(entry("End session"))
      .toHaveAccessibleDescription("Ending a discovered session is unavailable");
    // The menu's Attach does what the row's button does.
    const before = tabs(app).length;
    await entry("Attach").click();
    await expect.poll(() => tabs(app).length).toBe(before + 1);
  });

  it("attaches with Enter and opens its menu from the keyboard", async () => {
    const { app, host } = await setup();
    await show(app, host);
    const row = item(`tmux session logs, 1 window, waiting: ${OUTSIDE}`);
    focus(row);
    await userEvent.keyboard("{ContextMenu}");
    await expect.element(page.getByRole("menu", { name: /Actions for/u })).toBeInTheDocument();
    await userEvent.keyboard("{Escape}");
    const before = tabs(app).length;
    focus(row);
    await userEvent.keyboard("{Enter}");
    await expect.poll(() => tabs(app).length).toBe(before + 1);
  });

  it("keeps the focus where it is when a rescan lists the same sessions again", async () => {
    const { app, host } = await setup();
    await show(app, host);
    const row = item(`tmux session logs, 1 window, waiting: ${OUTSIDE}`);
    focus(row);
    await app.inventory?.scan(host.id);
    await app.inventory?.scan(host.id);
    expect(document.activeElement?.getAttribute("data-key")).toContain("%241");
  });
});

async function openAssignment(currentDir = "/srv/other") {
  const { app, host, inventory, ops } = await setup();
  const session = inventory.sessions.find((s) => s.id === "$0")!;
  session.windows = [
    { index: 2, id: 2, name: "editor", panes: 1, startDir: "/srv/work", currentDir: null },
    { index: 9, id: 9, name: "build", panes: 2, startDir: null, currentDir },
  ];
  const writes = vi.spyOn(inventory, "setMapping");
  await show(app, host);
  const row = item(/tmux session build,.*waiting/u);
  const opener = row.getByRole("button", { name: "Assign", exact: true });
  await opener.click();
  const dialog = page.getByRole("dialog", { name: "Assign session" });
  const picker = dialog.getByRole("button", { name: "Project", exact: true });
  return { app, host, ops, dialog, picker, opener, writes, inventory };
}

describe("Assign session", () => {
  it("lists every window and its directories, restricts projects to this host, and Cancel writes nothing", async () => {
    const { app, dialog, picker, opener, writes } = await openAssignment();
    const rows = dialog
      .getByRole("row")
      .elements()
      .map((row) => [...row.children].map((c) => c.textContent));
    expect(rows).toEqual([
      ["Window", "Start directory", "Current directory"],
      ["2 · editor", "/srv/work", "unknown"],
      ["9 · build", "unknown", "/srv/other"],
    ]);
    const before = app.projects.getSnapshot().projects;
    await picker.click();
    expect(
      page
        .getByRole("option")
        .elements()
        .map((o) => o.textContent),
    ).toEqual([
      "ops (/srv/ops)",
      "Create project from /srv/work",
      "Create project from /srv/other",
    ]);
    await page.getByRole("option", { name: "Create project from /srv/work" }).click();
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect.element(dialog).not.toBeInTheDocument();
    await expect.element(opener).toHaveFocus();
    expect(writes).not.toHaveBeenCalled();
    expect(app.projects.getSnapshot().projects).toEqual(before);
  });

  it("offers a listed POSIX folder that differs from an existing project by a trailing space", async () => {
    const { app, picker, dialog } = await openAssignment("/srv/ops ");
    await picker.click();
    await page.getByRole("option", { name: /Create project from \/srv\/ops/u }).click();
    await dialog.getByRole("button", { name: "Assign", exact: true }).click();
    await expect.element(dialog).not.toBeInTheDocument();
    expect(
      app.projects.getSnapshot().projects.find((p) => p.path === "/srv/ops ")?.origin.kind,
    ).toBe("assignSession");
  });

  it("confirms a same-host project and restores automatic placement from Session info", async () => {
    const { host, ops, dialog, picker, writes } = await openAssignment();
    await picker.click();
    await page.getByRole("option", { name: "ops (/srv/ops)" }).click();
    await dialog.getByRole("button", { name: "Assign", exact: true }).click();
    const key = { instance: fakeRuntimeControls.instance(host.id), runtimeId: "$0" };
    await expect.poll(() => writes.mock.calls).toEqual([[host.id, key, ops.id]]);
    await page.getByRole("button", { name: "Show tabs in ops" }).click();
    await item(/tmux session build,.*assigned to ops/u).click({ button: "right" });
    await entry("Session info").click();
    const info = page.getByRole("dialog", { name: "Session info" });
    await info.getByRole("button", { name: "Remove mapping" }).click();
    await expect.element(info.getByText("Unassigned", { exact: true })).toBeInTheDocument();
    await info.getByRole("button", { name: "Close" }).click();
    await expect.element(item(/tmux session build,.*waiting/u)).toBeInTheDocument();
    expect(writes.mock.calls).toEqual([
      [host.id, key, ops.id],
      [host.id, key, null],
    ]);
  });

  it("removes the mapping from an attached tab's Session info without closing the tab", async () => {
    const { app, host, ops, dialog, picker, writes } = await openAssignment();
    await picker.click();
    await page.getByRole("option", { name: "ops (/srv/ops)" }).click();
    await dialog.getByRole("button", { name: "Assign", exact: true }).click();
    await expect.element(dialog).not.toBeInTheDocument();
    app.setPaletteOpen(true);
    const palette = page.getByRole("dialog", { name: "Command palette" });
    await palette.getByRole("combobox").fill("Attach tmux session build");
    await palette.getByRole("option", { name: /Attach tmux session build/u }).click();
    expect(app.workspace.activeTab?.project).toBe(ops.id);
    const tab = app.workspace.activeTab;
    if (!tab) throw new Error("the attached session has no tab");
    app.showSessionInfo(tab.id);
    const info = page.getByRole("dialog", { name: "build", exact: true });
    await info.getByRole("button", { name: "Remove mapping" }).click();
    await expect
      .element(info.getByRole("button", { name: "Remove mapping" }))
      .not.toBeInTheDocument();
    expect(writes).toHaveBeenLastCalledWith(
      host.id,
      { instance: fakeRuntimeControls.instance(host.id), runtimeId: "$0" },
      null,
    );
    expect(app.workspace.activeTab?.id).toBe(tab.id);
  });

  it("attaches on the host when a confirmed project disappears while the palette is open", async () => {
    const { app, host, ops, inventory, dialog, picker } = await openAssignment();
    await picker.click();
    await page.getByRole("option", { name: "ops (/srv/ops)" }).click();
    await dialog.getByRole("button", { name: "Assign", exact: true }).click();
    await expect.element(dialog).not.toBeInTheDocument();
    app.setPaletteOpen(true);
    const palette = page.getByRole("dialog", { name: "Command palette" });
    await palette.getByRole("combobox").fill("Attach tmux session build");
    const command = palette.getByRole("option", { name: /Attach tmux session build/u });
    await expect.element(command).toBeVisible();
    await app.projects.remove(ops.id);
    const listedBuild = () =>
      app.inventory?.state(host.id).view?.sessions.find((s) => s.id === "$0");
    expect(listedBuild()?.placement).toEqual({
      kind: "project",
      projectId: ops.id,
      confirmed: true,
    });
    await command.click();
    const tab = app.workspace.activeTab!;
    expect(app.tabPlace(tab)).toMatchObject({ host: host.id, project: null });
    const key = { instance: fakeRuntimeControls.instance(host.id), runtimeId: "$0" };
    // The real placement source ignores mappings whose project has been deleted.
    inventory.mappings.set(host.id, key, null);
    await app.inventory!.scan(host.id);
    expect(listedBuild()?.placement.kind).toBe("unassigned");
    expect(app.workspace.activeTab?.id).toBe(tab.id);
    expect(app.tabPlace(tab)).toMatchObject({ host: host.id, project: null });
  });

  it("removes a mapping from Session info when the attached tab lives in Home", async () => {
    const { app, host, inventory, ops } = await setup();
    await show(app, host);
    const session = inventory.sessions.find((s) => s.id === "$0")!;
    const key = { instance: session.instance, runtimeId: session.id };
    app.attachRuntimeSession(host.id, key, session.witness ?? 0);
    const tab = app.workspace.activeTab!;
    expect(tab.host).toBeNull();
    await app.inventory!.setMapping(host.id, key, ops.id);
    app.showSessionInfo(tab.id);
    const info = page.getByRole("dialog", { name: "build", exact: true });
    await info.getByRole("button", { name: "Remove mapping" }).click();
    await expect
      .element(info.getByRole("button", { name: "Remove mapping" }))
      .not.toBeInTheDocument();
    expect(app.workspace.activeTab?.id).toBe(tab.id);
  });

  it("keeps the draft on Escape and discards it only on confirmation", async () => {
    const { dialog, picker, opener, writes } = await openAssignment();
    await picker.click();
    await page.getByRole("option", { name: "ops (/srv/ops)" }).click();
    await userEvent.keyboard("{Escape}");
    await expect.element(dialog.getByRole("button", { name: "Keep editing" })).toHaveFocus();
    await dialog.getByRole("button", { name: "Discard" }).click();
    await expect.element(opener).toHaveFocus();
    expect(writes).not.toHaveBeenCalled();
  });

  it("retries a failed assignment without creating a second project", async () => {
    const { app, dialog, picker, writes } = await openAssignment();
    writes.mockRejectedValueOnce(new Error("disk full"));
    await picker.click();
    await page.getByRole("option", { name: "Create project from /srv/work" }).click();
    const assign = dialog.getByRole("button", { name: "Assign", exact: true });
    await assign.click();
    await expect.element(dialog.getByRole("alert")).toHaveTextContent("Project created. disk full");
    await assign.click();
    await expect.element(dialog).not.toBeInTheDocument();
    expect(app.projects.getSnapshot().projects.filter((p) => p.path === "/srv/work")).toHaveLength(
      1,
    );
    expect(writes.mock.calls[1]).toEqual(writes.mock.calls[0]);
  });

  it("creates a project from the listed folder only on confirmation and records its origin", async () => {
    const { app, host, dialog, picker, writes } = await openAssignment();
    await picker.click();
    await page.getByRole("option", { name: "Create project from /srv/work" }).click();
    await expect.element(dialog.getByRole("textbox", { name: "Name" })).toHaveValue("work");
    await dialog.getByRole("button", { name: "Assign", exact: true }).click();
    await expect.element(dialog).not.toBeInTheDocument();
    const made = app.projects.getSnapshot().projects.find((p) => p.path === "/srv/work");
    expect(made).toMatchObject({ host: host.id, name: "work", origin: { kind: "assignSession" } });
    expect(writes).toHaveBeenCalledWith(
      host.id,
      { instance: fakeRuntimeControls.instance(host.id), runtimeId: "$0" },
      made?.id,
    );
  });
});

describe("a session that is stale or gone", () => {
  it("fails with the host's answer when it ended before Attach, and attaches nothing else", async () => {
    const { app, host } = await setup();
    await show(app, host);
    // The row is still there; the host ended the session since the scan.
    fakeRuntimeControls.endSession(host.id, "$1");
    await attach("logs").click();
    await expect
      .poll(() => app.workspace.terminal(app.workspace.activeTab?.focused ?? "")?.getStatus())
      .toMatchObject({ kind: "failed", code: "session_gone" });
    // Only the key of the row was asked for.
    expect(fakeRuntimeControls.commands().filter((c) => c.startsWith("attach"))).toEqual([
      "attach $1",
    ]);
  });

  it("leaves the tree on a rescan, and an attached tab keeps its place, marked lost", async () => {
    const { app, host, inventory } = await setup();
    await show(app, host);
    await attach("logs").click();
    await expect.poll(() => app.workspace.activeTab).toBeDefined();
    const tab = app.workspace.activeTab;
    if (!tab) throw new Error("no tab");
    await expect.element(item(/, session lost$/u)).not.toBeInTheDocument();
    // The host ends logs and build; the next scan does not list them.
    fakeRuntimeControls.endSession(host.id, "$1");
    inventory.sessions = inventory.sessions.filter((s) => s.id === "$2");
    await app.inventory?.scan(host.id);
    // Build was only a row: it is gone. Logs has a tab: it stays, and says lost.
    await expect.element(item(/tmux session build/u)).not.toBeInTheDocument();
    await expect.element(item("Unassigned, 1 session")).not.toBeInTheDocument();
    expect(tabs(app).map((t) => t.id)).toContain(tab.id);
    await expect.element(item(/, session lost$/u)).toBeInTheDocument();
  });

  it("keeps a tab marked lost through later scans that list more than a thousand other sessions", async () => {
    const { app, host, inventory } = await setup();
    await show(app, host);
    await attach("logs").click();
    await expect.poll(() => app.workspace.activeTab).toBeDefined();
    fakeRuntimeControls.endSession(host.id, "$1");
    inventory.sessions = inventory.sessions.filter((s) => s.id === "$2");
    await app.inventory?.scan(host.id);
    await expect.element(item(/, session lost$/u)).toBeInTheDocument();
    // Twelve scans, each with a hundred sessions none of the earlier ones had:
    // more distinct keys than the history holds. The tab is still lost.
    for (let round = 0; round < 12; round++) {
      inventory.sessions = fillers(host.id, 100, { kind: "unassigned", reason: SPAN }, round * 100);
      // oxlint-disable-next-line no-await-in-loop -- one scan after another
      await app.inventory?.scan(host.id);
    }
    // The history is full, so keys were forgotten; the tab's was not.
    expect(app.inventory?.state(host.id).seen.size).toBeGreaterThanOrEqual(1024);
    await expect.element(item(/, session lost$/u)).toBeInTheDocument();
  });

  it("keeps the rows as they were while the last scan failed, and calls no tab lost", async () => {
    const { app, host, inventory } = await setup();
    await show(app, host);
    await attach("logs").click();
    await expect.poll(() => app.workspace.activeTab).toBeDefined();
    // The next scan fails: the sessions are the last known, with the cause beside them.
    inventory.failure = "The host did not answer within 15 s";
    inventory.sessions = [];
    await app.inventory?.scan(host.id);
    await expect.element(item(/Session scan failed/u)).toBeInTheDocument();
    await expect.element(item(/, session lost$/u)).not.toBeInTheDocument();
  });

  it("shows nothing for a host that holds no session", async () => {
    const { app, host, inventory } = await setup();
    inventory.sessions = [];
    await show(app, host);
    expect(labels().some((l) => l?.startsWith("tmux session"))).toBe(false);
    await expect.element(item(/^Unassigned/u)).not.toBeInTheDocument();
  });
});

describe("a Herdr space", () => {
  const SPACE_ID = "herdr:core#s1";
  const terminal = (id: string, space: string | null, placement: Listed["placement"]): Listed => ({
    runtime: "herdr",
    instance: "herdr:core",
    id,
    witness: 1_700_000_000,
    name: id,
    attached: 0,
    space,
    metadataUnavailable: false,
    windows: [{ index: 0, id: null, name: id, panes: 1, startDir: "/srv/train", currentDir: null }],
    placement,
    paneDirectories: [],
  });
  const inSpace: Listed["placement"] = { kind: "space", spaceId: SPACE_ID };

  async function withSpace() {
    const made = await setup();
    made.inventory.spaces = [{ id: SPACE_ID, space: "s1", folder: "/srv/train", name: "train" }];
    made.inventory.sessions = [terminal("t1", "s1", inSpace), terminal("t2", "s1", inSpace)];
    await show(made.app, made.host);
    return made;
  }

  it("shows as a project of its host with its terminals, stored only when kept", async () => {
    const { app } = await withSpace();
    const project = item("train");
    await expect.element(project).toBeInTheDocument();
    await expect.element(project).toHaveAccessibleDescription(/From Herdr on dev/u);
    await page.getByRole("button", { name: "Show tabs in train" }).click();
    await expect
      .element(item("herdr session t1, space s1, proposed for train"))
      .toBeInTheDocument();
    await expect
      .element(item("herdr session t2, space s1, proposed for train"))
      .toBeInTheDocument();
    // Nothing is stored for it.
    expect(app.projects.getSnapshot().projects.some((p) => p.origin.kind === "herdr")).toBe(false);
    await project.click({ button: "right" });
    await expect
      .element(entry("New terminal"))
      .toHaveAccessibleDescription("Keep this Herdr space as a project to open tabs in it");
    await entry("Keep as project").click();
    await expect
      .poll(() => app.projects.getSnapshot().projects.find((p) => p.origin.kind === "herdr"))
      .toMatchObject({ path: "/srv/train", name: "train", origin: { kind: "herdr", space: "s1" } });
  });

  it("asks before a terminal attaches, since the Herdr command starts a stopped core", async () => {
    const { app, host } = await withSpace();
    fakeRuntimeControls.herdr(host.id, [
      { id: "t1", name: "t1", space: "s1", witness: 1_700_000_000 },
      { id: "t2", name: "t2", space: "s1", witness: 1_700_000_000 },
    ]);
    await page.getByRole("button", { name: "Show tabs in train" }).click();
    const before = tabs(app).length;
    await herdrAttach("t1").click();
    const dialog = page.getByRole("dialog", { name: "Attach Herdr terminal t1?" });
    await expect
      .element(dialog.getByText(/The Herdr command starts the Herdr core when it is stopped/u))
      .toBeVisible();
    // Nothing ran on the host and nothing opened while it asks.
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect.element(dialog).not.toBeInTheDocument();
    expect(tabs(app)).toHaveLength(before);
    expect(herdrCommands()).toEqual([]);

    await herdrAttach("t1").click();
    await dialog.getByRole("button", { name: "Attach" }).click();
    await expect.poll(() => tabs(app).length).toBe(before + 1);
    await expect.poll(herdrCommands).toEqual(["herdr attach t1"]);
    // In Home, as a session no project takes (a space that is not kept holds
    // no tabs), marked with the terminal and space it came from.
    const tab = app.workspace.activeTab;
    expect(tab).toMatchObject({ host: null, project: "home" });
    const pane = tab?.root.kind === "pane" ? tab.root.id : undefined;
    const spec = pane === undefined ? undefined : app.workspace.terminal(pane)?.spec;
    expect(spec).toMatchObject({
      kind: "runtime",
      key: { instance: "herdr:core", runtimeId: "t1" },
      session: "t1",
      space: "s1",
    });
  });

  it("offers Attach from the row menu, and copies its attach command for either client", async () => {
    const { host } = await withSpace();
    fakeRuntimeControls.herdr(host.id, [{ id: "t1", name: "t1", witness: 1_700_000_000 }]);
    await page.getByRole("button", { name: "Show tabs in train" }).click();
    const row = item("herdr session t1, space s1, proposed for train");
    await row.click({ button: "right" });
    // Which name the host has the Herdr client under is not known: both are offered.
    await expect.element(entry("Copy herdr-core attach command")).toBeEnabled();
    await expect.element(entry("Copy hc attach command")).toBeEnabled();
    await entry("Attach…").click();
    await expect
      .element(page.getByRole("dialog", { name: "Attach Herdr terminal t1?" }))
      .toBeVisible();
    expect(herdrCommands()).toEqual([]);
  });

  it("keeps the row of a terminal whose tab waits, and its Attach rescans that tab", async () => {
    const { app, host } = await withSpace();
    fakeRuntimeControls.herdr(host.id, [{ id: "t1", name: "t1", witness: 1_700_000_000 }]);
    // A restored tab of t1 waits for the person: nothing is attached.
    app.workspace.newTab(
      { host: null, project: "home", kind: "terminal" },
      {
        kind: "runtime",
        hostId: host.id,
        label: host.label,
        key: { instance: "herdr:core", runtimeId: "t1" },
        witness: 1_700_000_000,
        waiting: true,
      },
    );
    const pane = app.workspace.activeTab!.focused;
    await expect
      .poll(() => app.workspace.terminal(pane)?.getStatus())
      .toMatchObject({ kind: "failed", waiting: true });
    const before = tabs(app).length;
    await page.getByRole("button", { name: "Show tabs in train" }).click();
    const button = herdrAttach("t1");
    await expect.element(button).toBeInTheDocument();
    await button.click();
    await page
      .getByRole("dialog", { name: "Attach Herdr terminal t1?" })
      .getByRole("button", { name: "Attach" })
      .click();
    // The waiting tab attaches: no second tab, and the row leaves with it.
    await expect.poll(() => app.workspace.terminal(pane)?.getStatus().kind).toBe("running");
    expect(tabs(app)).toHaveLength(before);
    expect(herdrCommands()).toEqual(["herdr attach t1"]);
    await expect.element(button).not.toBeInTheDocument();
  });

  it("attaches by hand only a terminal whose metadata could not be read", async () => {
    const made = await setup();
    made.inventory.spaces = [{ id: SPACE_ID, space: "s1", folder: "/srv/train", name: "train" }];
    made.inventory.sessions = [
      { ...terminal("t1", "s1", inSpace), witness: 0, metadataUnavailable: true },
    ];
    await show(made.app, made.host);
    await page.getByRole("button", { name: "Show tabs in train" }).click();
    const button = herdrAttach("t1");
    await expect.element(button).toHaveAttribute("aria-disabled", "true");
    const row = item("herdr session t1, metadata unavailable, proposed for train");
    const before = tabs(made.app).length;
    focus(row);
    await userEvent.keyboard("{Enter}");
    await expect
      .element(page.getByRole("dialog", { name: "Attach Herdr terminal t1?" }))
      .not.toBeInTheDocument();
    expect(tabs(made.app)).toHaveLength(before);
    await row.click({ button: "right" });
    await expect.element(entry("Attach…")).toHaveAttribute("aria-disabled", "true");
    await expect.element(entry("Copy hc attach command")).toBeEnabled();
  });
});
