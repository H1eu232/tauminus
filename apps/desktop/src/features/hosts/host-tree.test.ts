// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { ProjectView } from "@/ipc/index.ts";

import {
  type HostNode,
  type Row,
  type TabRef,
  firstVisible,
  indexTree,
  keyAction,
  revealOf,
  rowHeight,
  rowOffsets,
  treeRows,
  unlistedHosts,
} from "./host-tree.ts";
import { hostKey, projectKey } from "./tree-state.ts";

const LOCAL: HostNode = { id: null, label: "This computer", guarded: false, saved: undefined };
const WEB: HostNode = { id: "web", label: "web", guarded: true, saved: undefined };
const DB: HostNode = { id: "db", label: "db", guarded: false, saved: undefined };

function project(id: string, host: string | null, name = id): ProjectView {
  return {
    id,
    host,
    hostKnown: true,
    path: `/srv/${id}`,
    name,
    origin: { kind: "manual" },
    order: 0,
    home: id === "home",
  };
}

const PROJECTS = [project("home", null, "Home"), project("api", "web"), project("ui", "web")];
const TABS: TabRef[] = [
  { id: "t1", host: null, project: "home" },
  { id: "t2", host: "web", project: "api" },
  { id: "t3", host: "web", project: "api" },
];

const opened =
  (...keys: string[]) =>
  (key: string) =>
    key.startsWith("h:") || keys.includes(key);

const summary = (rows: readonly Row[]) => rows.map((r) => `${r.level}:${r.key}`);

describe("treeRows", () => {
  it("lists This computer first, projects under their host and tabs only under an open project", () => {
    const rows = treeRows([LOCAL, WEB, DB], indexTree(PROJECTS, TABS), opened("p:api"));
    expect(summary(rows)).toEqual([
      "1:h:",
      "2:p:home",
      "1:h:web",
      "2:p:api",
      "3:t:t2",
      "3:t:t3",
      "2:p:ui",
      "1:h:db",
      "2:a:db",
    ]);
  });

  it("hides a closed host's projects and tabs", () => {
    const rows = treeRows(
      [LOCAL, WEB],
      indexTree(PROJECTS, TABS),
      (key) => key === hostKey(null) || key === projectKey("api"),
    );
    expect(summary(rows)).toEqual(["1:h:", "2:p:home", "1:h:web"]);
  });

  it("shows Add project for a host with no project and New terminal for an open empty project", () => {
    const rows = treeRows([LOCAL, DB], indexTree(PROJECTS, []), opened("p:home"));
    expect(rows.map((r) => r.kind)).toEqual([
      "host",
      "project",
      "newTerminal",
      "host",
      "addProject",
    ]);
  });

  it("gives each row its place among its siblings and its parent", () => {
    const rows = treeRows([LOCAL, WEB], indexTree(PROJECTS, TABS), opened("p:api"));
    const api = rows.findIndex((r) => r.key === "p:api");
    expect(rows[api]).toMatchObject({ pos: 1, size: 2, parent: 2 });
    expect(rows[api + 2]).toMatchObject({ pos: 2, size: 2, parent: api });
    expect(rows[0]).toMatchObject({ pos: 1, size: 2, parent: -1 });
  });

  it("marks a project with a tmux tab", () => {
    const rows = treeRows([WEB], indexTree(PROJECTS, TABS), opened(), {
      tmuxTabs: new Set(["t3"]),
    });
    expect(rows.filter((r) => r.kind === "project").map((r) => [r.key, r.tmux])).toEqual([
      ["p:api", true],
      ["p:ui", false],
    ]);
  });

  it("puts a tab of a saved host's project under that host only", () => {
    // Same project id on two hosts: the tab follows its own host.
    const projects = [project("x", "web"), project("x", "db")];
    const tabs: TabRef[] = [{ id: "only", host: "db", project: "x" }];
    const rows = treeRows([WEB, DB], indexTree(projects, tabs), () => true);
    expect(summary(rows)).toEqual(["1:h:web", "2:p:x", "3:n:x", "1:h:db", "2:p:x", "3:t:only"]);
  });
});

