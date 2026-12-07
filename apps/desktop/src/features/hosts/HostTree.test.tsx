// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { useState } from "react";
import { Button } from "@/design/Button.tsx";
import { Dialog } from "@/design/Dialog.tsx";
import { Info } from "@/design/icons.tsx";
import { Menu } from "@/design/Menu.tsx";
import { afterEach, describe, expect, it, vi } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import type { HostMoveTarget, HostView, ProjectForge, ProjectView } from "@/ipc/index.ts";

import { AvatarStore, RECHECK_MS } from "./avatar-store.ts";
import type { HostNode, TabRef } from "./host-tree.ts";
import { HostTree, type HostTreeProps, PLACE_LABEL, VIRTUAL_AT } from "./HostTree.tsx";
import { type MoveOutcome, reorder } from "./reorder.ts";
import { TreeState, hostKey, projectKey } from "./tree-state.ts";

const LOCAL: HostNode = { id: null, label: "This computer", guarded: false, saved: undefined };
const WEB: HostNode = {
  id: "web",
  label: "web",
  guarded: true,
  saved: savedView("web", "web.test", "ops"),
};
const DB: HostNode = {
  id: "db",
  label: "db",
  guarded: false,
  saved: savedView("db", "db.test", "ops"),
};

function project(id: string, host: string | null, extra: Partial<ProjectView> = {}): ProjectView {
  return {
    id,
    host,
    hostKnown: true,
    path: `/srv/${id}`,
    name: id,
    origin: { kind: "manual" },
    order: 0,
    home: false,
    ...extra,
  };
}

const PROJECTS = [
  project("home", null, { name: "Home", home: true }),
  project("api", "web", { origin: { kind: "herdr", space: "s1" } }),
  project("ui", "web"),
];
const TABS: TabRef[] = [
  { id: "t1", host: null, project: "home" },
  { id: "t2", host: "web", project: "api" },
];

interface Calls {
  selected: string[];
  activated: string[];
  newTerminal: string[];
  addProject: (string | null)[];
}

async function show(overrides: Partial<HostTreeProps> = {}) {
  const tree = overrides.tree ?? new TreeState();
  const calls: Calls = { selected: [], activated: [], newTerminal: [], addProject: [] };
  const screen = await render(
    <div style={{ width: 280, height: 600, display: "flex", flexDirection: "column" }}>
      <HostTree
        hosts={[LOCAL, WEB, DB]}
        projects={PROJECTS}
        tabs={TABS}
        tree={tree}
        sessionTabs={new Set(["t2"])}
        activeTab="t1"
        selectedProject="home"
        localOs="Linux"
        titleOf={(id) => ({ subscribe: () => () => {}, title: `title ${id}`, defaultTitle: "" })}
        onSelectProject={(p) => calls.selected.push(p.id)}
        onActivateTab={(id) => calls.activated.push(id)}
        onNewTerminal={(p) => calls.newTerminal.push(p.id)}
        onAddProject={(host) => calls.addProject.push(host.id)}
        renderHostMenu={(host, props) => (
          <Menu {...props} items={[{ label: `Connect ${host.label}`, run: () => {} }]} />
        )}
        {...overrides}
      />
    </div>,
  );
  return { screen, tree, calls };
}

/** The color a token resolves to here. */
function probe(token: string): string {
  const el = document.createElement("span");
  el.style.color = `var(${token})`;
  document.body.append(el);
  const color = getComputedStyle(el).color;
  el.remove();
  return color;
}

afterEach(() => {
  document.documentElement.style.fontSize = "";
  vi.restoreAllMocks();
});

/** A saved host as the hosts store lists it. */
function savedView(label: string, address: string, user: string): HostView {
  return {
    id: label,
    label,
    address,
    notes: "",
    favourite: false,
    group: null,
    tags: [],
    settings: {},
    target: {
      destination: { user, host: address, port: 22 },
      jumps: [],
      route: { kind: "direct" },
      methods: null,
      identityFiles: [],
      identitiesOnly: false,
    },
    problem: null,
    guarded: false,
    forwardsAgent: false,
    forwards: [],
    startup: [],
    protocol: "ssh",
  };
}

/** Rows of 2000 hosts, far above the virtual list's threshold. */
const MANY = Array.from({ length: 2000 }, (_, i) => ({
  ...DB,
  id: `h${i}`,
  label: `host ${String(i).padStart(4, "0")}`,
}));

const tabStops = () =>
  page
    .getByRole("treeitem")
    .elements()
    .filter((el) => el.tabIndex === 0);

const item = (name: string | RegExp) => page.getByRole("treeitem", { name, exact: true });
const names = () =>
  page
    .getByRole("treeitem")
    .elements()
    .map((el) => el.getAttribute("aria-label"));

/** A project row's text is its name: no digit and no status inside. */
function expectNameOnly() {
  const row = item("api").element();
  expect(row.textContent).toBe("api");
  expect(row.textContent).not.toMatch(/\d/u);
  expect(row.querySelector("[data-status]")).toBeNull();
}

/** A 1 px PNG. */
const PNG =
  "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";

const rowOf = (name: string) => item(name).element();

const height = (name: string) => item(name).element().getBoundingClientRect().height;

/** A media query whose answer the test sets, and which fires change on demand. */
class FakeQuery extends EventTarget implements MediaQueryList {
  onchange = null;
  readonly media: string;
  readonly #answer: () => boolean;
  constructor(media: string, answer: () => boolean) {
    super();
    this.media = media;
    this.#answer = answer;
  }
  get matches(): boolean {
    return this.#answer();
  }
  addListener(): void {}
  removeListener(): void {}
}

