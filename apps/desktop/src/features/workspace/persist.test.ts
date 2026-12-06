// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import type { LegacyImportView, WorkspacesClient } from "@/ipc/index.ts";

import {
  importLegacyWorkspaces,
  launchOf,
  legacyNotice,
  templateOf,
  workspaceSpecOf,
} from "./persist.ts";
import { pane } from "./layout.ts";
import type { SessionSpec } from "@/ipc/index.ts";

const KEY = ["tauminus", "workspaces"].join(".");

function memory(entries: Record<string, string> = {}): Storage {
  const map = new Map(Object.entries(entries));
  return {
    get length() {
      return map.size;
    },
    clear: () => map.clear(),
    getItem: (key) => map.get(key) ?? null,
    key: (index) => [...map.keys()][index] ?? null,
    removeItem: (key) => void map.delete(key),
    setItem: (key, value) => void map.set(key, value),
  };
}

const THREE = JSON.stringify([
  { id: "a", name: "Dev", tabs: [{ kind: "pane", spec: { kind: "local" } }] },
  { id: "b", name: "Ops", tabs: [{ kind: "pane", spec: { kind: "host", hostId: "web" } }] },
  {
    id: "c",
    name: "Typed",
    tabs: [
      {
        kind: "pane",
        spec: { kind: "ssh", destination: { user: "me", host: "db", port: 22 }, jumps: [] },
      },
    ],
  },
]);

describe("launchOf", () => {
  it("keeps a saved host by id with its transport", () => {
    expect(launchOf({ kind: "mosh", hostId: "web", label: "web" })).toEqual({
      kind: "host",
      hostId: "web",
      transport: "mosh",
    });
    expect(launchOf(undefined)).toEqual({ kind: "local" });
  });
});

describe("importLegacyWorkspaces", () => {
  it("imports three workspaces and removes the key", async () => {
    const storage = memory({ [KEY]: THREE });
    const notice = await importLegacyWorkspaces(storage, fakeWorkspace());
    expect(notice).toMatch(/Imported 3 saved workspaces: Dev, Ops, Typed/u);
    expect(storage.getItem(KEY)).toBeNull();
  });

  it("does nothing without the key", async () => {
    let asked = 0;
    const client: WorkspacesClient = {
      ...fakeWorkspace(),
      importLegacy: async (raw) => {
        asked += 1;
        return fakeWorkspace().importLegacy(raw);
      },
    };
    expect(await importLegacyWorkspaces(memory(), client)).toBeUndefined();
    expect(asked).toBe(0);
  });

  it("keeps the key when the backend says so, or fails", async () => {
    const kept: LegacyImportView = {
      deleteKey: false,
      imported: [],
      skipped: [],
      converted: [],
      kept: "the saved workspaces do not fit",
    };
    const storage = memory({ [KEY]: THREE });
    const notice = await importLegacyWorkspaces(storage, {
      ...fakeWorkspace(),
      importLegacy: async () => kept,
    });
    expect(notice).toMatch(/do not fit/u);
    expect(storage.getItem(KEY)).toBe(THREE);

    const failed = await importLegacyWorkspaces(storage, {
      ...fakeWorkspace(),
      importLegacy: () => Promise.reject(new Error("state.db unavailable")),
    });
    expect(failed).toMatch(/not imported: state.db unavailable/u);
    expect(storage.getItem(KEY)).toBe(THREE);
  });

  it("keeps a key whose text changed while the import ran", async () => {
    const storage = memory({ [KEY]: THREE });
    await importLegacyWorkspaces(storage, {
      ...fakeWorkspace(),
      importLegacy: async (raw) => {
        storage.setItem(KEY, "[]");
        return fakeWorkspace().importLegacy(raw);
      },
    });
    expect(storage.getItem(KEY)).toBe("[]");
  });

  it("names the typed-in connections the user must choose a host for", () => {
    expect(
      legacyNotice({
        deleteKey: true,
        imported: ["Typed"],
        skipped: [{ workspace: "Broken", why: "it has no tabs" }],
        converted: [{ workspace: "Typed", endpoint: "me@db:22" }],
        kept: null,
      }),
    ).toBe(
      "Imported 1 saved workspace: Typed; connections typed in by hand are not kept; " +
        "choose a saved host for me@db:22 (Typed); Broken was skipped: it has no tabs",
    );
  });
});

