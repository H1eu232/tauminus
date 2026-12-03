// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { HostNode, TabRef } from "@/features/hosts/host-tree.ts";
import { indexTree } from "@/features/hosts/host-tree.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import type { ProjectView } from "@/ipc/index.ts";

import { flyoutEntries, hostState, railHosts, railKey, railLabel } from "./rail.ts";

function project(id: string, host: string | null): ProjectView {
  return {
    id,
    host,
    hostKnown: true,
    path: `/srv/${id}`,
    name: id,
    origin: { kind: "manual" },
    order: 0,
    home: id === "home",
  };
}

const node = (id: string | null, label: string, extra: Partial<HostNode> = {}): HostNode => ({
  id,
  label,
  guarded: false,
  saved: undefined,
  ...extra,
});

const local = node(null, "This computer");
const web = node("web", "web");
const db = node("db", "db");
const idle = node("idle", "idle");

describe("rail", () => {
  it("shows This computer, the hosts with projects and the hosts holding tabs outside one", () => {
    const projects = [project("home", null), project("api", "web")];
    const tabs: TabRef[] = [
      { id: "t1", host: "db", project: null },
      { id: "t2", host: null, project: "home" },
    ];
    const index = indexTree(projects, tabs);
    expect(railHosts([local, web, db, idle], index).map(railKey)).toEqual(["", "web", "db"]);
    // A tab whose project is gone keeps its host on the rail.
    const gone = indexTree([project("home", null)], [{ id: "t3", host: "web", project: "api" }]);
    expect(railHosts([local, web, idle], gone).map(railKey)).toEqual(["", "web"]);
    // This computer shows with nothing at all.
    expect(railHosts([local, idle], indexTree([], [])).map(railKey)).toEqual([""]);
  });

  it("names a host with where it connects and its state", async () => {
    const hosts = fakeHosts();
    const view = await hosts.saveHost({ label: "web", address: "web.test", tags: [] });
    const saved = view.hosts.find((host) => host.label === "web");
    expect(saved).toBeDefined();
    const user = saved?.target?.destination.user || saved?.settings.user;
    const at = `${user ? `${user}@` : ""}web.test`;
    expect(railLabel(node("web", "web", { saved }))).toBe(`web, ${at}, status unknown`);
    expect(railLabel(node("web", "web", { saved, guarded: true }))).toBe(
      `web, ${at}, status unknown, production`,
    );
    expect(railLabel(local)).toBe("This computer, local");
    expect(railLabel(node("web", "web", { gone: "This saved host was deleted" }))).toBe(
      "web, This saved host was deleted",
    );
    expect(hostState(web)).toBe("status unknown");
  });

  it("lists a host's projects with their tabs, then its tabs with no project or a missing one", () => {
    const projects = [project("api", "web"), project("docs", "web"), project("etl", "db")];
    const tabs: TabRef[] = [
      { id: "a", host: "web", project: "api" },
      { id: "b", host: "web", project: null },
      { id: "c", host: "web", project: "removed" },
      { id: "d", host: "db", project: "etl" },
    ];
    const entries = flyoutEntries(indexTree(projects, tabs), web);
    expect(
      entries.map((entry) =>
        entry.kind === "project"
          ? [entry.project.id, entry.tabs.map((t) => t.id)]
          : [entry.place, entry.tabs.map((t) => t.id)],
      ),
    ).toEqual([
      ["api", ["a"]],
      ["docs", []],
      ["none", ["b"]],
      ["missing", ["c"]],
    ]);
    expect(flyoutEntries(indexTree(projects, tabs), idle)).toEqual([]);
  });
});