describe("tabs outside a listed project", () => {
  const tabs: TabRef[] = [
    ...TABS,
    // Connected to web from its menu: no project on web.
    { id: "ssh", host: "web", project: null },
    // Its project was removed.
    { id: "gone", host: "web", project: "old" },
    { id: "local", host: null, project: "removed" },
  ];
  const index = indexTree(PROJECTS, tabs);

  it("shows them under their host in No project and Missing project, always open", () => {
    const rows = treeRows([LOCAL, WEB, DB], index, opened());
    expect(summary(rows)).toEqual([
      "1:h:",
      "2:p:home",
      "2:m:",
      "3:t:local",
      "1:h:web",
      "2:p:api",
      "2:p:ui",
      "2:x:web",
      "3:t:ssh",
      "2:m:web",
      "3:t:gone",
      "1:h:db",
      "2:a:db",
    ]);
    const web = rows.findIndex((r) => r.key === "h:web");
    expect(rows.filter((r) => r.parent === web).map((r) => [r.pos, r.size])).toEqual([
      [1, 4],
      [2, 4],
      [3, 4],
      [4, 4],
    ]);
    const place = rows.findIndex((r) => r.key === "x:web");
    expect(rows[place]).toMatchObject({ kind: "place", place: "none", open: true });
    expect(rows[place + 1]).toMatchObject({ parent: place, pos: 1, size: 1 });
  });

  it("keeps them under a closed project's host, and hides them only with the host", () => {
    const rows = treeRows([WEB], index, (key) => key !== hostKey("web"));
    expect(summary(rows)).toEqual(["1:h:web"]);
  });

  it("puts them under a host with no project next to Add project", () => {
    const rows = treeRows([DB], indexTree([], [{ id: "s", host: "db", project: null }]), opened());
    expect(summary(rows)).toEqual(["1:h:db", "2:a:db", "2:x:db", "3:t:s"]);
    expect(rows[1]).toMatchObject({ pos: 1, size: 2 });
  });

  it("leaves out Add project while the projects are not in", () => {
    const rows = treeRows([DB], indexTree([], []), opened(), { addProject: false });
    expect(summary(rows)).toEqual(["1:h:db"]);
  });

  it("moves into and out of a place with Right and Left, which never close it", () => {
    const rows = treeRows([WEB], index, opened());
    const place = rows.findIndex((r) => r.key === "x:web");
    expect(keyAction(rows, place, "ArrowRight")).toEqual({ kind: "focus", index: place + 1 });
    expect(keyAction(rows, place, "ArrowLeft")).toEqual({ kind: "focus", index: 0 });
  });

  it("reveals the project of a listed tab and only the host of the others", () => {
    expect(revealOf(index, { id: "t2", host: "web", project: "api" })).toEqual({
      host: "web",
      project: "api",
    });
    expect(revealOf(index, { id: "ssh", host: "web", project: null })).toEqual({
      host: "web",
      project: undefined,
    });
    expect(revealOf(index, { id: "gone", host: "web", project: "old" })).toEqual({
      host: "web",
      project: undefined,
    });
  });

  it("names the hosts that hold tabs but are not saved, once each", () => {
    const held: TabRef[] = [
      { id: "a", host: "lost", project: null },
      { id: "b", host: "web", project: null },
      { id: "c", host: "lost", project: "x" },
      { id: "d", host: null, project: "home" },
    ];
    expect(unlistedHosts(new Set(["web"]), held)).toEqual(["lost"]);
  });
});

