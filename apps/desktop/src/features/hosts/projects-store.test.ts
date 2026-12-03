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

  it("moves a project, ignores an older in-flight load, and serializes rapid steps", async () => {
    const client = fakeProjects({
      home: "/home/me",
      folders: [
        { host: "web", path: "/srv/a" },
        { host: "web", path: "/srv/b" },
        { host: "web", path: "/srv/c" },
      ],
      hosts: () => ["web"],
    });
    const { added: a } = await client.add({ host: "web", path: "/srv/a", name: "a" });
    await client.add({ host: "web", path: "/srv/b", name: "b" });
    await client.add({ host: "web", path: "/srv/c", name: "c" });

    let releaseLoad: ((list: ProjectView[]) => void) | undefined;
    let firstLoad = true;
    const store = new ProjectsStore({
      ...client,
      list: () => {
        if (firstLoad) {
          firstLoad = false;
          return client.list();
        }
        return new Promise((resolve) => {
          releaseLoad = resolve;
        });
      },
    });
    await store.load();

    // Start a slow reload, then complete a move before the reload finishes.
    const staleLoad = store.load();
    const [step1, step2] = await Promise.all([store.step(a.id, 1), store.step(a.id, 1)]);
    expect(step1).toEqual({ index: 1, total: 3 });
    expect(step2).toEqual({ index: 2, total: 3 });
    releaseLoad?.(named("stale"));
    await staleLoad;

    const webNames = store
      .getSnapshot()
      .projects.filter((p) => p.host === "web")
      .map((p) => p.name);
    expect(webNames).toEqual(["b", "c", "a"]);
    // Home cannot be stepped.
    expect(await store.step("home", 1)).toBeUndefined();
  });

  it("keeps previous order when move fails and allows later moves", async () => {
    const client = fakeProjects({
      home: "/home/me",
      folders: [
        { host: "web", path: "/srv/a" },
        { host: "web", path: "/srv/b" },
      ],
      hosts: () => ["web"],
    });
    const { added: a } = await client.add({ host: "web", path: "/srv/a", name: "a" });
    await client.add({ host: "web", path: "/srv/b", name: "b" });
    let fail = true;
    const store = new ProjectsStore({
      ...client,
      move: async (id, position) => {
        if (fail) {
          fail = false;
          throw new Error("read-only");
        }
        return client.move(id, position);
      },
    });
    await store.load();
    await expect(store.move(a.id, 1)).rejects.toThrow("read-only");
    expect(
      store
        .getSnapshot()
        .projects.filter((p) => p.host === "web")
        .map((p) => p.name),
    ).toEqual(["a", "b"]);
    expect(await store.move(a.id, 1)).toEqual({ index: 1, total: 2 });
    expect(
      store
        .getSnapshot()
        .projects.filter((p) => p.host === "web")
        .map((p) => p.name),
    ).toEqual(["b", "a"]);
  });

  it("resolves overlapping relative drags against the latest snapshot (ABCD -> A after C, B after C -> CBAD)", async () => {
    const client = fakeProjects({
      home: "/home/me",
      folders: [
        { host: "web", path: "/srv/a" },
        { host: "web", path: "/srv/b" },
        { host: "web", path: "/srv/c" },
        { host: "web", path: "/srv/d" },
      ],
      hosts: () => ["web"],
    });
    const { added: a } = await client.add({ host: "web", path: "/srv/a", name: "A" });
    const { added: b } = await client.add({ host: "web", path: "/srv/b", name: "B" });
    const { added: c } = await client.add({ host: "web", path: "/srv/c", name: "C" });
    await client.add({ host: "web", path: "/srv/d", name: "D" });

    let releaseFirst: (() => void) | undefined;
    let notifyFirstStarted: (() => void) | undefined;
    const firstStarted = new Promise<void>((resolve) => {
      notifyFirstStarted = resolve;
    });
    let firstCall = true;
    const store = new ProjectsStore({
      ...client,
      moveRelative: async (id, target) => {
        if (firstCall) {
          firstCall = false;
          notifyFirstStarted?.();
          await new Promise<void>((resolve) => {
            releaseFirst = resolve;
          });
        }
        return client.moveRelative(id, target);
      },
    });
    await store.load();

    const first = store.moveRelative(a.id, c.id, true);
    const second = store.moveRelative(b.id, c.id, true);
    await firstStarted;
    releaseFirst?.();
    await Promise.all([first, second]);

    expect(
      store
        .getSnapshot()
        .projects.filter((p) => p.host === "web")
        .map((p) => p.name),
    ).toEqual(["C", "B", "A", "D"]);
  });

  it("sends the anchor through IPC so a peer sync before the move still places A after C (DBCA)", async () => {
    const client = fakeProjects({
      home: "/home/me",
      folders: [
        { host: "web", path: "/srv/a" },
        { host: "web", path: "/srv/b" },
        { host: "web", path: "/srv/c" },
        { host: "web", path: "/srv/d" },
      ],
      hosts: () => ["web"],
    });
    const { added: a } = await client.add({ host: "web", path: "/srv/a", name: "A" });
    await client.add({ host: "web", path: "/srv/b", name: "B" });
    const { added: c } = await client.add({ host: "web", path: "/srv/c", name: "C" });
    const { added: d } = await client.add({ host: "web", path: "/srv/d", name: "D" });

    const store = new ProjectsStore(client);
    await store.load();
    // Sidebar snapshot currently shows [A, B, C, D].
    expect(
      store
        .getSnapshot()
        .projects.filter((p) => p.host === "web")
        .map((p) => p.name),
    ).toEqual(["A", "B", "C", "D"]);

    // Peer sync commits [D, A, B, C] on the backend before the sidebar refreshes.
    await client.moveRelative(d.id, { kind: "before", id: a.id });

    // Dragging A after C sends the anchor { kind: "after", id: c.id } to the backend,
    // which resolves it against [D, A, B, C] -> [D, B, C, A].
    const outcome = await store.moveRelative(a.id, c.id, true);
    expect(outcome).toEqual({ index: 3, total: 4 });
    expect(
      store
        .getSnapshot()
        .projects.filter((p) => p.host === "web")
        .map((p) => p.name),
    ).toEqual(["D", "B", "C", "A"]);
  });

  it("sends stepUp direction through IPC so a peer moving B to first makes Alt+Up a no-op instead of moving B down", async () => {
    const client = fakeProjects({
      home: "/home/me",
      folders: [
        { host: "web", path: "/srv/a" },
        { host: "web", path: "/srv/b" },
        { host: "web", path: "/srv/c" },
        { host: "web", path: "/srv/d" },
      ],
      hosts: () => ["web"],
    });
    const { added: a } = await client.add({ host: "web", path: "/srv/a", name: "A" });
    const { added: b } = await client.add({ host: "web", path: "/srv/b", name: "B" });
    await client.add({ host: "web", path: "/srv/c", name: "C" });
    const { added: d } = await client.add({ host: "web", path: "/srv/d", name: "D" });

    const targets: unknown[] = [];
    const store = new ProjectsStore({
      ...client,
      moveRelative: async (id, target) => {
        targets.push(target);
        return client.moveRelative(id, target);
      },
    });
    await store.load();
    // Stale sidebar shows [A, B, C, D]; peer moves A to the end -> [B, C, D, A].
    await client.moveRelative(a.id, { kind: "after", id: d.id });

    // Alt+Up on B sends { kind: "stepUp" }, sees B is already first, returns undefined (no false move).
    const outcome = await store.step(b.id, -1);
    expect(targets).toEqual([{ kind: "stepUp" }]);
    expect(outcome).toBeUndefined();
    expect(
      store
        .getSnapshot()
        .projects.filter((p) => p.host === "web")
        .map((p) => p.name),
    ).toEqual(["B", "C", "D", "A"]);
  });

  it("returns undefined (no false announcement) when a dropped anchor was deleted by a peer", async () => {
    const client = fakeProjects({
      home: "/home/me",
      folders: [
        { host: "web", path: "/srv/a" },
        { host: "web", path: "/srv/b" },
        { host: "web", path: "/srv/c" },
      ],
      hosts: () => ["web"],
    });
    const { added: a } = await client.add({ host: "web", path: "/srv/a", name: "A" });
    await client.add({ host: "web", path: "/srv/b", name: "B" });
    const { added: c } = await client.add({ host: "web", path: "/srv/c", name: "C" });

    const store = new ProjectsStore(client);
    await store.load();
    // Peer deletes C behind the sidebar snapshot [A, B, C].
    await client.remove(c.id);

    // Dragging A after deleted C refreshes snapshot to [A, B] but returns undefined.
    const outcome = await store.moveRelative(a.id, c.id, true);
    expect(outcome).toBeUndefined();
    expect(
      store
        .getSnapshot()
        .projects.filter((p) => p.host === "web")
        .map((p) => p.name),
    ).toEqual(["A", "B"]);
  });

  it("lists a project it adds, renames or moves at once, over a load still in flight", async () => {
    const projects = fakeProjects({
      home: "/home/me",
      folders: [
        { host: null, path: "/home/me" },
        { host: null, path: "/srv/a" },
        { host: null, path: "/srv/b" },
      ],
    });
    let answer: ((list: ProjectView[]) => void) | undefined;
    const store = new ProjectsStore({
      ...projects,
      list: () => new Promise((resolve) => (answer = resolve)),
    });
    const stale = store.load();
    const { added } = await store.add({ host: null, path: "/srv/a" });
    answer?.(named("stale"));
    await stale;
    const names = () => store.getSnapshot().projects.map((p) => p.name);
    expect(store.getSnapshot().status).toBe("ready");
    expect(names()).toEqual(["Home", "a"]);
    await store.rename(added.id, "api");
    expect(names()).toEqual(["Home", "api"]);
    await store.setPath(added.id, "/srv/b");
    expect(store.getSnapshot().projects.find((p) => p.id === added.id)?.path).toBe("/srv/b");
  });

  it("refuses changes and folder lookups without a client", async () => {
    const store = new ProjectsStore();
    await expect(store.add({ host: null, path: "/srv" })).rejects.toThrow(
      "Project storage is unavailable",
    );
    await expect(store.browse(null, null)).rejects.toThrow("Project storage is unavailable");
    await expect(store.checkPath({ kind: "host" }, "/srv")).rejects.toThrow(
      "Project storage is unavailable",
    );
    await expect(store.connect("web", async () => ({ kind: "cancel" }))).rejects.toThrow(
      "Project storage is unavailable",
    );
  });
});