describe("HostTree", () => {
  it("lists This computer first, projects under hosts, and starts with tab lists closed", async () => {
    await show();
    await expect.element(page.getByRole("tree", { name: "Hosts and projects" })).toBeVisible();
    expect(names()).toEqual(["This computer", "Home", "web", "api", "ui", "db", "Add project"]);
    await expect.element(item("This computer")).toHaveAttribute("aria-level", "1");
    await expect.element(item("api")).toHaveAttribute("aria-level", "2");
    await expect.element(item("api")).toHaveAttribute("aria-expanded", "false");
    await expect.element(item("web")).toHaveAttribute("aria-expanded", "true");
    // Projects and tabs hang from guides.
    expect(item("api").element().querySelectorAll("[data-guide]")).toHaveLength(1);
    expect(item("Home").element().querySelectorAll("[data-guide]")).toHaveLength(1);
    expect(item("web").element().querySelectorAll("[data-guide]")).toHaveLength(0);
  });

  it("shows or hides a host's projects on a click on the host, and closes no tab", async () => {
    const { tree } = await show();
    await item("web").click();
    expect(names()).toEqual(["This computer", "Home", "web", "db", "Add project"]);
    expect(tree.isOpen(hostKey("web"))).toBe(false);
    await page.getByText("web", { exact: true }).click();
    expect(names()).toContain("api");
  });

  it("selects a project on a click and opens its tabs only from the chevron", async () => {
    const { calls } = await show();
    await item("api").click();
    expect(calls.selected).toEqual(["api"]);
    expect(names()).not.toContain("title t2");
    await page.getByRole("button", { name: "Show tabs in api" }).click();
    expect(calls.selected).toEqual(["api"]);
    expect(names()).toContain("title t2");
    await expect.element(item("api")).toHaveAttribute("aria-expanded", "true");
    await item("title t2").click();
    expect(calls.activated).toEqual(["t2"]);
    await page.getByRole("button", { name: "Hide tabs in api" }).click();
    expect(names()).not.toContain("title t2");
  });

  it("selects one project and marks the active tab current, not selected", async () => {
    const tree = new TreeState();
    tree.setOpen(projectKey("home"), true);
    tree.setOpen(projectKey("api"), true);
    await show({ tree });
    await expect.element(item("Home")).toHaveAttribute("aria-selected", "true");
    await expect.element(item("api")).toHaveAttribute("aria-selected", "false");
    // A single-selection tree has one selected row; the shown tab is current.
    expect(page.getByRole("treeitem", { selected: true }).elements()).toHaveLength(1);
    const active = item("title t1");
    await expect.element(active).toHaveAttribute("aria-current", "page");
    await expect.element(active).not.toHaveAttribute("aria-selected");
    await expect.element(item("title t2")).not.toHaveAttribute("aria-current");
  });

  it("offers Add project on a host without projects and New terminal in an empty project", async () => {
    const tree = new TreeState();
    tree.setOpen(projectKey("ui"), true);
    const { calls } = await show({ tree });
    const add = item("Add project");
    await expect.element(add).not.toHaveAttribute("aria-disabled");
    await add.click();
    add.element().focus();
    await userEvent.keyboard("{Enter}");
    expect(calls.addProject).toEqual(["db", "db"]);
    const fresh = item("New terminal");
    await fresh.click();
    expect(calls.newTerminal).toEqual(["ui"]);
  });

  it("shows Herdr and tmux marks only while the tab list is closed", async () => {
    await show();
    await expect
      .element(item("api"))
      .toHaveAccessibleDescription("From Herdr on web Has tmux tabs");
    await expect.element(item("ui")).not.toHaveAccessibleDescription(/tmux/u);
    await page.getByRole("button", { name: "Show tabs in api" }).click();
    expect(item("api").element().querySelector("[data-marker]")).toBeNull();
  });

  it("gives hosts the secondary text and projects the brighter one in medium weight", async () => {
    await show();
    const root = getComputedStyle(document.documentElement);
    expect(root.getPropertyValue("--tm-text")).not.toBe(root.getPropertyValue("--tm-text2"));
    const hostName = page.getByText("web", { exact: true }).element();
    const projectName = page.getByText("api", { exact: true }).element();
    expect(getComputedStyle(hostName).color).toBe(probe("--tm-text2"));
    expect(getComputedStyle(projectName).color).toBe(probe("--tm-text"));
    expect(getComputedStyle(projectName).fontWeight).toBe("500");
  });

  it("shows a prod tag, a neutral status and the row buttons on hover or focus", async () => {
    const { calls } = await show();
    const web = item("web");
    await expect.element(web.getByText("prod", { exact: true })).toBeVisible();
    expect(web.element().querySelector("[data-status]")?.getAttribute("data-status")).toBe(
      "unknown",
    );
    await expect.element(item("db").getByText("prod")).not.toBeInTheDocument();
    const actions = () => {
      const box = web.element().querySelector("[data-row-actions]");
      return box ? getComputedStyle(box).opacity : "missing";
    };
    expect(actions()).toBe("0");
    await web.hover();
    expect(actions()).toBe("1");
    await page.getByText("db", { exact: true }).hover();
    expect(actions()).toBe("0");
    const addProject = page.getByRole("button", { name: "Add project on web" });
    await expect.element(addProject).not.toHaveAttribute("aria-disabled");
    await addProject.click();
    expect(calls.addProject).toEqual(["web"]);
    await page.getByRole("button", { name: "More actions for web" }).click();
    await expect.element(page.getByRole("menuitem", { name: "Connect web" })).toBeVisible();
    // The host stays open: the button is not a click on the row.
    await expect.element(web).toHaveAttribute("aria-expanded", "true");
  });

  it("moves with the arrow keys, Home and End, and opens and closes with Right and Left", async () => {
    const { tree, calls } = await show();
    await item("This computer").click();
    // The click closed This computer; open it again from the keyboard.
    await expect.element(item("This computer")).toHaveFocus();
    await userEvent.keyboard("{ArrowRight}");
    expect(tree.isOpen(hostKey(null))).toBe(true);
    await userEvent.keyboard("{ArrowRight}");
    await expect.element(item("Home")).toHaveFocus();
    await userEvent.keyboard("{ArrowDown}");
    await expect.element(item("web")).toHaveFocus();
    await userEvent.keyboard("{ArrowDown}{ArrowRight}");
    expect(tree.isOpen(projectKey("api"))).toBe(true);
    await userEvent.keyboard("{ArrowRight}");
    await expect.element(item("title t2")).toHaveFocus();
    await userEvent.keyboard("{Enter}");
    expect(calls.activated).toEqual(["t2"]);
    await userEvent.keyboard("{ArrowLeft}");
    await expect.element(item("api")).toHaveFocus();
    await userEvent.keyboard("{ArrowLeft}");
    expect(tree.isOpen(projectKey("api"))).toBe(false);
    await userEvent.keyboard("{End}");
    await expect.element(item("Add project")).toHaveFocus();
    await userEvent.keyboard("{Home}");
    await expect.element(item("This computer")).toHaveFocus();
    await userEvent.keyboard(" ");
    expect(tree.isOpen(hostKey(null))).toBe(false);
    // One row holds the tab stop.
    expect(
      page
        .getByRole("treeitem")
        .elements()
        .filter((el) => el.tabIndex === 0),
    ).toHaveLength(1);
  });

  it("keeps only the rows in view in the DOM above 500 rows, and still reaches the last", async () => {
    const hosts = Array.from({ length: 2000 }, (_, i) => ({
      ...DB,
      id: `h${i}`,
      label: `host ${String(i).padStart(4, "0")}`,
    }));
    await show({ hosts, projects: [], tabs: [] });
    const tree = page.getByRole("tree");
    await expect.element(tree).toHaveAttribute("data-virtual", "true");
    const rendered = page.getByRole("treeitem").elements().length;
    expect(rendered).toBeGreaterThan(0);
    expect(rendered).toBeLessThan(100);
    await item("host 0000").click();
    await userEvent.keyboard("{End}");
    await expect.element(item("Add project").last()).toHaveFocus();
    await expect.element(item("host 1999")).toBeInTheDocument();
    expect(page.getByRole("treeitem").elements().length).toBeLessThan(100);
  });

  it("renders every row at or under 500", async () => {
    const hosts = Array.from({ length: VIRTUAL_AT / 2 }, (_, i) => ({ ...DB, id: `h${i}` }));
    await show({ hosts, projects: [], tabs: [] });
    await expect.element(page.getByRole("tree")).not.toHaveAttribute("data-virtual");
    expect(page.getByRole("treeitem").elements()).toHaveLength(VIRTUAL_AT);
  });

  it("brings a revealed tab into view", async () => {
    const hosts = Array.from({ length: 1000 }, (_, i) => ({ ...DB, id: `h${i}`, label: `h${i}` }));
    const tree = new TreeState();
    tree.collapseAll();
    await show({
      tree,
      hosts: [...hosts, WEB],
      tabs: [...TABS, { id: "t9", host: "web", project: "ui" }],
    });
    expect(names()).not.toContain("title t9");
    tree.reveal("web", "ui", "t9");
    await expect.element(item("title t9")).toBeInViewport();
    expect(tree.isOpen(projectKey("api"))).toBe(false);
  });
  it("shows a project row as its name only: no agent status and no tab count", async () => {
    const tabs: TabRef[] = [
      ...TABS,
      { id: "t3", host: "web", project: "api" },
      { id: "t4", host: "web", project: "api" },
    ];
    // api holds three tabs, one of them a tmux tab, and a Herdr mark.
    await show({ tabs, sessionTabs: new Set(["t4"]) });
    expectNameOnly();
    await page.getByRole("button", { name: "Show tabs in api" }).click();
    expect(names()).toContain("title t4");
    expectNameOnly();
  });

  it("keeps a tab whose project is not listed, with why, under its host", async () => {
    const tabs: TabRef[] = [
      ...TABS,
      { id: "ssh", host: "web", project: null },
      { id: "lost", host: "web", project: "removed" },
      { id: "here", host: null, project: "gone" },
    ];
    await show({ tabs, missingReason: "The project of these tabs was removed" });
    expect(names()).toEqual([
      "This computer",
      "Home",
      PLACE_LABEL.missing,
      "title here",
      "web",
      "api",
      "ui",
      PLACE_LABEL.none,
      "title ssh",
      PLACE_LABEL.missing,
      "title lost",
      "db",
      "Add project",
    ]);
    const missing = item(PLACE_LABEL.missing).first();
    await expect.element(missing).toHaveAttribute("aria-expanded", "true");
    await expect.element(missing).toHaveAttribute("aria-level", "2");
    await expect
      .element(missing)
      .toHaveAccessibleDescription("The project of these tabs was removed");
    await expect
      .element(item(PLACE_LABEL.none))
      .toHaveAccessibleDescription("These tabs run on web and belong to no project there");
    await expect.element(item("title ssh")).toHaveAttribute("aria-level", "3");
  });

  it("says when a revealed tab has no row", async () => {
    const missed: string[] = [];
    const { tree } = await show({ onRevealMissed: (id) => missed.push(id) });
    tree.reveal("nowhere", undefined, "t404");
    expect(missed).toEqual(["t404"]);
    tree.reveal(null, "home", "t1");
    expect(missed).toEqual(["t404"]);
  });

  it("leaves out Add project while the projects are not in", async () => {
    await show({ addProject: false });
    expect(names()).not.toContain("Add project");
  });

  it("shows a saved host's address in its tooltip, and no status on This computer", async () => {
    const saved = savedView("web", "web.test", "ops");
    await show({ hosts: [LOCAL, { ...WEB, saved }] });
    const name = item("web").getByText("web", { exact: true }).element();
    expect(name.getAttribute("data-tip")).toBe("web at ops@web.test");
    expect(item("This computer").element().querySelector("[data-status]")).toBeNull();
    expect(item("web").element().querySelector("[data-status]")).not.toBeNull();
  });

  it("marks a host that holds tabs but is not saved, with why and no actions", async () => {
    const gone: HostNode = {
      id: "lost",
      label: "old-box",
      guarded: false,
      saved: undefined,
      gone: "This saved host was deleted",
    };
    await show({ hosts: [LOCAL, gone], tabs: [{ id: "t5", host: "lost", project: null }] });
    await expect
      .element(item("old-box"))
      .toHaveAccessibleDescription("This saved host was deleted");
    expect(item("old-box").element().querySelector("[data-row-actions]")).toBeNull();
    expect(item("old-box").element().querySelector("[data-status]")).toBeNull();
    expect(names()).toContain("title t5");
  });

  it("shows a scan under its host and a failed scan's cause with Retry, also from the keyboard", async () => {
    const retried: (string | null)[] = [];
    const failed: HostNode = {
      ...WEB,
      discovery: { kind: "failed", message: "The host did not answer within 15 s" },
    };
    await show({ hosts: [LOCAL, failed], onRetryScan: (host) => retried.push(host.id) });
    const note = page.getByRole("treeitem", {
      name: "Session scan failed: The host did not answer within 15 s",
    });
    await expect.element(note).toHaveAttribute("aria-level", "2");
    await expect.element(note).toHaveAttribute("aria-posinset", "1");
    await note.getByRole("button", { name: "Retry" }).click();
    expect(retried).toEqual(["web"]);
    // Enter on the row is the same Retry, since its button is out of the tab order.
    await note.click();
    expect(retried).toEqual(["web", "web"]);
    note.element().focus();
    await userEvent.keyboard("{Enter}");
    expect(retried).toEqual(["web", "web", "web"]);
  });

  it("shows Scanning sessions with no button and nothing to activate", async () => {
    const retried: (string | null)[] = [];
    const scanning: HostNode = { ...WEB, discovery: { kind: "scanning" } };
    await show({ hosts: [LOCAL, scanning], onRetryScan: (host) => retried.push(host.id) });
    const note = page.getByRole("treeitem", { name: "Scanning sessions" });
    await expect.element(note).toBeVisible();
    await expect.element(note.getByRole("button")).not.toBeInTheDocument();
    await note.click();
    expect(retried).toEqual([]);
  });

  it("sizes hosts, projects and tabs in px, whatever the root font size", async () => {
    document.documentElement.style.fontSize = "17px";
    const tree = new TreeState();
    tree.setOpen(projectKey("home"), true);
    await show({ tree });
    expect(height("This computer")).toBe(32);
    expect(height("Home")).toBe(30);
    expect(height("title t1")).toBe(28);
    expect(height("Add project")).toBe(30);
  });

  it("follows a change of the pointer kind in the virtual list", async () => {
    let coarse = false;
    const queries: FakeQuery[] = [];
    vi.spyOn(window, "matchMedia").mockImplementation((query) => {
      const fake = new FakeQuery(query, () => query === "(pointer: coarse)" && coarse);
      queries.push(fake);
      return fake;
    });
    await show({ hosts: MANY, projects: [], tabs: [], addProject: false });
    const tree = page.getByRole("tree");
    expect(tree.element().getBoundingClientRect().height).toBe(2000 * 32);
    coarse = true;
    for (const query of queries) query.dispatchEvent(new Event("change"));
    await expect.poll(() => tree.element().getBoundingClientRect().height).toBe(2000 * 44);
  });

  it("hides the arrows at rest, dims them over the tree and shows them on a row", async () => {
    await show();
    const arrow = (name: string) => {
      const el = item(name).element().querySelector("[data-chevron]");
      return el ? getComputedStyle(el).opacity : "missing";
    };
    await userEvent.unhover(page.getByRole("tree"));
    await expect.poll(() => arrow("web")).toBe("0");
    expect(arrow("api")).toBe("0");
    await page.getByText("db", { exact: true }).hover();
    await expect.poll(() => arrow("web")).toBe("0.55");
    expect(arrow("api")).toBe("0.55");
    expect(arrow("db")).toBe("1");
    await page.getByText("api", { exact: true }).hover();
    await expect.poll(() => arrow("api")).toBe("1");
    await userEvent.unhover(page.getByRole("tree"));
    item("web").element().focus();
    await expect.poll(() => arrow("web")).toBe("1");
  });

  it("keeps the focused row and the tab stop when it scrolls out of a virtual list", async () => {
    await show({ hosts: MANY, projects: [], tabs: [] });
    await item("host 0000").click();
    // The click closed it; the row keeps the focus.
    await expect.element(item("host 0000")).toHaveFocus();
    const scroller = page.getByRole("tree").element().parentElement;
    if (!scroller) throw new Error("no scroller");
    scroller.scrollTop = scroller.scrollHeight;
    scroller.dispatchEvent(new Event("scroll"));
    await expect.element(item("host 1999")).toBeInTheDocument();
    await expect.element(item("host 0000")).toHaveFocus();
    expect(tabStops()).toHaveLength(1);
    expect(tabStops()[0]?.getAttribute("aria-label")).toBe("host 0000");
    expect(page.getByRole("treeitem").elements().length).toBeLessThan(100);
  });

  it("hands the focus to the nearest shown ancestor when Collapse all hides its row", async () => {
    const { tree } = await show({ hosts: MANY, projects: [], tabs: [] });
    await item("host 0000").click();
    await userEvent.keyboard("{End}");
    const last = item("Add project").last();
    await expect.element(last).toHaveFocus();
    tree.collapseAll();
    await expect.element(item("host 1999")).toHaveFocus();
    expect(tabStops().map((el) => el.getAttribute("aria-label"))).toEqual(["host 1999"]);
  });
  it("leaves the row as it was when its menu is used", async () => {
    let connected = 0;
    await show({
      renderHostMenu: (host, props) => (
        <Menu {...props} items={[{ label: `Connect ${host.label}`, run: () => connected++ }]} />
      ),
    });
    const web = item("web");
    await page.getByRole("button", { name: "More actions for web" }).click();
    await userEvent.keyboard("{ArrowDown}");
    await page.getByRole("menuitem", { name: "Connect web" }).click();
    expect(connected).toBe(1);
    // The menu's click and keys reach the row through React, not the DOM.
    await expect.element(web).toHaveAttribute("aria-expanded", "true");
    expect(names()).toEqual(["This computer", "Home", "web", "api", "ui", "db", "Add project"]);
  });

  it("drops a project's avatar when its origin leaves GitHub, and keeps it while offline", async () => {
    let now = 1_000;
    let view: ProjectForge = { forge: "github", owner: "octo", reachable: true };
    const store = new AvatarStore(
      { forge: async () => view, ownerAvatar: async () => PNG },
      () => now,
    );
    store.setEnabled(true);
    await show({ avatars: store });
    const avatar = () => rowOf("api").querySelector("[data-avatar]")?.getAttribute("data-avatar");
    await expect.poll(avatar).toBe("loaded");
    // Closing and opening web mounts its rows again, and each asks what went stale.
    const reopen = async () => {
      now += RECHECK_MS;
      await item("web").click();
      await item("web").click();
      await expect.element(item("api")).toBeVisible();
    };
    // The host is not connected: the row keeps what it knew.
    view = { forge: null, owner: null, reachable: false };
    await reopen();
    await expect.poll(avatar).toBe("loaded");
    // origin now points at a self-hosted forge: the host answers no forge.
    view = { forge: null, owner: null, reachable: true };
    await reopen();
    await expect.poll(() => rowOf("api").querySelector("[data-avatar]")).toBeNull();
    expect(rowOf("api").querySelector(`[data-icon="folder"]`)).not.toBeNull();
    expect(rowOf("api").querySelector("img")).toBeNull();
  });

  it("keeps the host open on a click or Enter on its disabled Add project", async () => {
    await show();
    const web = item("web");
    const add = page.getByRole("button", { name: "Add project on web" });
    await add.click({ force: true });
    await expect.element(web).toHaveAttribute("aria-expanded", "true");
    add.element().focus();
    await userEvent.keyboard("{Enter}");
    await expect.element(web).toHaveAttribute("aria-expanded", "true");
    expect(names()).toContain("api");
  });

  it("draws rows in view when the list turns virtual while scrolled", async () => {
    const hosts = Array.from({ length: 300 }, (_, i) => ({ ...DB, id: `h${i}`, label: `h${i}` }));
    const tree = new TreeState();
    tree.collapseAll();
    await show({ tree, hosts, projects: [], tabs: [] });
    await expect.element(page.getByRole("tree")).not.toHaveAttribute("data-virtual");
    const scroller = page.getByRole("tree").element().parentElement;
    if (!scroller) throw new Error("no scroller");
    // The scroll's own event comes before the change, as a user's does.
    const scrolled = new Promise((resolve) => {
      scroller.addEventListener("scroll", resolve, { once: true });
    });
    scroller.scrollTop = scroller.scrollHeight;
    await scrolled;
    expect(scroller.scrollTop).toBeGreaterThan(0);
    // 300 hosts with Add project under each: 600 rows.
    tree.expandAll();
    await expect.element(page.getByRole("tree")).toHaveAttribute("data-virtual", "true");
    const view = scroller.getBoundingClientRect();
    const inView = () =>
      page
        .getByRole("treeitem")
        .elements()
        .filter((el) => {
          const box = el.getBoundingClientRect();
          return box.bottom > view.top && box.top < view.bottom;
        }).length;
    await expect.poll(inView).toBeGreaterThan(0);
  });

  it("keeps the arrow keys working after a click on a row's chevron or menu button", async () => {
    await show();
    await page.getByRole("button", { name: "Show tabs in api" }).click();
    await userEvent.keyboard("{ArrowDown}");
    await expect.element(item("title t2")).toHaveFocus();
    await page.getByRole("button", { name: "More actions for web" }).click();
    await expect.element(page.getByRole("menuitem", { name: "Connect web" })).toBeVisible();
    await userEvent.keyboard("{Escape}");
    await expect.element(page.getByRole("menuitem")).not.toBeInTheDocument();
    await userEvent.keyboard("{ArrowDown}");
    await expect.element(item("api")).toHaveFocus();
    // Left on a row's button closes the row, as on the row.
    await page.getByRole("button", { name: "More actions for web" }).click();
    await userEvent.keyboard("{Escape}");
    await userEvent.keyboard("{ArrowLeft}");
    await expect.element(item("web")).toHaveAttribute("aria-expanded", "false");
    await expect.element(item("web")).toHaveFocus();
  });

  it("is one tab stop: the buttons in its rows stay out of the tab order", async () => {
    const tree = new TreeState();
    tree.setOpen(projectKey("api"), true);
    await show({ tree });
    const box = page.getByRole("tree").element();
    const tabbable = () =>
      [...box.querySelectorAll<HTMLElement>("*")].filter(
        (el) => el.tabIndex >= 0 && !(el instanceof HTMLButtonElement && el.disabled),
      );
    expect(tabbable()).toHaveLength(1);
    await item("web").click();
    await item("web").click();
    expect(tabbable().map((el) => el.getAttribute("aria-label"))).toEqual(["web"]);
  });

  it("opens Session info from a tab row menu with Shift+F10 and closes it on Escape", async () => {
    await renderTreeWithSessionInfo();
    item("web").element().focus();
    await userEvent.keyboard("{ArrowDown}{ArrowRight}{ArrowRight}");
    const tabRow = item("title t2");
    await expect.element(tabRow).toHaveFocus();
    await expect.element(tabRow).toHaveAttribute("aria-haspopup", "menu");

    await userEvent.keyboard("{Shift>}{F10}{/Shift}");
    const menu = page.getByRole("menu", { name: "Actions for title t2" });
    await expect.element(menu).toBeVisible();
    await userEvent.keyboard("{ArrowDown}");
    await expect.element(menu.getByRole("menuitem", { name: "Session info" })).toHaveFocus();
    await userEvent.keyboard("{Enter}");

    await expect.element(menu).not.toBeInTheDocument();
    const dialog = page.getByRole("dialog", { name: "Session info" });
    await expect.element(dialog).toBeVisible();
    await expect.element(dialog.getByText("Info for t2")).toBeVisible();

    await userEvent.keyboard("{Escape}");
    await expect.element(dialog).not.toBeInTheDocument();
    await expect.element(tabRow).toHaveFocus();
  });

  it("opens Session info from a tab row menu with the Menu key and closes it on Escape", async () => {
    await renderTreeWithSessionInfo("home");
    const tabRow = item("title t1");
    tabRow.element().focus();
    await expect.element(tabRow).toHaveFocus();

    await userEvent.keyboard("{ContextMenu}");
    const menu = page.getByRole("menu", { name: "Actions for title t1" });
    await expect.element(menu).toBeVisible();
    await userEvent.keyboard("{ArrowDown}{Enter}");

    const dialog = page.getByRole("dialog", { name: "Session info" });
    await expect.element(dialog).toBeVisible();
    await expect.element(dialog.getByText("Info for t1")).toBeVisible();

    await userEvent.keyboard("{Escape}");
    await expect.element(dialog).not.toBeInTheDocument();
    await expect.element(tabRow).toHaveFocus();
  });
});

