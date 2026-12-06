// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { ProjectView, SessionInventoryView } from "@/ipc/index.ts";

import type { HostInventory, InventorySnapshot } from "./inventory-store.ts";
import { sessionKey } from "./inventory-store.ts";
import {
  FIRST_PAGE,
  PAGE_SIZE,
  HERDR_CLIENTS,
  PROJECT_GONE,
  herdrAttachCommand,
  hostSessions,
  indexSessions,
  isSpaceProject,
  sessionAttachReason,
  sessionDetail,
  spaceProjects,
} from "./session-rows.ts";

type Session = SessionInventoryView["sessions"][number];

function session(id: string, name: string, placement: Session["placement"], windows = 1): Session {
  return {
    runtime: "tmux",
    instance: "tmux:1:2",
    id,
    witness: 1_700_000_000,
    name,
    attached: 0,
    space: null,
    metadataUnavailable: false,
    windows: Array.from({ length: windows }, (_, index) => ({
      index,
      id: index,
      name: "sh",
      panes: 1,
      startDir: "/srv/api",
      currentDir: "/srv/api",
    })),
    paneDirectories: [],
    placement,
  };
}

const inProject = (projectId: string): Session["placement"] => ({
  kind: "project",
  projectId,
  confirmed: false,
});
const waiting = (reason: string): Session["placement"] => ({ kind: "unassigned", reason });

function view(sessions: Session[]): SessionInventoryView {
  return {
    scanning: false,
    scannedMs: 1,
    runtimes: [],
    sessions,
    skipped: 0,
    unassigned: null,
    new: 0,
    spaces: [],
    failure: null,
  };
}

const NONE: ReadonlySet<string> = new Set();
const PROJECTS = new Set(["api", "web"]);

describe("hostSessions", () => {
  it("proposes a session under the project that takes it and lists the others with their reason", () => {
    const rows = hostSessions(
      "dev",
      view([
        session("$0", "build", inProject("api"), 3),
        session("$1", "scratch", waiting("Window 0 is outside every project")),
        session("$2", "docs", waiting("Windows span 2 projects")),
      ]),
      PROJECTS,
      NONE,
    );
    expect(rows?.proposed.get("api")).toEqual([
      expect.objectContaining({ name: "build", windows: 3, host: "dev", id: "$0" }),
    ]);
    expect(rows?.unassigned.map((s) => [s.name, s.reason])).toEqual([
      ["scratch", "Window 0 is outside every project"],
      ["docs", "Windows span 2 projects"],
    ]);
    expect(rows?.moreProposed).toBe(0);
    expect(rows?.moreUnassigned).toBe(0);
    expect(rows?.waiting).toBe(2);
  });

  it("leaves a session that is open as a tab to the tab", () => {
    const open = new Set([sessionKey("dev", "tmux:1:2", "$0")]);
    const rows = hostSessions(
      "dev",
      view([session("$0", "build", inProject("api")), session("$1", "x", waiting("why"))]),
      PROJECTS,
      open,
    );
    expect(rows?.proposed.size).toBe(0);
    expect(rows?.unassigned.map((s) => s.id)).toEqual(["$1"]);
  });

  it("keeps a session whose project left the list waiting, with that reason", () => {
    const rows = hostSessions(
      "dev",
      view([session("$0", "build", inProject("gone"))]),
      PROJECTS,
      NONE,
    );
    expect(rows?.proposed.size).toBe(0);
    expect(rows?.unassigned[0]?.reason).toBe(PROJECT_GONE);
  });

  it("has nothing to show for a host with no session", () => {
    expect(hostSessions("dev", view([]), PROJECTS, NONE)).toBeUndefined();
  });

  it("pages the proposed rows and the Unassigned group apart, with exact boundaries", () => {
    for (const n of [PAGE_SIZE - 1, PAGE_SIZE, PAGE_SIZE + 1]) {
      const list = (kind: "proposed" | "waiting") =>
        Array.from({ length: n }, (_, i) =>
          session(`$${kind}${i}`, `s${i}`, kind === "proposed" ? inProject("api") : waiting("why")),
        );
      for (const kind of ["proposed", "waiting"] as const) {
        const rows = hostSessions("dev", view(list(kind)), PROJECTS, NONE);
        const shown = kind === "proposed" ? (rows?.proposed.get("api") ?? []) : rows?.unassigned;
        expect(shown, `${kind} ${n}`).toHaveLength(Math.min(n, PAGE_SIZE));
        const rest = kind === "proposed" ? rows?.moreProposed : rows?.moreUnassigned;
        expect(rest, `${kind} ${n} left out`).toBe(Math.max(0, n - PAGE_SIZE));
        expect(rows?.waiting, `${kind} ${n} waiting`).toBe(kind === "waiting" ? n : 0);
      }
    }
  });

  it("shows a session that waits whatever the proposed rows come to", () => {
    const placed = Array.from({ length: 300 }, (_, i) =>
      session(`$p${i}`, `p${i}`, inProject("api")),
    );
    const rows = hostSessions(
      "dev",
      view([...placed, session("$w", "stray", waiting("Window 0 is outside every project"))]),
      PROJECTS,
      NONE,
    );
    expect(rows?.proposed.get("api")).toHaveLength(PAGE_SIZE);
    expect(rows?.moreProposed).toBe(44);
    expect(rows?.unassigned.map((s) => [s.id, s.reason])).toEqual([
      ["$w", "Window 0 is outside every project"],
    ]);
    expect(rows?.waiting).toBe(1);
  });

  it("shows the next page of a list when its page count grows, in scan order", () => {
    const many = Array.from({ length: PAGE_SIZE * 2 + 3 }, (_, i) =>
      session(`$${i}`, `s${i}`, waiting("why")),
    );
    const at = (unassigned: number) =>
      hostSessions("dev", view(many), PROJECTS, NONE, { proposed: 1, unassigned });
    expect(at(1)?.unassigned.at(-1)?.id).toBe(`$${PAGE_SIZE - 1}`);
    expect(at(2)?.unassigned).toHaveLength(PAGE_SIZE * 2);
    expect(at(2)?.moreUnassigned).toBe(3);
    expect(at(3)?.unassigned.map((s) => s.id)).toEqual(many.map((s) => s.id));
    expect(at(3)?.moreUnassigned).toBe(0);
    // Another list's page changes nothing here.
    expect(
      hostSessions("dev", view(many), PROJECTS, NONE, { proposed: 5, unassigned: 1 })?.unassigned,
    ).toHaveLength(PAGE_SIZE);
  });

  it("gives a session that is open no room in a page", () => {
    const many = Array.from({ length: 20 }, (_, i) => session(`$${i}`, `s${i}`, waiting("why")));
    const open = new Set([sessionKey("dev", "tmux:1:2", "$0")]);
    const rows = hostSessions("dev", view(many), PROJECTS, open, FIRST_PAGE, 10);
    expect(rows?.unassigned.map((s) => s.id)).toEqual(many.slice(1, 11).map((s) => s.id));
    expect(rows?.moreUnassigned).toBe(9);
    expect(rows?.waiting).toBe(19);
  });

  it("shows control and bidi characters of a name as text and cuts a long one", () => {
    const rows = hostSessions(
      "dev",
      view([session("$0", `a‮b\u001b[2Jc${"x".repeat(200)}`, waiting("y\nz"))]),
      PROJECTS,
      NONE,
    );
    const only = rows?.unassigned[0];
    expect(only?.name).toContain("<U+202E>");
    expect(only?.name).not.toContain("\u001b");
    expect(only?.name.length).toBeLessThanOrEqual(128);
    expect(only?.name).toContain("\u2026");
    expect(only?.reason).toBe("y z");
  });
});

