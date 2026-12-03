// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { ProjectView } from "@/ipc/index.ts";

import { type HostNode, type Row } from "./host-tree.ts";
import {
  applyOrder,
  fallbackCompareHosts,
  hostDropTarget,
  orderHosts,
  projectDropTarget,
  reorder,
  reorderAnnouncement,
} from "./reorder.ts";

const items = (...ids: string[]) => ids.map((id) => ({ id }));
const idsOf = (list: readonly { id: string }[]) => list.map((x) => x.id);

function project(id: string, host: string | null, home = false, order = 0): ProjectView {
  return {
    id,
    host,
    hostKnown: true,
    path: `/srv/${id}`,
    name: id,
    origin: { kind: "manual" },
    order,
    home,
  };
}

const LOCAL: HostNode = { id: null, label: "This computer", guarded: false, saved: undefined };
const WEB: HostNode = { id: "web", label: "web", guarded: false, saved: undefined };
const DB: HostNode = { id: "db", label: "db", guarded: false, saved: undefined };
const GONE: HostNode = {
  id: "old",
  label: "old",
  guarded: false,
  saved: undefined,
  gone: "This saved host was deleted",
};

const hostRow = (host: HostNode): Row => ({
  kind: "host",
  key: `h:${host.id ?? ""}`,
  level: 1,
  pos: 1,
  size: 1,
  parent: -1,
  host,
  open: true,
});

const projectRow = (host: HostNode, p: ProjectView): Row => ({
  kind: "project",
  key: `p:${p.id}`,
  level: 2,
  pos: 1,
  size: 1,
  parent: 0,
  host,
  project: p,
  open: false,
  tmux: false,
});

describe("reorder", () => {
  it("moves an id before a target", () => {
    expect(idsOf(reorder(items("a", "b", "c"), "c", "a", false))).toEqual(["c", "a", "b"]);
    expect(idsOf(reorder(items("a", "b", "c"), "a", "c", false))).toEqual(["b", "a", "c"]);
  });

  it("moves an id after a target", () => {
    expect(idsOf(reorder(items("a", "b", "c"), "a", "b", true))).toEqual(["b", "a", "c"]);
    expect(idsOf(reorder(items("a", "b", "c"), "a", "c", true))).toEqual(["b", "c", "a"]);
    expect(idsOf(reorder(items("a", "b", "c"), "c", "a", true))).toEqual(["a", "c", "b"]);
  });

  it("ignores unknown ids and self moves", () => {
    const list = items("a", "b", "c");
    expect(reorder(list, "missing", "a", false)).toBe(list);
    expect(reorder(list, "a", "missing", true)).toBe(list);
    expect(reorder(list, "b", "b", false)).toBe(list);
    expect(reorder(list, "b", "b", true)).toBe(list);
  });

  it("returns the same array reference when the item is already at the requested side", () => {
    const list = items("a", "b", "c");
    expect(reorder(list, "a", "b", false)).toBe(list);
    expect(reorder(list, "b", "a", true)).toBe(list);
  });
});

describe("applyOrder", () => {
  it("puts known ids in saved order and keeps unknown items after them in their own order", () => {
    const list = items("a", "b", "c", "d");
    expect(idsOf(applyOrder(list, ["c", "a"]))).toEqual(["c", "a", "b", "d"]);
  });

  it("ignores stale and duplicate ids in the saved order", () => {
    const list = items("a", "b", "c");
    expect(idsOf(applyOrder(list, ["gone", "c", "c", "a", "also-gone"]))).toEqual(["c", "a", "b"]);
  });

  it("returns the original order when saved order is empty or undefined", () => {
    const list = items("a", "b");
    expect(idsOf(applyOrder(list, undefined))).toEqual(["a", "b"]);
    expect(idsOf(applyOrder(list, []))).toEqual(["a", "b"]);
  });
});

describe("fallbackCompareHosts and orderHosts", () => {
  it("sorts unordered hosts by locale (including accented labels) with id tie-breaking", () => {
    const accented = [
      { id: "h-z", label: "zeta" },
      { id: "h-d", label: "Đà Lạt" },
      { id: "h-a", label: "alpha" },
      { id: "h-anh", label: "Ánh" },
    ];
    expect(orderHosts(accented, []).map((h) => h.label)).toEqual([
      "alpha",
      "Ánh",
      "Đà Lạt",
      "zeta",
    ]);
    // Explicitly ordered hosts come first; the unordered tail remains locale-sorted.
    expect(orderHosts(accented, ["h-z"]).map((h) => h.label)).toEqual([
      "zeta",
      "alpha",
      "Ánh",
      "Đà Lạt",
    ]);

    const ties = [
      { id: "4", label: "alpha" },
      { id: "3", label: "alpha" },
      { id: "2", label: "beta" },
    ];
    expect(ties.toSorted(fallbackCompareHosts).map((h) => `${h.label}:${h.id}`)).toEqual([
      "alpha:3",
      "alpha:4",
      "beta:2",
    ]);
  });
});

describe("hostDropTarget", () => {
  it("forces drops onto This computer to land after it", () => {
    expect(hostDropTarget(hostRow(LOCAL), "web", false)).toEqual({
      target: { kind: "afterLocal" },
      after: true,
    });
    expect(hostDropTarget(hostRow(LOCAL), "web", true)).toEqual({
      target: { kind: "afterLocal" },
      after: true,
    });
  });

  it("accepts drops before or after another saved host and rejects self, gone, or non-host rows", () => {
    expect(hostDropTarget(hostRow(DB), "web", false)).toEqual({
      target: { kind: "before", id: "db" },
      after: false,
    });
    expect(hostDropTarget(hostRow(DB), "web", true)).toEqual({
      target: { kind: "after", id: "db" },
      after: true,
    });
    expect(hostDropTarget(hostRow(WEB), "web", true)).toBeUndefined();
    expect(hostDropTarget(hostRow(GONE), "web", true)).toBeUndefined();
    expect(hostDropTarget(projectRow(DB, project("api", "db")), "web", true)).toBeUndefined();
  });
});

describe("projectDropTarget", () => {
  it("rejects dropping a project onto another host", () => {
    const webApi = project("api", "web", false, 0);
    const dbApp = project("app", "db", false, 0);
    expect(projectDropTarget(projectRow(DB, dbApp), webApi, false)).toBeUndefined();
    expect(projectDropTarget(hostRow(DB), webApi, true)).toBeUndefined();
  });

  it("forces drops onto Home to land after Home", () => {
    const home = project("home", null, true, 0);
    const second = project("second", null, false, 1);
    expect(projectDropTarget(projectRow(LOCAL, home), second, false)).toEqual({
      targetId: null,
      after: true,
    });
  });

  it("resolves a relative target within the same host", () => {
    const a = project("a", "web", false, 0);
    const c = project("c", "web", false, 2);
    expect(projectDropTarget(projectRow(WEB, c), a, true)).toEqual({
      targetId: "c",
      after: true,
    });
    expect(projectDropTarget(projectRow(WEB, a), c, false)).toEqual({
      targetId: "a",
      after: false,
    });
  });

  it("refuses moving Home itself", () => {
    const home = project("home", null, true, 0);
    const first = project("first", null, false, 0);
    expect(projectDropTarget(projectRow(LOCAL, first), home, true)).toBeUndefined();
  });
});

describe("reorderAnnouncement", () => {
  it("names the moved row and its 1-based position", () => {
    expect(reorderAnnouncement("dev-box", 1, 3)).toBe("Moved dev-box to position 2 of 3");
  });
});