describe("keyAction", () => {
  const rows = treeRows([LOCAL, WEB], indexTree(PROJECTS, TABS), opened("p:api"));
  const at = (key: string) => rows.findIndex((r) => r.key === key);

  it("moves with Up, Down, Home and End and stops at the ends", () => {
    expect(keyAction(rows, 0, "ArrowDown")).toEqual({ kind: "focus", index: 1 });
    expect(keyAction(rows, 0, "ArrowUp")).toEqual({ kind: "focus", index: 0 });
    expect(keyAction(rows, 3, "Home")).toEqual({ kind: "focus", index: 0 });
    expect(keyAction(rows, 0, "End")).toEqual({ kind: "focus", index: rows.length - 1 });
    expect(keyAction(rows, rows.length - 1, "ArrowDown")).toEqual({
      kind: "focus",
      index: rows.length - 1,
    });
  });

  it("opens a closed branch with Right, then moves into it", () => {
    expect(keyAction(rows, at("p:ui"), "ArrowRight")).toEqual({
      kind: "toggle",
      index: at("p:ui"),
    });
    expect(keyAction(rows, at("p:api"), "ArrowRight")).toEqual({
      kind: "focus",
      index: at("t:t2"),
    });
    expect(keyAction(rows, at("t:t2"), "ArrowRight")).toBeUndefined();
  });

  it("closes an open branch with Left, else moves to the parent", () => {
    expect(keyAction(rows, at("p:api"), "ArrowLeft")).toEqual({
      kind: "toggle",
      index: at("p:api"),
    });
    expect(keyAction(rows, at("t:t3"), "ArrowLeft")).toEqual({ kind: "focus", index: at("p:api") });
    expect(keyAction(rows, at("p:ui"), "ArrowLeft")).toEqual({ kind: "focus", index: at("h:web") });
    expect(keyAction(rows, at("h:web"), "ArrowLeft")).toEqual({
      kind: "toggle",
      index: at("h:web"),
    });
  });

  it("acts on Enter and Space and ignores other keys", () => {
    expect(keyAction(rows, 2, "Enter")).toEqual({ kind: "activate", index: 2 });
    expect(keyAction(rows, 2, " ")).toEqual({ kind: "activate", index: 2 });
    expect(keyAction(rows, 2, "a")).toBeUndefined();
    expect(keyAction(rows, -1, "ArrowDown")).toBeUndefined();
  });
});

describe("virtual rows", () => {
  it("finds the first row in view by its offset", () => {
    const rows = treeRows([LOCAL, WEB], indexTree(PROJECTS, TABS), opened("p:api"));
    const offsets = rowOffsets(rows);
    // host 32, project 30, tab 28.
    expect(offsets.slice(0, 4)).toEqual([0, 32, 62, 94]);
    expect(firstVisible(offsets, 0)).toBe(0);
    expect(firstVisible(offsets, 31)).toBe(0);
    expect(firstVisible(offsets, 32)).toBe(1);
    expect(firstVisible(offsets, 93)).toBe(2);
    expect(firstVisible(offsets, 1e9)).toBe(rows.length - 1);
  });

  it("gives every row the height of its level, as the rows draw it", () => {
    const rows = treeRows([LOCAL, DB], indexTree(PROJECTS, TABS), opened("p:home"));
    expect(rows.map((r) => `${r.kind}:${rowHeight(r)}`)).toEqual([
      "host:32",
      "project:30",
      "tab:28",
      "host:32",
      "addProject:30",
    ]);
    expect(rows.every((r) => rowHeight(r, true) === 44)).toBe(true);
  });

  it("agrees with a linear scan on every offset", () => {
    const rows = treeRows(
      Array.from({ length: 50 }, (_, i) => ({ ...DB, id: `h${i}` })),
      indexTree([], []),
      () => true,
    );
    const offsets = rowOffsets(rows);
    for (let top = 0; top < (offsets.at(-1) ?? 0); top += 7) {
      const linear = rows.findIndex((_, i) => (offsets[i + 1] ?? 0) > top);
      expect(firstVisible(offsets, top)).toBe(linear);
    }
  });
});
