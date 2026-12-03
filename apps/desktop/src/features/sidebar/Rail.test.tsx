// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import type { CSSProperties } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { AppShell } from "@/app/shell.ts";
import { tooltipText } from "@/design/Tooltip.tsx";
import { fakeSessionsOver } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeLayout } from "@/ipc/fake-layout.ts";
import { type FakeProjects, fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import type { HostView, HostsClient, ProjectView, ProjectsClient } from "@/ipc/index.ts";

import { NO_AGENTS, Rail } from "./Rail.tsx";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

interface Setup {
  app: AppShell;
  hosts: HostsClient;
  projects: FakeProjects;
  api: ProjectView;
  web: HostView;
}

/** This computer with Home and one tab; web with project api; alpha with no project. */
async function setup(
  options: { list?: ProjectsClient["list"]; load?: boolean } = {},
): Promise<Setup> {
  const hosts = fakeHosts();
  await hosts.saveHost({ label: "web", address: "web.test", tags: [] });
  await hosts.saveHost({ label: "alpha", address: "alpha.test", tags: [] });
  const saved = (await hosts.list()).hosts.find((host) => host.label === "web");
  if (!saved) throw new Error("no host");
  let hostIds = (): string[] => [saved.id];
  const projects = fakeProjects({
    home: "/home/me",
    folders: [
      { host: null, path: "/home/me" },
      { host: saved.id, path: "/srv/api" },
    ],
    hosts: () => hostIds(),
  });
  const { added: api } = await projects.add({ host: saved.id, path: "/srv/api", name: "api" });
  const sessions = fakeSessionsOver(projects);
  const app = new AppShell({
    sessions,
    projects: options.list ? { ...projects, list: options.list } : projects,
    hosts,
    layout: fakeLayout(),
    vault: fakeVault(),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  hostIds = () => app.hosts.getSnapshot().view.hosts.map((host) => host.id);
  shells.push(app);
  await app.hosts.load();
  await app.restoreWorkspace(fakeWorkspace());
  if (options.load !== false) await Promise.all([app.projects.load(), app.tree.load()]);
  return { app, hosts, projects, api, web: saved };
}

async function show(app: AppShell, style: CSSProperties = {}) {
  return render(
    <div style={{ width: 60, height: 640, display: "flex", ...style }}>
      <Rail shell={app} toggleChord="Ctrl+Shift+H" />
    </div>,
  );
}

const rail = () => page.getByRole("navigation", { name: "Hosts (collapsed)" });
const hostButtons = () =>
  rail()
    .getByRole("list", { name: "Hosts with projects" })
    .getByRole("button")
    .elements()
    .map(html);
const tabbable = () => hostButtons().filter((el) => el.tabIndex === 0);
const hostNames = () => hostButtons().map((el) => el.getAttribute("aria-label"));
const hostButton = (name: string) => {
  const found = hostButtons().find((el) => el.getAttribute("aria-label")?.startsWith(`${name},`));
  if (!found) throw new Error(`no rail button for ${name}`);
  return found;
};
const flyout = (host: string) => page.getByRole("dialog", { name: `${host} projects and tabs` });
const flyoutEl = () => document.querySelector<HTMLElement>("dialog.tm-flyout");
/** The open flyout's box once its opening animation is over. */
async function flyoutBox(): Promise<DOMRect> {
  const el = flyoutEl();
  if (!el) throw new Error("no flyout");
  await Promise.all(el.getAnimations().map((a) => a.finished));
  return el.getBoundingClientRect();
}
function html(el: Element): HTMLElement {
  if (!(el instanceof HTMLElement)) throw new Error("not an HTML element");
  return el;
}
const focusedLabel = () => document.activeElement?.textContent ?? "";

describe("Rail", () => {
  it("lists its buttons top to bottom, with a button per host that has projects", async () => {
    const { app } = await setup();
    await show(app);
    const names = rail()
      .getByRole("button")
      .elements()
      .map((el) => el.getAttribute("aria-label"));
    expect(names).toEqual([
      "Expand sidebar",
      "Search commands",
      "This computer, local",
      "web, me@web.test, status unknown",
      "Agents",
      "Host tools",
      "Settings",
      "Add host",
    ]);
    // alpha has no project and no tab, so it has no button.
    expect(hostNames()).not.toContain(expect.stringContaining("alpha"));
  });

  it("names each host button with the host, where it connects and its state, also as its tooltip", async () => {
    const { app } = await setup();
    await show(app);
    for (const button of hostButtons()) {
      expect(button.getAttribute("aria-haspopup")).toBe("dialog");
      expect(button.getAttribute("aria-expanded")).toBe("false");
      expect(tooltipText(button)).toBe(button.getAttribute("aria-label"));
    }
    // The name under the icon is for the eye; the label already says it.
    expect(hostButton("web").querySelector(".tm-rail-name")?.getAttribute("aria-hidden")).toBe(
      "true",
    );
    // The host of the shown tab is marked current.
    expect(hostButton("This computer").getAttribute("aria-current")).toBe("true");
    expect(hostButton("web").getAttribute("aria-current")).toBeNull();
  });

  it("keeps Agents off with the reason, until the Agents list exists", async () => {
    const { app } = await setup();
    await show(app);
    const agents = html(rail().getByRole("button", { name: "Agents" }).element());
    expect(agents.getAttribute("aria-disabled") ?? agents.hasAttribute("disabled")).toBeTruthy();
    expect(tooltipText(agents)).toBe(`Agents. ${NO_AGENTS}`);
  });

  it("is one Tab stop over its hosts, moved through with Up, Down, Home and End", async () => {
    const { app } = await setup();
    await show(app);
    expect(tabbable()).toEqual([hostButton("This computer")]);
    hostButton("This computer").focus();
    await userEvent.keyboard("{ArrowDown}");
    expect(document.activeElement).toBe(hostButton("web"));
    expect(tabbable()).toEqual([hostButton("web")]);
    await userEvent.keyboard("{ArrowDown}");
    expect(document.activeElement).toBe(hostButton("This computer"));
    await userEvent.keyboard("{End}");
    expect(document.activeElement).toBe(hostButton("web"));
    await userEvent.keyboard("{Home}");
    expect(document.activeElement).toBe(hostButton("This computer"));
    await userEvent.keyboard("{ArrowUp}");
    expect(document.activeElement).toBe(hostButton("web"));
  });

  it("opens a host's flyout beside its button and gives the button focus back on Escape", async () => {
    const { app } = await setup();
    await show(app);
    const web = hostButton("web");
    await userEvent.click(web);
    await expect.element(flyout("web")).toBeVisible();
    expect(web.getAttribute("aria-expanded")).toBe("true");
    const box = await flyoutBox();
    expect(box.left).toBe(web.getBoundingClientRect().right + 6);
    expect(box.width).toBe(280);
    // Focus starts on the first row.
    expect(focusedLabel()).toContain("api");
    await userEvent.keyboard("{Escape}");
    expect(flyoutEl()).toBeNull();
    expect(document.activeElement).toBe(web);
    expect(web.getAttribute("aria-expanded")).toBe("false");
  });

  it("keeps a flyout inside the window when its button sits near the bottom", async () => {
    const { app } = await setup();
    const top = window.innerHeight - 200;
    await show(app, { position: "fixed", left: 0, top });
    const web = hostButton("web");
    await userEvent.click(web);
    await expect.element(flyout("web")).toBeVisible();
    const box = await flyoutBox();
    // Beside its button it would run off the window; it is moved up instead.
    expect(web.getBoundingClientRect().top + box.height).toBeGreaterThan(window.innerHeight - 8);
    expect(box.bottom).toBeLessThanOrEqual(window.innerHeight - 8 + 0.5);
    expect(box.top).toBeGreaterThanOrEqual(8);
  });

  it("closes on a press outside, and a second click on its button closes it", async () => {
    const { app } = await setup();
    await show(app);
    await userEvent.click(hostButton("web"));
    await expect.element(flyout("web")).toBeVisible();
    document.body.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
    await vi.waitFor(() => expect(flyoutEl()).toBeNull());
    await userEvent.click(hostButton("web"));
    await expect.element(flyout("web")).toBeVisible();
    await userEvent.click(hostButton("web"));
    await vi.waitFor(() => expect(flyoutEl()).toBeNull());
    expect(hostButton("web").getAttribute("aria-expanded")).toBe("false");
  });

  it("shows the picked tab and closes, as the tree does", async () => {
    const { app, api } = await setup();
    const home = app.workspace.activeTab?.id;
    app.newTerminalIn(api);
    const apiTab = app.workspace.activeTab?.id;
    expect(apiTab).not.toBe(home);
    app.showTab(home!);
    await show(app);
    await userEvent.click(hostButton("web"));
    await expect.element(flyout("web")).toBeVisible();
    // Up and Down move through the rows; Tab stays inside.
    expect(focusedLabel()).toContain("api");
    await userEvent.keyboard("{ArrowDown}");
    const tabRow = document.activeElement;
    expect(tabRow?.closest(".tm-flyout")).not.toBeNull();
    expect(tabRow?.textContent).not.toContain("api");
    await userEvent.keyboard("{Tab}");
    expect(document.activeElement?.closest(".tm-flyout")).not.toBeNull();
    if (!tabRow) throw new Error("no tab row");
    await userEvent.click(html(tabRow));
    expect(app.workspace.activeTab?.id).toBe(apiTab);
    await vi.waitFor(() => expect(flyoutEl()).toBeNull());
    await vi.waitFor(() => expect(hostButton("web").getAttribute("aria-current")).toBe("true"));
    // Open again: focus starts on the shown tab.
    await userEvent.click(hostButton("web"));
    await expect.element(flyout("web")).toBeVisible();
    expect(document.activeElement?.getAttribute("aria-current")).toBe("true");
    expect(document.activeElement?.textContent).not.toContain("api");
  });

  it("selects a picked project as the tree does, and keeps the keyboard on the rail", async () => {
    const { app, api } = await setup();
    const select = vi.spyOn(app, "selectProject");
    await show(app);
    await userEvent.click(hostButton("web"));
    await expect.element(flyout("web")).toBeVisible();
    await userEvent.keyboard("{Enter}");
    expect(select).toHaveBeenCalledWith(api);
    expect(app.getState().pickedProject).toBe(api.id);
    expect(app.workspace.activeTab).toBeUndefined();
    await vi.waitFor(() => expect(flyoutEl()).toBeNull());
    // api has no tab to focus, so its button keeps the keyboard.
    expect(document.activeElement).toBe(hostButton("web"));
    expect(hostButton("web").getAttribute("aria-current")).toBe("true");
  });

  it("pins the tree from the flyout", async () => {
    const { app } = await setup();
    app.setSidebar({ form: "rail", width: 300 });
    await show(app);
    await userEvent.click(hostButton("web"));
    await userEvent.click(flyout("web").getByRole("button", { name: "Pin sidebar open" }));
    expect(app.getState().sidebar).toEqual({ form: "tree", width: 300 });
    await vi.waitFor(() => expect(flyoutEl()).toBeNull());
  });

  it("follows the hosts and projects as they change while a flyout is open", async () => {
    const { app, hosts, projects, api } = await setup();
    await show(app);
    await userEvent.click(hostButton("web"));
    await expect.element(flyout("web")).toBeVisible();
    await projects.rename(api.id, "api-v2");
    await app.projects.load();
    await expect
      .element(flyout("web").getByRole("button", { name: "api-v2", exact: true }))
      .toBeVisible();
    await hosts.saveHost({ label: "beta", address: "beta.test", tags: [] });
    await app.hosts.load();
    await expect.element(flyout("web")).toBeVisible();
    expect(hostNames()).toEqual(["This computer, local", "web, me@web.test, status unknown"]);
  });

  it("closes the flyout of a deleted host that leaves the rail, and focus goes to the first host", async () => {
    const { app, hosts, web } = await setup();
    await show(app);
    await userEvent.click(hostButton("web"));
    await expect.element(flyout("web")).toBeVisible();
    expect(document.activeElement?.closest(".tm-flyout")).not.toBeNull();
    await hosts.deleteHost(web.id);
    await app.hosts.load();
    await vi.waitFor(() => expect(flyoutEl()).toBeNull());
    expect(hostNames()).toEqual(["This computer, local"]);
    expect(document.activeElement).toBe(hostButton("This computer"));
  });

  it("keeps the flyout of a deleted host that still holds a tab, and says it was deleted", async () => {
    const { app, hosts, web } = await setup();
    const saved = app.hosts.getSnapshot().view.hosts.find((host) => host.id === web.id)!;
    app.connectHost(saved);
    await show(app);
    await userEvent.click(hostButton("web"));
    await expect.element(flyout("web")).toBeVisible();
    await hosts.deleteHost(web.id);
    await app.hosts.load();
    await expect.element(flyout("web").getByText("This saved host was deleted")).toBeVisible();
    expect(hostButton("web").getAttribute("aria-label")).toBe("web, This saved host was deleted");
    expect(hostButton("web").dataset["status"]).toBe("gone");
  });

  it("says the projects are loading", async () => {
    const { app } = await setup({ list: () => new Promise(() => {}), load: false });
    void app.projects.load();
    await show(app);
    await expect.element(rail().getByRole("status")).toHaveTextContent("Projects are loading");
  });

  it("says the projects failed, offers Retry, and says so in a flyout", async () => {
    let fail = true;
    const { app, projects } = await setup({
      list: () => (fail ? Promise.reject(new Error("disk full")) : projects.list()),
    });
    await app.projects.load();
    await show(app);
    const retry = rail().getByRole("button", {
      name: /^Projects are unavailable: .*disk full.*Retry$/u,
    });
    await expect.element(retry).toBeVisible();
    await userEvent.click(hostButton("This computer"));
    const fly = flyout("This computer");
    await expect.element(fly).toBeVisible();
    expect(flyoutEl()?.querySelector("output")?.textContent).toBe(
      "Projects are unavailable: disk full",
    );
    // Home is always there, with the tab it holds.
    expect(focusedLabel()).toBe("Terminal");
    await userEvent.keyboard("{Escape}");
    fail = false;
    await userEvent.click(retry);
    await vi.waitFor(() => expect(hostNames()).toContain("web, me@web.test, status unknown"));
  });

  it("runs Expand, Search, Settings and Add host, and lists Host tools in a menu", async () => {
    const { app } = await setup();
    app.setSidebar({ form: "rail", width: 256 });
    // A window with a settings client, so Settings runs.
    vi.spyOn(app.settings, "available", "get").mockReturnValue(true);
    const run = vi.spyOn(app.commands, "run");
    await show(app);
    await userEvent.click(rail().getByRole("button", { name: "Expand sidebar" }));
    expect(app.getState().sidebar.form).toBe("tree");
    await userEvent.click(rail().getByRole("button", { name: "Search commands" }));
    expect(app.getState().paletteOpen).toBe(true);
    app.setPaletteOpen(false);
    await userEvent.click(rail().getByRole("button", { name: "Add host" }));
    expect(app.getState().addingHost).toBe(true);
    await userEvent.click(rail().getByRole("button", { name: "Settings" }));
    expect(run).toHaveBeenCalledWith("app.settings");
    const tools = rail().getByRole("button", { name: "Host tools" });
    await userEvent.click(tools);
    await expect.element(tools).toHaveAttribute("aria-expanded", "true");
    const menu = page.getByRole("menu", { name: "Host tools" });
    await expect.element(menu).toBeVisible();
    const expected = app.commands
      .list()
      .filter((command) => command.group === "Host tools")
      .map((command) => command.label);
    expect(expected.length).toBeGreaterThan(0);
    const items = menu
      .getByRole("menuitem")
      .elements()
      .map((el) => el.textContent ?? "");
    expect(items).toHaveLength(expected.length);
    for (const [i, label] of expected.entries()) expect(items[i]).toContain(label);
    await userEvent.keyboard("{Escape}");
    await expect.element(tools).toHaveAttribute("aria-expanded", "false");
  });

  it("hides the names under the icons when the setting is off", async () => {
    const { app } = await setup();
    vi.spyOn(app.settings, "railLabels", "get").mockReturnValue(false);
    await show(app);
    expect(rail().element().classList.contains("no-labels")).toBe(true);
  });

  it("shows hosts in saved order and keeps reorder disabled inside the rail flyout", async () => {
    const { app, hosts, projects, web } = await setup();
    await hosts.saveHost({ label: "zeta", address: "zeta.test", tags: [] });
    await app.hosts.load();
    const zeta = app.hosts.getSnapshot().view.hosts.find((h) => h.label === "zeta");
    if (!zeta) throw new Error("no zeta host");
    projects.setFolder({ host: zeta.id, path: "/srv/z-app" });
    projects.setFolder({ host: web.id, path: "/srv/ui" });
    await projects.add({ host: zeta.id, path: "/srv/z-app", name: "z-app" });
    await projects.add({ host: web.id, path: "/srv/ui", name: "ui" });
    await app.projects.load();

    await show(app);
    // zeta was added after web, so it sits right after This computer in the rail too.
    expect(hostNames()).toEqual([
      "This computer, local",
      "zeta, me@zeta.test, status unknown",
      "web, me@web.test, status unknown",
    ]);

    // Reordering web before zeta updates the rail order too.
    await app.hosts.moveHost(web.id, { kind: "afterLocal" });
    await expect
      .poll(hostNames)
      .toEqual([
        "This computer, local",
        "web, me@web.test, status unknown",
        "zeta, me@zeta.test, status unknown",
      ]);

    // Open web's flyout: Alt+Down does not reorder projects inside the flyout.
    await userEvent.click(hostButton("web"));
    const fly = flyout("web");
    await expect.element(fly).toBeVisible();
    const flyRows = () =>
      Array.from(fly.element().querySelectorAll<HTMLElement>("[data-flyout-row]")).map(
        (el) => el.textContent?.trim() ?? "",
      );
    expect(flyRows()).toEqual(["api", "ui"]);
    await userEvent.keyboard("{Alt>}{ArrowDown}{/Alt}");
    expect(flyRows()).toEqual(["api", "ui"]);
    expect(
      app.projects
        .getSnapshot()
        .projects.filter((p) => p.host === web.id)
        .map((p) => p.name),
    ).toEqual(["api", "ui"]);
  });
});