describe("a persistent session in a saved tab", () => {
  const key = { instance: "tmux:4242:1700000000", runtimeId: "$3" };
  const attach: SessionSpec = {
    kind: "runtime",
    hostId: "web",
    label: "web",
    key,
    witness: 1700000005,
  };

  it("is kept by its key and witness, and reads back as the same launch", () => {
    const launch = launchOf(attach);
    expect(launch).toEqual({
      kind: "session",
      hostId: "web",
      instance: key.instance,
      runtimeId: key.runtimeId,
      witness: 1700000005,
    });
    // The launch survives a trip through JSON, as the backend keeps it.
    expect(JSON.parse(JSON.stringify(launch))).toEqual(launch);
    expect(
      templateOf({ kind: "pane", launch }, (l) => ({
        ...attach,
        witness: l.kind === "session" ? (l.witness ?? 0) : 0,
      })),
    ).toEqual({
      kind: "pane",
      spec: attach,
    });
  });

  it("keeps a session that was never created as a placeholder, so a restore cannot create", () => {
    expect(launchOf({ kind: "runtime-new", hostId: "web", label: "web" })).toEqual({
      kind: "unavailable",
      label: "web",
      reason: "notRestorable",
    });
  });

  it("keeps one pane for a session whose windows show as several panes", () => {
    const tree = {
      kind: "split" as const,
      id: "s1",
      direction: "row" as const,
      sizes: [1, 1],
      children: [pane("p1"), pane("p2")],
    };
    const specs = new Map<string, SessionSpec>([
      ["p1", { ...attach, control: 1, window: 0, pane: 1 }],
      ["p2", { ...attach, control: 1, window: 1, pane: 2 }],
    ]);
    const saved = workspaceSpecOf(
      {
        tabs: [
          { id: "t1", host: null, project: "home", kind: "terminal", root: tree, focused: "p1" },
        ],
        activeTabId: "t1",
      },
      (id) => specs.get(id),
    );
    expect(saved.tabs).toHaveLength(1);
    expect(saved.tabs[0]?.tree).toEqual({
      kind: "pane",
      launch: expect.objectContaining({ kind: "session", runtimeId: "$3" }),
    });
  });
  it("keeps the other panes of a tab beside the one pane of the session", () => {
    const tree = {
      kind: "split" as const,
      id: "s1",
      direction: "row" as const,
      sizes: [1, 2, 3],
      children: [pane("p1"), pane("p2"), pane("p3")],
    };
    const specs = new Map<string, SessionSpec>([
      ["p1", { ...attach, control: 1, window: 0, pane: 1 }],
      ["p2", { kind: "local", project: "home" }],
      ["p3", { ...attach, control: 1, window: 1, pane: 2 }],
    ]);
    const saved = workspaceSpecOf(
      {
        tabs: [
          { id: "t1", host: null, project: "home", kind: "terminal", root: tree, focused: "p1" },
        ],
        activeTabId: "t1",
      },
      (id) => specs.get(id),
    );
    // The session once, the local pane kept, and the shares of what is left.
    const kept = saved.tabs[0]?.tree;
    expect(kept).toMatchObject({
      kind: "split",
      direction: "row",
      sizes: [1, 2],
      children: [
        { kind: "pane", launch: { kind: "session", runtimeId: "$3" } },
        { kind: "pane", launch: { kind: "local" } },
      ],
    });
    // Restored, the same two panes come back.
    const back = templateOf(kept!, (launch) =>
      launch.kind === "local" ? { kind: "local", project: "home" } : attach,
    );
    expect(back).toMatchObject({
      kind: "split",
      children: [{ spec: { kind: "runtime" } }, { spec: { kind: "local" } }],
    });
  });

  it("keeps two different sessions of one tab, each once", () => {
    const other = { ...attach, key: { instance: key.instance, runtimeId: "$4" } };
    const tree = {
      kind: "split" as const,
      id: "s1",
      direction: "column" as const,
      sizes: [1, 1, 1, 1],
      children: [pane("p1"), pane("p2"), pane("p3"), pane("p4")],
    };
    const specs = new Map<string, SessionSpec>([
      ["p1", { ...attach, control: 1, window: 0, pane: 1 }],
      ["p2", { ...other, control: 2, window: 0, pane: 1 }],
      ["p3", { ...attach, control: 1, window: 1, pane: 2 }],
      ["p4", { ...other, control: 2, window: 1, pane: 2 }],
    ]);
    const saved = workspaceSpecOf(
      {
        tabs: [
          { id: "t1", host: null, project: "home", kind: "terminal", root: tree, focused: "p1" },
        ],
        activeTabId: "t1",
      },
      (id) => specs.get(id),
    );
    expect(saved.tabs[0]?.tree).toMatchObject({
      kind: "split",
      sizes: [1, 1],
      children: [
        { kind: "pane", launch: { kind: "session", runtimeId: "$3" } },
        { kind: "pane", launch: { kind: "session", runtimeId: "$4" } },
      ],
    });
  });

  it("keeps the person's detach, and a session that was not detached writes nothing extra", () => {
    expect(launchOf(attach, true)).toMatchObject({ kind: "session", detached: true });
    expect(launchOf(attach, false)).not.toHaveProperty("detached");
    const tree = pane("p1");
    const saved = workspaceSpecOf(
      {
        tabs: [
          { id: "t1", host: null, project: "home", kind: "terminal", root: tree, focused: "p1" },
        ],
        activeTabId: "t1",
      },
      () => attach,
      () => true,
    );
    expect(saved.tabs[0]?.tree).toMatchObject({ kind: "pane", launch: { detached: true } });
  });
});
