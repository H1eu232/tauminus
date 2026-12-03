// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { Menu } from "@/design/Menu.tsx";

import { afterEach, describe, expect, it, vi } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import type { HostView, ProjectView } from "@/ipc/index.ts";

import type { HostNode, TabRef } from "./host-tree.ts";
import {
  HostTree,
  type HostTreeProps,
  NO_ADD_PROJECT,
  PLACE_LABEL,
  VIRTUAL_AT,
} from "./HostTree.tsx";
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
}

async function show(overrides: Partial<HostTreeProps> = {}) {
  const tree = overrides.tree ?? new TreeState();
  const calls: Calls = { selected: [], activated: [], newTerminal: [] };
  const screen = await render(
    <div style={{ width: 280, height: 600, display: "flex", flexDirection: "column" }}>
      <HostTree
        hosts={[LOCAL, WEB, DB]}
        projects={PROJECTS}
        tabs={TABS}
        tree={tree}
        tmuxTabs={new Set(["t2"])}
        activeTab="t1"
        selectedProject="home"
        localOs="Linux"
        titleOf={(id) => ({ subscribe: () => () => {}, title: `title ${id}`, defaultTitle: "" })}
        onSelectProject={(p) => calls.selected.push(p.id)}
        onActivateTab={(id) => calls.activated.push(id)}
        onNewTerminal={(p) => calls.newTerminal.push(p.id)}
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
    joinsTmux: false,
    tmuxTabs: false,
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
    await expect.element(add).toHaveAttribute("aria-disabled", "true");
    await expect.element(add).toHaveAccessibleDescription(NO_ADD_PROJECT);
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
    await show();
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
    await expect.element(addProject).toHaveAttribute("aria-disabled", "true");
    await expect.element(addProject).toHaveAccessibleDescription(NO_ADD_PROJECT);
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
    await show({ tabs, tmuxTabs: new Set(["t4"]) });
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
});