function renderTreeWithSessionInfo(initialOpen?: string) {
  function TreeWithSessionInfo() {
    const [tree] = useState(() => {
      const next = new TreeState();
      if (initialOpen) next.setOpen(projectKey(initialOpen), true);
      return next;
    });
    const [infoTab, setInfoTab] = useState<string | undefined>();
    return (
      <div style={{ width: 280, height: 600, display: "flex", flexDirection: "column" }}>
        <HostTree
          hosts={[LOCAL, WEB, DB]}
          projects={PROJECTS}
          tabs={TABS}
          tree={tree}
          sessionTabs={new Set(["t2"])}
          activeTab="t1"
          selectedProject="home"
          localOs="Linux"
          titleOf={(id) => ({
            subscribe: () => () => {},
            title: `title ${id}`,
            defaultTitle: "",
          })}
          onSelectProject={() => {}}
          onActivateTab={() => {}}
          onNewTerminal={() => {}}
          onAddProject={() => {}}
          renderHostMenu={(host, props) => (
            <Menu {...props} items={[{ label: `Connect ${host.label}`, run: () => {} }]} />
          )}
          renderTabMenu={(tabId, props, rename) => (
            <Menu
              {...props}
              items={[
                { label: "Share session…", reason: "No relay" },
                { label: "Session info", icon: <Info />, run: () => setInfoTab(tabId) },
                { label: "Rename tab", run: rename },
              ]}
            />
          )}
        />
        {infoTab !== undefined && (
          <Dialog
            size="sm"
            title="Session info"
            description={`title ${infoTab}`}
            onClose={() => setInfoTab(undefined)}
            footer={
              <Button variant="primary" onClick={() => setInfoTab(undefined)}>
                Done
              </Button>
            }
          >
            <p>Info for {infoTab}</p>
          </Dialog>
        )}
      </div>
    );
  }
  return render(<TreeWithSessionInfo />);
}