const state = (v: SessionInventoryView | undefined): HostInventory => ({
  scanning: false,
  view: v,
  error: undefined,
  seen: new Set(),
});

const project = (id: string, host: string | null): ProjectView => ({
  id,
  host,
  hostKnown: true,
  path: `/srv/${id}`,
  name: id,
  origin: { kind: "manual" },
  order: 0,
  home: false,
});

describe("indexSessions", () => {
  const inventory: InventorySnapshot = new Map([
    ["dev", state(view([session("$0", "build", inProject("api"))]))],
    ["web", state(view([session("$0", "other", inProject("api"))]))],
    ["none", state(undefined)],
  ]);

  it("places a session only among the projects of its own host", () => {
    const index = indexSessions(inventory, [project("api", "dev")], NONE, true);
    expect(index.get("dev")?.proposed.get("api")).toHaveLength(1);
    // Host web has no project `api`: its session waits.
    expect(index.get("web")?.proposed.size).toBe(0);
    expect(index.get("web")?.unassigned[0]?.reason).toBe(PROJECT_GONE);
    expect(index.has("none")).toBe(false);
  });

  it("shows nothing until the projects were read", () => {
    expect(indexSessions(inventory, [], NONE, false).size).toBe(0);
  });
});

describe("Herdr spaces", () => {
  const SPACE_ID = "herdr:core#s1";
  const terminal = (
    id: string,
    placement: Session["placement"],
    space: string | null,
  ): Session => ({
    ...session(id, id, placement),
    runtime: "herdr",
    instance: "herdr:core",
    space,
  });
  const inSpace: Session["placement"] = { kind: "space", spaceId: SPACE_ID };
  const withSpaces = (sessions: Session[]): SessionInventoryView => ({
    ...view(sessions),
    spaces: [{ id: SPACE_ID, space: "s1", folder: "/srv/train", name: "train" }],
  });

  it("shows each live space as a project of its host with origin Herdr, after the stored ones", () => {
    const inventory: InventorySnapshot = new Map([
      ["dev", state(withSpaces([terminal("t1", inSpace, "s1")]))],
      ["none", state(undefined)],
    ]);
    const [only, ...rest] = spaceProjects(inventory);
    expect(rest).toEqual([]);
    expect(only).toMatchObject({
      id: `dev/${SPACE_ID}`,
      host: "dev",
      path: "/srv/train",
      name: "train",
      origin: { kind: "herdr", space: "s1" },
      home: false,
    });
    expect(only?.order).toBeGreaterThan(1_000_000);
    expect(isSpaceProject(`dev/${SPACE_ID}`)).toBe(true);
    expect(isSpaceProject("api")).toBe(false);
  });

  it("proposes the terminals of a space under its project and says what each one has", () => {
    const inventory: InventorySnapshot = new Map([
      [
        "dev",
        state(
          withSpaces([
            terminal("t1", inSpace, "s1"),
            terminal("t2", inSpace, "s1"),
            {
              ...terminal("t3", { kind: "unassigned", reason: "Metadata unavailable" }, null),
              metadataUnavailable: true,
            },
          ]),
        ),
      ],
    ]);
    const index = indexSessions(inventory, spaceProjects(inventory), NONE, true);
    const rows = index.get("dev");
    const proposed = rows?.proposed.get(`dev/${SPACE_ID}`) ?? [];
    expect(proposed.map((s) => [s.id, s.runtime, s.space])).toEqual([
      ["t1", "herdr", "s1"],
      ["t2", "herdr", "s1"],
    ]);
    expect(proposed[0] && sessionDetail(proposed[0])).toBe("space s1");
    const unread = rows?.unassigned[0];
    expect(unread?.reason).toBe("Metadata unavailable");
    expect(unread && sessionDetail(unread)).toBe("metadata unavailable");
  });

  it("shows one space reached from two saved hosts as two rows, each with its sessions", () => {
    const inventory: InventorySnapshot = new Map([
      ["dev", state(withSpaces([terminal("t1", inSpace, "s1")]))],
      ["lab", state(withSpaces([terminal("t1", inSpace, "s1")]))],
    ]);
    const projects = spaceProjects(inventory);
    expect(projects.map((p) => [p.id, p.host])).toEqual([
      [`dev/${SPACE_ID}`, "dev"],
      [`lab/${SPACE_ID}`, "lab"],
    ]);
    const index = indexSessions(inventory, projects, NONE, true);
    expect(index.get("dev")?.proposed.get(`dev/${SPACE_ID}`)).toHaveLength(1);
    expect(index.get("lab")?.proposed.get(`lab/${SPACE_ID}`)).toHaveLength(1);
  });

  it("lets a space whose project is gone wait with that reason", () => {
    const rows = hostSessions("dev", withSpaces([terminal("t1", inSpace, "s1")]), PROJECTS, NONE);
    expect(rows?.unassigned[0]?.reason).toBe(PROJECT_GONE);
  });

  it("says a terminal has no space, and gives the command that attaches it by hand", () => {
    const rows = hostSessions(
      "dev",
      view([terminal("t7", { kind: "unassigned", reason: "No space" }, null)]),
      PROJECTS,
      NONE,
    );
    const ref = rows?.unassigned[0];
    if (!ref) throw new Error("no row");
    expect(sessionDetail(ref)).toBe("no Herdr space");
    // Both names the client is installed under.
    expect(HERDR_CLIENTS.map((client) => herdrAttachCommand(ref, client))).toEqual([
      "herdr-core attach t7",
      "hc attach t7",
    ]);
    // A terminal the scan read whole attaches from the tree.
    expect(sessionAttachReason(ref)).toBeUndefined();
  });

  it("attaches by hand only a terminal with nothing to check it against", () => {
    const loose: Session["placement"] = { kind: "unassigned", reason: "No space" };
    const rows = hostSessions(
      "dev",
      view([
        { ...terminal("t1", loose, null), witness: 0, metadataUnavailable: true },
        { ...terminal("t2", loose, null), witness: 0 },
        { ...session("$1", "api", { kind: "unassigned", reason: "No project" }), witness: null },
      ]),
      PROJECTS,
      NONE,
    );
    const [unread, noTime, tmux] = rows?.unassigned ?? [];
    if (!unread || !noTime || !tmux) throw new Error("no rows");
    expect(sessionAttachReason(unread)).toMatch(/attach command/u);
    expect(sessionAttachReason(noTime)).toMatch(/attach command/u);
    expect(sessionAttachReason(tmux)).toBe(
      "This session has no creation time to check before it attaches",
    );
  });
});
