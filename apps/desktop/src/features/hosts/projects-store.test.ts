// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { fakeProjects } from "@/ipc/fake-projects.ts";
import type { ProjectView, ProjectsClient } from "@/ipc/index.ts";

import { HOME_ONLY, ProjectsStore } from "./projects-store.ts";

/** A client whose list is `list`; the rest is the fake's. */
function listing(list: ProjectsClient["list"]): ProjectsClient {
  return { ...fakeProjects(), list };
}

const named = (name: string): ProjectView[] => [{ ...HOME_ONLY[0]!, name }];

describe("ProjectsStore", () => {
  it("shows Home without a client", () => {
    const store = new ProjectsStore();
    expect(store.getSnapshot()).toEqual({ status: "ready", projects: HOME_ONLY });
  });

  it("loads the projects of every host", async () => {
    const projects = fakeProjects({
      home: "/home/me",
      folders: [{ host: "web", path: "/srv/api" }],
      hosts: () => ["web"],
    });
    await projects.add({ host: "web", path: "/srv/api", name: "api" });
    const store = new ProjectsStore(projects);
    expect(store.getSnapshot().status).toBe("loading");
    await store.load();
    const { status, projects: listed } = store.getSnapshot();
    expect(status).toBe("ready");
    expect(listed.map((p) => [p.host, p.name])).toEqual([
      [null, "Home"],
      ["web", "api"],
    ]);
  });

  it("keeps Home in reach when the list cannot be read", async () => {
    const store = new ProjectsStore(listing(() => Promise.reject(new Error("state.db is locked"))));
    await store.load();
    expect(store.getSnapshot()).toEqual({
      status: "failed",
      projects: HOME_ONLY,
      error: "state.db is locked",
    });
  });

  it("lands only the last of overlapping loads", async () => {
    const answers: ((list: ProjectView[]) => void)[] = [];
    const store = new ProjectsStore(listing(() => new Promise((resolve) => answers.push(resolve))));
    const first = store.load();
    const second = store.load();
    answers[1]?.(named("new"));
    answers[0]?.(named("old"));
    await Promise.all([first, second]);
    expect(store.getSnapshot().projects[0]?.name).toBe("new");
  });
});