function pointer(
  type: string,
  target: Element,
  init: {
    pointerId?: number;
    pointerType?: string;
    clientX: number;
    clientY: number;
    button?: number;
  },
) {
  target.dispatchEvent(
    new PointerEvent(type, {
      bubbles: true,
      cancelable: true,
      pointerId: init.pointerId ?? 1,
      pointerType: init.pointerType ?? "mouse",
      button: init.button ?? 0,
      buttons: type === "pointerup" ? 0 : 1,
      clientX: init.clientX,
      clientY: init.clientY,
    }),
  );
}

function StatefulTree({
  initialHosts,
  initialProjects,
  boxHeight = 600,
}: {
  initialHosts: readonly HostNode[];
  initialProjects: readonly ProjectView[];
  boxHeight?: number;
}) {
  const [hosts, setHosts] = useState(initialHosts);
  const [projects, setProjects] = useState(initialProjects);
  const [tree] = useState(() => new TreeState());

  const onMoveHost = (id: string, target: HostMoveTarget): MoveOutcome | undefined => {
    const saved = hosts.filter((h): h is HostNode & { id: string } => h.id !== null);
    let nextSaved = saved;
    if (target.kind === "afterLocal") {
      const from = saved.findIndex((h) => h.id === id);
      if (from > 0) {
        nextSaved = [saved[from]!, ...saved.slice(0, from), ...saved.slice(from + 1)];
      }
    } else if (target.kind === "stepUp" || target.kind === "stepDown") {
      const from = saved.findIndex((h) => h.id === id);
      const neighbor = saved[from + (target.kind === "stepUp" ? -1 : 1)];
      if (from >= 0 && neighbor) {
        nextSaved = [...reorder(saved, id, neighbor.id, target.kind === "stepDown")];
      }
    } else {
      nextSaved = [...reorder(saved, id, target.id, target.kind === "after")];
    }
    if (nextSaved === saved) return undefined;
    const local = hosts.filter((h) => h.id === null);
    setHosts([...local, ...nextSaved]);
    const index = nextSaved.findIndex((h) => h.id === id);
    return index < 0 ? undefined : { index, total: nextSaved.length };
  };

  const onMoveProject = (
    id: string,
    targetId: string | null,
    after: boolean,
  ): MoveOutcome | undefined => {
    const moving = projects.find((p) => p.id === id);
    if (!moving || moving.home) return undefined;
    const same = projects.filter((p) => p.host === moving.host && !p.home);
    const from = same.findIndex((p) => p.id === id);
    if (from < 0) return undefined;
    let nextSame: ProjectView[];
    if (targetId === null) {
      if (from === 0) return undefined;
      nextSame = [moving, ...same.slice(0, from), ...same.slice(from + 1)];
    } else {
      const reordered = reorder(same, id, targetId, after);
      if (reordered === same) return undefined;
      nextSame = [...reordered];
    }
    const position = nextSame.findIndex((p) => p.id === id);
    if (position < 0 || position === from) return undefined;
    const rebuilt: ProjectView[] = [];
    let inserted = false;
    for (const p of projects) {
      if (p.host === moving.host && !p.home) {
        if (!inserted) {
          rebuilt.push(...nextSame);
          inserted = true;
        }
      } else {
        rebuilt.push(p);
      }
    }
    setProjects(rebuilt);
    return { index: position, total: nextSame.length };
  };

  return (
    <div style={{ width: 280, height: boxHeight, display: "flex", flexDirection: "column" }}>
      <HostTree
        hosts={hosts}
        projects={projects}
        tabs={[]}
        tree={tree}
        activeTab={undefined}
        selectedProject={undefined}
        localOs="Linux"
        titleOf={() => undefined}
        onSelectProject={() => {}}
        onActivateTab={() => {}}
        onNewTerminal={() => {}}
        onAddProject={() => {}}
        onMoveHost={onMoveHost}
        onMoveProject={onMoveProject}
        renderHostMenu={(_host, props) => <Menu {...props} items={[]} />}
      />
    </div>
  );
}

