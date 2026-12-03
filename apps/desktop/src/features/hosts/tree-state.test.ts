// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { fakeLayout } from "@/ipc/fake-layout.ts";
import { MAX_FLIPPED, type OpenBranchesSpec } from "@/ipc/index.ts";

import { TreeState, hostKey, projectKey } from "./tree-state.ts";

const noop = () => {};

describe("TreeState", () => {
  it("starts with hosts open and tab lists closed", () => {
    const tree = new TreeState();
    expect(tree.isOpen(hostKey(null))).toBe(true);
    expect(tree.isOpen(hostKey("web"))).toBe(true);
    expect(tree.isOpen(projectKey("api"))).toBe(false);
  });

  it("toggles one branch and leaves the others", () => {
    const tree = new TreeState();
    tree.toggle(hostKey("web"));
    tree.toggle(projectKey("api"));
    expect(tree.isOpen(hostKey("web"))).toBe(false);
    expect(tree.isOpen(hostKey("db"))).toBe(true);
    expect(tree.isOpen(projectKey("api"))).toBe(true);
    expect(tree.isOpen(projectKey("ui"))).toBe(false);
  });

  it("gives a new snapshot on a change and the same one otherwise", () => {
    const tree = new TreeState();
    const before = tree.getSnapshot();
    tree.setOpen(hostKey("web"), true);
    expect(tree.getSnapshot()).toBe(before);
    tree.setOpen(hostKey("web"), false);
    expect(tree.getSnapshot()).not.toBe(before);
    expect(tree.getSnapshot().isOpen(hostKey("web"))).toBe(false);
  });

  it("collapses and expands everything by its defaults, keeping no node", async () => {
    const layout = fakeLayout();
    const tree = new TreeState(layout);
    tree.toggle(projectKey("api"));
    tree.toggle(hostKey("db"));
    tree.collapseAll();
    await tree.settled();
    expect(await layout.openBranches()).toEqual({
      hostsOpen: false,
      projectsOpen: false,
      flipped: [],
    });
    expect(tree.isOpen(hostKey("web"))).toBe(false);
    expect(tree.isOpen(projectKey("api"))).toBe(false);
    tree.expandAll();
    await tree.settled();
    expect(await layout.openBranches()).toEqual({
      hostsOpen: true,
      projectsOpen: true,
      flipped: [],
    });
    expect(tree.isOpen(projectKey("anything"))).toBe(true);
  });

  it("reveals exactly the host and the project of a tab", () => {
    const tree = new TreeState();
    tree.collapseAll();
    const heard: string[] = [];
    tree.onReveal((tab) => heard.push(tab));
    tree.reveal("web", "api", "t2");
    expect(tree.isOpen(hostKey("web"))).toBe(true);
    expect(tree.isOpen(projectKey("api"))).toBe(true);
    expect(tree.isOpen(hostKey(null))).toBe(false);
    expect(tree.isOpen(hostKey("db"))).toBe(false);
    expect(tree.isOpen(projectKey("ui"))).toBe(false);
    expect(heard).toEqual(["t2"]);
  });

  it("saves every change in order and loads it back", async () => {
    const layout = fakeLayout();
    const tree = new TreeState(layout);
    tree.toggle(hostKey(null));
    tree.toggle(projectKey("api"));
    await tree.settled();
    expect(layout.saves).toBe(2);
    const again = new TreeState(layout);
    await again.load();
    expect(again.isOpen(hostKey(null))).toBe(false);
    expect(again.isOpen(projectKey("api"))).toBe(true);
    expect(again.isOpen(hostKey("web"))).toBe(true);
  });

  it("keeps at most the cap of flipped nodes, dropping the oldest", async () => {
    const layout = fakeLayout();
    const tree = new TreeState(layout);
    for (let i = 0; i <= MAX_FLIPPED; i++) tree.toggle(projectKey(`p${i}`));
    await tree.settled();
    const saved = await layout.openBranches();
    expect(saved.flipped).toHaveLength(MAX_FLIPPED);
    expect(tree.isOpen(projectKey("p0"))).toBe(false);
    expect(tree.isOpen(projectKey("p1"))).toBe(true);
    expect(tree.isOpen(projectKey(`p${MAX_FLIPPED}`))).toBe(true);
  });

  it("applies the changes made while the saved state loads on top of it, and saves both", async () => {
    const layout = fakeLayout();
    await layout.saveOpenBranches({
      hostsOpen: true,
      projectsOpen: false,
      flipped: [
        { kind: "project", id: "api" },
        { kind: "host", id: "db" },
      ],
    });
    const tree = new TreeState(layout);
    const loading = tree.load();
    tree.toggle(hostKey("web"));
    // The saved state closed db; closing it again while loading changes nothing.
    tree.setOpen(hostKey("db"), false);
    await loading;
    expect(tree.isOpen(hostKey("web"))).toBe(false);
    expect(tree.isOpen(projectKey("api"))).toBe(true);
    expect(tree.isOpen(hostKey("db"))).toBe(false);
    await tree.settled();
    const again = new TreeState(layout);
    await again.load();
    expect(again.isOpen(hostKey("web"))).toBe(false);
    expect(again.isOpen(projectKey("api"))).toBe(true);
  });

  it("applies a Collapse all made while loading over the saved flips", async () => {
    const layout = fakeLayout();
    await layout.saveOpenBranches({
      hostsOpen: true,
      projectsOpen: false,
      flipped: [{ kind: "project", id: "api" }],
    });
    const tree = new TreeState(layout);
    const loading = tree.load();
    tree.collapseAll();
    tree.toggle(projectKey("ui"));
    await loading;
    expect(tree.isOpen(hostKey("web"))).toBe(false);
    expect(tree.isOpen(projectKey("api"))).toBe(false);
    expect(tree.isOpen(projectKey("ui"))).toBe(true);
  });

  it("moves a node flipped again to the newest end of the cap", async () => {
    const layout = fakeLayout();
    const tree = new TreeState(layout);
    for (let i = 0; i < MAX_FLIPPED; i++) tree.toggle(projectKey(`p${i}`));
    // p0 is the oldest; closing and opening it again makes it the newest.
    tree.toggle(projectKey("p0"));
    tree.toggle(projectKey("p0"));
    tree.toggle(projectKey("extra"));
    expect(tree.isOpen(projectKey("p0"))).toBe(true);
    expect(tree.isOpen(projectKey("p1"))).toBe(false);
    expect(tree.isOpen(projectKey("extra"))).toBe(true);
    await tree.settled();
    // The dropped node reads back as its default.
    const again = new TreeState(layout);
    await again.load();
    expect(again.isOpen(projectKey("p1"))).toBe(false);
    expect(again.isOpen(projectKey("p0"))).toBe(true);
    expect(again.isOpen(projectKey("p2"))).toBe(true);
  });

  it("keeps a revealed host open when the cap drops the oldest flip", async () => {
    const layout = fakeLayout();
    const tree = new TreeState(layout);
    tree.collapseAll();
    // web, the active tab's host, is the oldest of a full set of open hosts.
    tree.toggle(hostKey("web"));
    for (let i = 1; i < MAX_FLIPPED; i++) tree.toggle(hostKey(`h${i}`));
    tree.reveal("web", "api", "t1");
    expect(tree.isOpen(hostKey("web"))).toBe(true);
    expect(tree.isOpen(projectKey("api"))).toBe(true);
    expect(tree.isOpen(hostKey("h1"))).toBe(false);
    await tree.settled();
    const saved = await layout.openBranches();
    expect(saved.flipped).toHaveLength(MAX_FLIPPED);
    expect(saved.flipped.slice(-2)).toEqual([
      { kind: "host", id: "web" },
      { kind: "project", id: "api" },
    ]);
  });

  it("keeps a revealed host open through the cap when the reveal replays after a load", async () => {
    const layout = fakeLayout();
    const flipped: OpenBranchesSpec["flipped"] = [{ kind: "host", id: "web" }];
    for (let i = 1; i < MAX_FLIPPED; i++) flipped.push({ kind: "host", id: `h${i}` });
    await layout.saveOpenBranches({ hostsOpen: false, projectsOpen: false, flipped });
    const tree = new TreeState(layout);
    const loading = tree.load();
    tree.reveal("web", "api");
    await loading;
    expect(tree.isOpen(hostKey("web"))).toBe(true);
    expect(tree.isOpen(projectKey("api"))).toBe(true);
    expect(tree.isOpen(hostKey("h1"))).toBe(false);
  });

  it("reveals only the host of a tab outside a listed project", async () => {
    const layout = fakeLayout();
    const tree = new TreeState(layout);
    tree.collapseAll();
    tree.reveal("web", undefined, "t2");
    expect(tree.isOpen(hostKey("web"))).toBe(true);
    await tree.settled();
    expect((await layout.openBranches()).flipped).toEqual([{ kind: "host", id: "web" }]);
  });

  it("reports a run of failing saves once, and again after a save succeeded", async () => {
    const layout = fakeLayout();
    const errors: string[] = [];
    const tree = new TreeState(layout, (message) => errors.push(message));
    layout.fail(true);
    tree.toggle(hostKey("web"));
    tree.toggle(hostKey("db"));
    tree.toggle(hostKey("web"));
    await tree.settled();
    expect(errors).toHaveLength(1);
    layout.fail(false);
    tree.toggle(hostKey("db"));
    await tree.settled();
    layout.fail(true);
    tree.toggle(hostKey("db"));
    await tree.settled();
    expect(errors).toHaveLength(2);
  });

  it("says when the state cannot be read or saved and keeps working", async () => {
    const layout = fakeLayout();
    const errors: string[] = [];
    const tree = new TreeState(layout, (message) => errors.push(message));
    layout.fail(true);
    await tree.load();
    tree.toggle(hostKey("web"));
    await tree.settled();
    expect(tree.isOpen(hostKey("web"))).toBe(false);
    expect(errors).toEqual([
      "The open hosts and projects could not be read: state.db could not be opened",
      "The open hosts and projects could not be saved: state.db could not be opened",
    ]);
  });
  it("calls a reveal listener once when it subscribes again while it runs", () => {
    const tree = new TreeState();
    const heard: string[] = [];
    let stop: () => void = noop;
    const listen = (tabId: string) => {
      heard.push(tabId);
      // As a render does: drop the subscription and take a new one.
      stop();
      stop = tree.onReveal(listen);
    };
    stop = tree.onReveal(listen);
    tree.reveal("web", "api", "t1");
    expect(heard).toEqual(["t1"]);
  });

  it("keeps a reveal or a toggle made while loading that matches the defaults", async () => {
    const layout = fakeLayout();
    await layout.saveOpenBranches({
      hostsOpen: true,
      projectsOpen: false,
      flipped: [
        { kind: "host", id: "web" },
        { kind: "host", id: "db" },
      ],
    });
    const tree = new TreeState(layout);
    const loading = tree.load();
    // The defaults have both hosts open already; the saved state has them closed.
    tree.reveal("web", "api");
    tree.setOpen(hostKey("db"), true);
    await loading;
    expect(tree.isOpen(hostKey("web"))).toBe(true);
    expect(tree.isOpen(projectKey("api"))).toBe(true);
    expect(tree.isOpen(hostKey("db"))).toBe(true);
    await tree.settled();
    const again = new TreeState(layout);
    await again.load();
    expect(again.isOpen(hostKey("web"))).toBe(true);
    expect(again.isOpen(hostKey("db"))).toBe(true);
  });

  it("saves nothing while loading, then once on top of what the load read", async () => {
    const layout = fakeLayout();
    await layout.saveOpenBranches({
      hostsOpen: true,
      projectsOpen: false,
      flipped: [{ kind: "project", id: "api" }],
    });
    const saves: OpenBranchesSpec[] = [];
    let release: () => void = noop;
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    const tree = new TreeState({
      ...layout,
      async openBranches() {
        await held;
        return layout.openBranches();
      },
      async saveOpenBranches(spec) {
        saves.push(spec);
        return layout.saveOpenBranches(spec);
      },
    });
    const loading = tree.load();
    tree.toggle(hostKey("web"));
    await tree.settled();
    expect(saves).toEqual([]);
    release();
    await loading;
    await tree.settled();
    expect(saves).toEqual([
      {
        hostsOpen: true,
        projectsOpen: false,
        flipped: [
          { kind: "project", id: "api" },
          { kind: "host", id: "web" },
        ],
      },
    ]);
  });

  it("saves the changes made while a failed load ran", async () => {
    const layout = fakeLayout();
    const tree = new TreeState(layout);
    layout.fail(true);
    const loading = tree.load();
    tree.toggle(hostKey("web"));
    layout.fail(false);
    await loading;
    await tree.settled();
    expect((await layout.openBranches()).flipped).toEqual([{ kind: "host", id: "web" }]);
  });
});
