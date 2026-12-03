// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { ProjectView } from "@/ipc/index.ts";

import { recentRows } from "./recent.ts";

function project(id: string, host: string | null, extra: Partial<ProjectView> = {}): ProjectView {
  const made: ProjectView = {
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
  return made;
}

const db = { id: "h1", label: "db" };

describe("recentRows", () => {
  it("lists four at most, newest first, with where each one is", () => {
    const projects = ["a", "b", "c", "d", "e"].map((id) => project(id, id === "b" ? "h1" : null));
    const rows = recentRows(["b", "a", "c", "d", "e"], projects, [db]);
    expect(rows.map((r) => [r.project.id, r.where])).toEqual([
      ["b", "db"],
      ["a", "This computer"],
      ["c", "This computer"],
      ["d", "This computer"],
    ]);
  });

  it("leaves out Home, a deleted project and a project whose host was deleted", () => {
    const projects = [
      project("home", null, { home: true }),
      project("orphan", "h2", { hostKnown: false }),
      project("stale", "h3"),
      project("api", null),
    ];
    const rows = recentRows(["home", "gone", "orphan", "stale", "api"], projects, [db]);
    expect(rows.map((r) => r.project.id)).toEqual(["api"]);
  });
});