describe("HostTree reordering", () => {
  it("drags a host below another with a 2 px drop line and announces the new position", async () => {
    await render(<StatefulTree initialHosts={[LOCAL, WEB, DB]} initialProjects={PROJECTS} />);
    const webEl = item("web").element();
    const dbEl = item("db").element();
    const webRect = webEl.getBoundingClientRect();
    const dbRect = dbEl.getBoundingClientRect();

    pointer("pointerdown", webEl, {
      clientX: webRect.left + 20,
      clientY: webRect.top + webRect.height / 2,
    });
    // Move past threshold into the lower half of db.
    pointer("pointermove", dbEl, {
      clientX: dbRect.left + 20,
      clientY: dbRect.top + dbRect.height * 0.8,
    });

    await expect.element(item("db")).toHaveAttribute("data-drop", "after");
    expect(getComputedStyle(item("db").element()).boxShadow).toContain(probe("--tm-muted"));

    pointer("pointerup", dbEl, {
      clientX: dbRect.left + 20,
      clientY: dbRect.top + dbRect.height * 0.8,
    });

    await expect
      .poll(names)
      .toEqual(["This computer", "Home", "db", "Add project", "web", "api", "ui"]);
    // Releasing a drag does not toggle the host row.
    await expect.element(item("web")).toHaveAttribute("aria-expanded", "true");
    await expect
      .element(
        page
          .getByRole("tree")
          .element()
          .parentElement?.querySelector<HTMLElement>('[aria-live="polite"]') ?? null,
      )
      .toHaveTextContent("Moved web to position 3 of 3");
  });

  it("keeps This computer fixed and accepts host drops only after it", async () => {
    await render(<StatefulTree initialHosts={[LOCAL, WEB, DB]} initialProjects={PROJECTS} />);
    const localEl = item("This computer").element();
    const dbEl = item("db").element();
    const localRect = localEl.getBoundingClientRect();
    const dbRect = dbEl.getBoundingClientRect();

    // Dragging This computer does nothing.
    pointer("pointerdown", localEl, { clientX: localRect.left + 20, clientY: localRect.top + 10 });
    pointer("pointermove", dbEl, { clientX: dbRect.left + 20, clientY: dbRect.top + 20 });
    await expect.element(item("db")).not.toHaveAttribute("data-drop");
    pointer("pointerup", dbEl, { clientX: dbRect.left + 20, clientY: dbRect.top + 20 });

    // Dragging db onto the upper half of This computer still shows drop-after and lands right after it.
    pointer("pointerdown", dbEl, { clientX: dbRect.left + 20, clientY: dbRect.top + 10 });
    pointer("pointermove", localEl, { clientX: localRect.left + 20, clientY: localRect.top + 4 });
    await expect.element(item("This computer")).toHaveAttribute("data-drop", "after");
    pointer("pointerup", localEl, { clientX: localRect.left + 20, clientY: localRect.top + 4 });

    await expect
      .poll(names)
      .toEqual(["This computer", "Home", "db", "Add project", "web", "api", "ui"]);
  });

  it("rejects dropping a project on another host and allows reordering within the same host", async () => {
    const projects = [
      project("home", null, { name: "Home", home: true }),
      project("local-a", null, { name: "local-a", order: 0 }),
      project("local-b", null, { name: "local-b", order: 1 }),
      project("api", "web", { name: "api", order: 0 }),
      project("ui", "web", { name: "ui", order: 1 }),
      project("pg", "db", { name: "pg", order: 0 }),
    ];
    await render(<StatefulTree initialHosts={[LOCAL, WEB, DB]} initialProjects={projects} />);

    // Cross-host drop: api (on web) over pg (on db) is rejected.
    const apiEl = item("api").element();
    const pgEl = item("pg").element();
    const apiRect = apiEl.getBoundingClientRect();
    const pgRect = pgEl.getBoundingClientRect();
    pointer("pointerdown", apiEl, { clientX: apiRect.left + 20, clientY: apiRect.top + 10 });
    pointer("pointermove", pgEl, { clientX: pgRect.left + 20, clientY: pgRect.top + 10 });
    await expect.element(item("pg")).not.toHaveAttribute("data-drop");
    pointer("pointerup", pgEl, { clientX: pgRect.left + 20, clientY: pgRect.top + 10 });
    expect(names()).toEqual([
      "This computer",
      "Home",
      "local-a",
      "local-b",
      "web",
      "api",
      "ui",
      "db",
      "pg",
    ]);

    // Same-host drop onto Home forces after Home (position 0).
    const localBEl = item("local-b").element();
    const homeEl = item("Home").element();
    const bRect = localBEl.getBoundingClientRect();
    const homeRect = homeEl.getBoundingClientRect();
    pointer("pointerdown", localBEl, { clientX: bRect.left + 20, clientY: bRect.top + 10 });
    pointer("pointermove", homeEl, { clientX: homeRect.left + 20, clientY: homeRect.top + 3 });
    await expect.element(item("Home")).toHaveAttribute("data-drop", "after");
    pointer("pointerup", homeEl, { clientX: homeRect.left + 20, clientY: homeRect.top + 3 });
    await expect
      .poll(names)
      .toEqual(["This computer", "Home", "local-b", "local-a", "web", "api", "ui", "db", "pg"]);
    await expect
      .element(
        page
          .getByRole("tree")
          .element()
          .parentElement?.querySelector<HTMLElement>('[aria-live="polite"]') ?? null,
      )
      .toHaveTextContent("Moved local-b to position 2 of 3");
  });

  it("moves a host with Alt+Down, keeps focus on it, announces, and leaves This computer fixed", async () => {
    await render(<StatefulTree initialHosts={[LOCAL, WEB, DB]} initialProjects={PROJECTS} />);

    // Alt+Down on This computer does not move it and consumes the key so global shortcuts do not fire.
    const localEl = item("This computer").element();
    localEl.focus();
    const onWindowKey = vi.fn<(event: KeyboardEvent) => void>();
    window.addEventListener("keydown", onWindowKey);
    try {
      await userEvent.keyboard("{Alt>}{ArrowDown}{/Alt}");
      expect(onWindowKey).toHaveBeenCalled();
      expect(onWindowKey.mock.calls.at(-1)?.[0]?.defaultPrevented).toBe(true);
      expect(names()[0]).toBe("This computer");

      // Focus web and press Alt+Down.
      item("web").element().focus();
      await userEvent.keyboard("{Alt>}{ArrowDown}{/Alt}");
      await expect
        .poll(names)
        .toEqual(["This computer", "Home", "db", "Add project", "web", "api", "ui"]);
      await expect.element(item("web")).toHaveFocus();
      await expect
        .element(
          page
            .getByRole("tree")
            .element()
            .parentElement?.querySelector<HTMLElement>('[aria-live="polite"]') ?? null,
        )
        .toHaveTextContent("Moved web to position 3 of 3");
    } finally {
      window.removeEventListener("keydown", onWindowKey);
    }
  });

  it("requires a short hold before dragging with touch so immediate swipes stay free to scroll", async () => {
    await render(<StatefulTree initialHosts={[LOCAL, WEB, DB]} initialProjects={PROJECTS} />);
    const webEl = item("web").element();
    const dbEl = item("db").element();
    const webRect = webEl.getBoundingClientRect();
    const dbRect = dbEl.getBoundingClientRect();

    // Immediate touch move cancels drag so scrolling is unaffected.
    pointer("pointerdown", webEl, {
      pointerId: 7,
      pointerType: "touch",
      clientX: webRect.left + 20,
      clientY: webRect.top + 10,
    });
    pointer("pointermove", dbEl, {
      pointerId: 7,
      pointerType: "touch",
      clientX: dbRect.left + 20,
      clientY: dbRect.top + 20,
    });
    await expect.element(item("db")).not.toHaveAttribute("data-drop");
    pointer("pointerup", dbEl, {
      pointerId: 7,
      pointerType: "touch",
      clientX: dbRect.left + 20,
      clientY: dbRect.top + 20,
    });

    // Holding past the touch delay arms drag and reorders on release.
    pointer("pointerdown", webEl, {
      pointerId: 8,
      pointerType: "touch",
      clientX: webRect.left + 20,
      clientY: webRect.top + 10,
    });
    await new Promise((resolve) => setTimeout(resolve, 260));
    pointer("pointermove", dbEl, {
      pointerId: 8,
      pointerType: "touch",
      clientX: dbRect.left + 20,
      clientY: dbRect.top + dbRect.height * 0.8,
    });
    await expect.element(item("db")).toHaveAttribute("data-drop", "after");
    pointer("pointerup", dbEl, {
      pointerId: 8,
      pointerType: "touch",
      clientX: dbRect.left + 20,
      clientY: dbRect.top + dbRect.height * 0.8,
    });
    await expect
      .poll(names)
      .toEqual(["This computer", "Home", "db", "Add project", "web", "api", "ui"]);
  });

  it("cancels an active touch drag if contextmenu fires during long-press", async () => {
    await render(<StatefulTree initialHosts={[LOCAL, WEB, DB]} initialProjects={PROJECTS} />);
    const webEl = item("web").element();
    const dbEl = item("db").element();
    const webRect = webEl.getBoundingClientRect();
    const dbRect = dbEl.getBoundingClientRect();

    pointer("pointerdown", webEl, {
      pointerId: 9,
      pointerType: "touch",
      clientX: webRect.left + 20,
      clientY: webRect.top + 10,
    });
    await new Promise((resolve) => setTimeout(resolve, 260));
    pointer("pointermove", dbEl, {
      pointerId: 9,
      pointerType: "touch",
      clientX: dbRect.left + 20,
      clientY: dbRect.top + dbRect.height * 0.8,
    });
    await expect.element(item("db")).toHaveAttribute("data-drop", "after");

    webEl.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true }));
    await expect.element(item("db")).not.toHaveAttribute("data-drop");

    pointer("pointerup", dbEl, {
      pointerId: 9,
      pointerType: "touch",
      clientX: dbRect.left + 20,
      clientY: dbRect.top + dbRect.height * 0.8,
    });
    expect(names()).toEqual(["This computer", "Home", "web", "api", "ui", "db", "Add project"]);
  });

  it("does not toggle the source host when Escape cancels a drag before mouse release", async () => {
    await render(<StatefulTree initialHosts={[LOCAL, WEB, DB]} initialProjects={PROJECTS} />);
    const webEl = item("web").element();
    const dbEl = item("db").element();
    const webRect = webEl.getBoundingClientRect();
    const dbRect = dbEl.getBoundingClientRect();

    pointer("pointerdown", webEl, {
      clientX: webRect.left + 20,
      clientY: webRect.top + webRect.height / 2,
    });
    pointer("pointermove", dbEl, {
      clientX: dbRect.left + 20,
      clientY: dbRect.top + dbRect.height * 0.8,
    });
    await expect.element(item("db")).toHaveAttribute("data-drop", "after");

    // Cancel with Escape while the pointer button is still held, then release over the source row.
    await userEvent.keyboard("{Escape}");
    await expect.element(item("db")).not.toHaveAttribute("data-drop");
    pointer("pointerup", webEl, {
      clientX: webRect.left + 20,
      clientY: webRect.top + webRect.height / 2,
    });
    if (!(webEl instanceof HTMLElement)) throw new Error("missing host element");
    webEl.click();

    await expect.element(item("web")).toHaveAttribute("aria-expanded", "true");
    expect(names()).toEqual(["This computer", "Home", "web", "api", "ui", "db", "Add project"]);
  });

  it("does not steal focus back from an outside control if focus moved during an async Alt+Down", async () => {
    let resolveMove: ((outcome: MoveOutcome) => void) | undefined;
    const tree = new TreeState();
    await render(
      <div>
        <input aria-label="Outside search" />
        <div style={{ width: 280, height: 600, display: "flex", flexDirection: "column" }}>
          <HostTree
            hosts={[LOCAL, WEB, DB]}
            projects={PROJECTS}
            tabs={[]}
            tree={tree}
            activeTab={undefined}
            selectedProject={undefined}
            localOs="Linux"
            titleOf={() => undefined}
            onSelectProject={() => {}}
            onActivateTab={() => {}}
            onNewTerminal={() => {}}
            onAddProject={() => {}}
            onStepHost={() =>
              new Promise<MoveOutcome>((resolve) => {
                resolveMove = resolve;
              })
            }
            renderHostMenu={(_host, props) => <Menu {...props} items={[]} />}
          />
        </div>
      </div>,
    );

    item("web").element().focus();
    await userEvent.keyboard("{Alt>}{ArrowDown}{/Alt}");
    const outside = page.getByLabelText("Outside search").element();
    if (!(outside instanceof HTMLElement)) throw new Error("missing input");
    outside.focus();
    expect(document.activeElement).toBe(outside);

    resolveMove?.({ index: 1, total: 2 });
    await expect
      .element(
        page
          .getByRole("tree")
          .element()
          .parentElement?.querySelector<HTMLElement>('[aria-live="polite"]') ?? null,
      )
      .toHaveTextContent("Moved web to position 3 of 3");
    expect(document.activeElement).toBe(outside);
  });

  it("does not pull focus back when the user navigates to another row during an async Alt+Down", async () => {
    let resolveMove: ((outcome: MoveOutcome) => void) | undefined;
    const tree = new TreeState();
    await render(
      <div style={{ width: 280, height: 600, display: "flex", flexDirection: "column" }}>
        <HostTree
          hosts={[LOCAL, WEB, DB]}
          projects={PROJECTS}
          tabs={[]}
          tree={tree}
          activeTab={undefined}
          selectedProject={undefined}
          localOs="Linux"
          titleOf={() => undefined}
          onSelectProject={() => {}}
          onActivateTab={() => {}}
          onNewTerminal={() => {}}
          onAddProject={() => {}}
          onStepHost={() =>
            new Promise<MoveOutcome>((resolve) => {
              resolveMove = resolve;
            })
          }
          renderHostMenu={(_host, props) => <Menu {...props} items={[]} />}
        />
      </div>,
    );

    item("web").element().focus();
    await userEvent.keyboard("{Alt>}{ArrowDown}{/Alt}");
    // Navigate to another row inside the tree while the move save is still pending.
    await userEvent.keyboard("{ArrowDown}");
    await expect.element(item("api")).toHaveFocus();

    resolveMove?.({ index: 1, total: 2 });
    await expect
      .element(
        page
          .getByRole("tree")
          .element()
          .parentElement?.querySelector<HTMLElement>('[aria-live="polite"]') ?? null,
      )
      .toHaveTextContent("Moved web to position 3 of 3");
    await expect.element(item("api")).toHaveFocus();
  });

  it("hit-tests release coordinates after wheel-scrolling without moving the pointer", async () => {
    const manyHosts: HostNode[] = [
      LOCAL,
      ...Array.from({ length: 12 }, (_, i): HostNode => {
        const id = `h-${i + 1}`;
        const label = `host-${i + 1}`;
        return { id, label, guarded: false, saved: savedView(id, `${label}.test`, "ops") };
      }),
    ];
    await render(<StatefulTree initialHosts={manyHosts} initialProjects={[]} boxHeight={240} />);

    const scroller = page.getByRole("tree").element().parentElement;
    if (!scroller) throw new Error("missing tree scroll container");
    expect(scroller.scrollHeight).toBeGreaterThan(scroller.clientHeight);

    const firstEl = item("host-1").element();
    const secondEl = item("host-2").element();
    const firstRect = firstEl.getBoundingClientRect();
    const secondRect = secondEl.getBoundingClientRect();
    const x = secondRect.left + 30;
    const y = secondRect.top + secondRect.height * 0.8;

    pointer("pointerdown", firstEl, {
      clientX: firstRect.left + 30,
      clientY: firstRect.top + firstRect.height / 2,
    });
    // Move pointer onto host-2 (away from auto-scroll edges).
    pointer("pointermove", secondEl, { clientX: x, clientY: y });
    await expect.element(item("host-2")).toHaveAttribute("data-drop", "after");

    // Scroll host-6 directly under the stationary pointer, then release without moving.
    const sixthEl = item("host-6").element();
    scroller.scrollTop += sixthEl.getBoundingClientRect().top - secondRect.top;
    const underRelease = document.elementFromPoint(x, y)?.closest<HTMLElement>('[role="treeitem"]');
    expect(underRelease?.getAttribute("aria-label")).toBe("host-6");

    pointer("pointerup", scroller, { clientX: x, clientY: y });
    await expect
      .poll(() => {
        const order = names().filter((n): n is string => Boolean(n?.startsWith("host-")));
        return order.indexOf("host-1") === order.indexOf("host-6") + 1;
      })
      .toBe(true);
  });

  it("draws the after-drop line on the hovered host row even when its last child is offscreen", async () => {
    const manyProjects = Array.from({ length: 12 }, (_, i) =>
      project(`p-${i + 1}`, "db", { name: `proj-${i + 1}`, order: i }),
    );
    await render(
      <StatefulTree
        initialHosts={[LOCAL, WEB, DB]}
        initialProjects={[PROJECTS[0]!, ...manyProjects]}
        boxHeight={220}
      />,
    );

    const scroller = page.getByRole("tree").element().parentElement;
    if (!scroller) throw new Error("missing tree scroll container");
    const scrollerRect = scroller.getBoundingClientRect();
    const lastChildRect = item("proj-12").element().getBoundingClientRect();
    // Confirm the expanded host's last child is offscreen below the scroll viewport.
    expect(lastChildRect.top).toBeGreaterThan(scrollerRect.bottom);

    const webEl = item("web").element();
    const dbEl = item("db").element();
    const webRect = webEl.getBoundingClientRect();
    const dbRect = dbEl.getBoundingClientRect();
    const x = dbRect.left + 20;
    const y = dbRect.top + dbRect.height * 0.8;

    pointer("pointerdown", webEl, {
      clientX: webRect.left + 20,
      clientY: webRect.top + webRect.height / 2,
    });
    pointer("pointermove", dbEl, { clientX: x, clientY: y });

    // The 2px drop line is drawn visibly beneath the hovered host row (in viewport), not offscreen.
    await expect.element(item("db")).toHaveAttribute("data-drop", "after");
    expect(dbRect.bottom).toBeLessThanOrEqual(scrollerRect.bottom);
    expect(getComputedStyle(dbEl).boxShadow).toContain(probe("--tm-muted"));

    pointer("pointerup", dbEl, { clientX: x, clientY: y });
    await expect
      .poll(() => {
        const list = names();
        return list.indexOf("web") > list.indexOf("proj-12");
      })
      .toBe(true);
  });
});
