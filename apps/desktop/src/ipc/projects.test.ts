// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";

import type { CommandError, ProjectView } from "./bindings.ts";

const calls = vi.hoisted(() => [] as [string, unknown[]][]);
const outcome = vi.hoisted(() => ({
  value: { status: "ok", data: [] } as
    | { status: "ok"; data: unknown }
    | { status: "error"; error: unknown },
}));

const record = vi.hoisted(() => (name: string) => (...args: unknown[]) => {
  calls.push([name, args]);
  return Promise.resolve(outcome.value);
});

vi.mock("@tauri-apps/api/core", () => ({ Channel: vi.fn<() => void>() }));

vi.mock("./bindings.ts", () => {
  return {
    commands: {
      projectsList: record("projectsList"),
      projectAdd: record("projectAdd"),
      projectRename: record("projectRename"),
      projectSetPath: record("projectSetPath"),
      projectRemove: record("projectRemove"),
      projectMove: record("projectMove"),
      projectCheck: record("projectCheck"),
      projectBrowse: record("projectBrowse"),
      projectCheckPath: record("projectCheckPath"),
    },
  };
});

const { errorField, tauriProjects } = await import("./projects.ts");
const { fakeProjects, normalisePath } = await import("./fake-projects.ts");
const { SessionCommandError } = await import("./sessions.ts");

async function failure(
  promise: Promise<unknown>,
): Promise<InstanceType<typeof SessionCommandError>> {
  try {
    await promise;
  } catch (error) {
    if (error instanceof SessionCommandError) return error;
    throw error;
  }
  throw new Error("expected the call to fail");
}

describe("tauriProjects", () => {
  it("passes each call to its command with the arguments by name", async () => {
    calls.length = 0;
    outcome.value = { status: "ok", data: [] };
    await tauriProjects.list();
    await tauriProjects.add({ host: "web", path: "/srv/api" });
    await tauriProjects.rename("p1", "api");
    await tauriProjects.setPath("p1", "/srv/web");
    await tauriProjects.remove("p1");
    await tauriProjects.move("p1", 2);
    await tauriProjects.check("p1");
    await tauriProjects.browse("web", null);
    await tauriProjects.checkPath({ kind: "project", id: "p1" }, "/srv");
    expect(calls).toEqual([
      ["projectsList", []],
      ["projectAdd", [{ host: "web", path: "/srv/api" }]],
      ["projectRename", ["p1", "api"]],
      ["projectSetPath", ["p1", "/srv/web"]],
      ["projectRemove", ["p1"]],
      ["projectMove", ["p1", 2]],
      ["projectCheck", ["p1"]],
      ["projectBrowse", ["web", null]],
      ["projectCheckPath", [{ kind: "project", id: "p1" }, "/srv"]],
    ]);
  });

  it("throws the backend's code and message, and names the field", async () => {
    const error: CommandError = {
      code: "invalid_argument",
      message: "path: the folder does not exist",
    };
    outcome.value = { status: "error", error };
    const thrown = await failure(tauriProjects.add({ path: "/nope" }));
    expect(thrown.code).toBe("invalid_argument");
    expect(thrown.message).toBe(error.message);
    expect(errorField(thrown)).toBe("path");
    expect(errorField(new Error("name: name must be 1 to 128 characters"))).toBe("name");
    expect(errorField(new Error("disk full"))).toBeNull();
    expect(errorField("path: x")).toBeNull();
  });
});

describe("normalisePath", () => {
  it("treats C:/Work and c:\\work as equal on Windows, and /srv/App and /srv/app as two on Linux", async () => {
    expect(normalisePath("windows", "c:/Work/")).toBe("C:\\Work");
    const client = fakeProjects({
      localWindows: true,
      folders: [{ host: null, path: "C:\\Work" }],
    });
    await client.add({ path: "C:/Work" });
    const again = await failure(client.add({ path: "c:\\work" }));
    expect(again.message).toBe('path: this folder is already the project "Work"');

    const linux = fakeProjects({
      folders: [
        { host: null, path: "/srv/App" },
        { host: null, path: "/srv/app" },
      ],
    });
    await linux.add({ path: "/srv/App" });
    const second = await linux.add({ path: "/srv/app" });
    expect(second.projects).toHaveLength(2);
  });

  it("resolves dots, trailing separators and roots as the backend does", () => {
    expect(normalisePath("posix", "/a/./b/./c//")).toBe("/a/b/c");
    expect(normalisePath("posix", "/./.")).toBe("/");
    expect(normalisePath("windows", "C:/")).toBe("C:\\");
    expect(normalisePath("windows", "//srv/share/x/./y/")).toBe("\\\\srv\\share\\x\\y");
  });

  it("refuses relative, control, reserved and long paths", () => {
    for (const bad of ["", "src", "./src", "~", "/a\u0000b", "/a\nb", "/a\u007f"]) {
      expect(() => normalisePath("posix", bad)).toThrow(/^path: /u);
    }
    for (const bad of ["work", "C:work", "C:", "\\\\srv", "C:\\a<b", "\\\\?\\C:\\x", "C:\\f:s"]) {
      expect(() => normalisePath("windows", bad)).toThrow(/^path: /u);
    }
    expect(() => normalisePath("posix", `/${"a".repeat(4096)}`)).toThrow(/at most 4096/u);
    expect(normalisePath("posix", `/${"a".repeat(4095)}`)).toHaveLength(4096);
    // The limit counts bytes.
    expect(() => normalisePath("posix", `/${"é".repeat(2048)}`)).toThrow(/at most 4096/u);
  });
});

/** Runs `step(0)` to `step(count - 1)` one after the other. */
function sequentially(count: number, step: (index: number) => Promise<unknown>): Promise<unknown> {
  return Array.from({ length: count }).reduce<Promise<unknown>>(
    (done, _, index) => done.then(() => step(index)),
    Promise.resolve(),
  );
}

function names(projects: readonly ProjectView[]): string[] {
  return projects.map((p) => p.name);
}

const FOLDERS = [
  { host: "web", path: "/srv/api" },
  { host: "web", path: "/srv/web" },
  { host: "web", path: "/srv/docs" },
  { host: "db", path: "/srv/api" },
  { host: null, path: "/srv/api" },
  { host: null, path: "/home/me" },
] as const;

function rig(hosts: string[] = ["web", "db"]) {
  const current = hosts;
  return {
    current,
    client: fakeProjects({
      folders: FOLDERS,
      hosts: () => current,
      home: "/home/me",
      repos: [
        { host: "web", root: "/srv/api", branch: "main" },
        { host: "db", root: "/srv", branch: null },
      ],
    }),
  };
}

describe("fakeProjects", () => {
  it("refuses the same folder twice on a host, naming the existing project", async () => {
    const { client } = rig();
    await client.add({ host: "web", path: "/srv/api", name: "API" });
    const again = await failure(client.add({ host: "web", path: "/srv//./api/" }));
    expect(again.code).toBe("invalid_argument");
    expect(again.message).toBe('path: this folder is already the project "API"');
    expect(errorField(again)).toBe("path");
  });

  it("gives the same repository path on two hosts two projects", async () => {
    const { client } = rig();
    await client.add({ host: "web", path: "/srv/api" });
    await client.add({ host: "db", path: "/srv/api" });
    const added = await client.add({ path: "/srv/api" });
    expect(added.projects.filter((p) => p.path === "/srv/api")).toHaveLength(3);
  });

  it("fails with a path field error for a missing, unreadable or non-folder path", async () => {
    const client = fakeProjects({
      folders: [
        { host: null, path: "/secret", problem: "unreadable" },
        { host: null, path: "/file", problem: "notADirectory" },
      ],
    });
    const cases = [
      ["/gone", "the folder does not exist"],
      ["/secret", "the folder cannot be read"],
      ["/file", "the path is not a folder"],
    ] as const;
    const errors = await Promise.all(cases.map(([path]) => failure(client.add({ path }))));
    expect(errors.map((e) => [e.code, e.message])).toEqual(
      cases.map(([, text]) => ["invalid_argument", `path: ${text}`]),
    );
    expect(await client.list()).toEqual([]);
  });

  it("reads the Git root and branch, and a folder without Git still works", async () => {
    const { client } = rig();
    const repo = await client.add({ host: "web", path: "/srv/api" });
    expect(repo.git).toEqual({ root: "/srv/api", branch: "main", confirmed: true });
    const detached = await client.add({ host: "db", path: "/srv/api" });
    expect(detached.git).toEqual({ root: "/srv", branch: null, confirmed: true });
    const plain = await client.add({ host: "web", path: "/srv/docs" });
    expect(plain.git).toBeNull();
    expect(plain.added.name).toBe("docs");
    expect(await client.check(plain.added.id)).toEqual({ problem: null, git: null });
  });

  it("removes without running anything on the host", async () => {
    const { client } = rig();
    const { added } = await client.add({ host: "web", path: "/srv/api" });
    const before = client.commandsRun();
    const after = await client.remove(added.id);
    expect(client.commandsRun()).toBe(before);
    expect(names(after)).toEqual(["Home"]);
    expect((await failure(client.remove(added.id))).code).toBe("not_found");
  });

  it("reports why a folder is gone and accepts a new path", async () => {
    const client = fakeProjects({
      folders: [
        { host: "web", path: "/srv/api" },
        { host: "web", path: "/srv/new" },
      ],
      hosts: () => ["web"],
    });
    const { added } = await client.add({ host: "web", path: "/srv/api" });
    client.removeFolder("web", "/srv/api");
    const checked = await client.check(added.id);
    expect(checked.problem?.kind).toBe("missing");
    expect(checked.git).toBeNull();
    client.setFolder({ host: "web", path: "/srv/api", problem: "unreadable" });
    expect((await client.check(added.id)).problem?.kind).toBe("unreadable");
    client.removeFolder("web", "/srv/api");
    const gone = await failure(client.setPath(added.id, "/srv/nowhere"));
    expect(gone.message).toBe("path: the folder does not exist");
    expect((await client.list())[0]?.path).toBe("/srv/api");
    const moved = await client.setPath(added.id, "/srv/new/");
    expect(moved[0]?.path).toBe("/srv/new");
    expect(moved[0]?.id).toBe(added.id);
    expect((await client.check(added.id)).problem).toBeNull();
  });

  it("refuses a new path another project on the host has", async () => {
    const { client } = rig();
    const a = await client.add({ host: "web", path: "/srv/api", name: "api" });
    await client.add({ host: "web", path: "/srv/web", name: "web" });
    const error = await failure(client.setPath(a.added.id, "/srv/web"));
    expect(error.message).toBe('path: this folder is already the project "web"');
  });

  it("keeps a project whose host is gone and flags it", async () => {
    const { client, current } = rig();
    await client.add({ host: "web", path: "/srv/api" });
    current.splice(current.indexOf("web"), 1);
    const [home, kept] = await client.list();
    expect(home?.home).toBe(true);
    expect(kept?.hostKnown).toBe(false);
    expect(kept?.path).toBe("/srv/api");
    // It cannot get new projects, but can be renamed and removed.
    expect((await failure(client.add({ host: "web", path: "/srv/web" }))).code).toBe("not_found");
    const renamed = await client.rename(kept?.id ?? "", "kept");
    expect(renamed[1]?.name).toBe("kept");
    expect(await client.remove(kept?.id ?? "")).toHaveLength(1);
  });

  it("reorders within one host and never moves Home", async () => {
    const { client } = rig();
    const a = await client.add({ host: "web", path: "/srv/api", name: "a" });
    const b = await client.add({ host: "web", path: "/srv/web", name: "b" });
    await client.add({ host: "web", path: "/srv/docs", name: "c" });
    await client.add({ host: "db", path: "/srv/api", name: "x" });
    await client.add({ path: "/srv/api", name: "local" });
    const moved = await client.move(a.added.id, 2);
    expect(names(moved)).toEqual(["Home", "local", "x", "b", "c", "a"]);
    expect(moved.filter((p) => p.host === "web").map((p) => p.order)).toEqual([0, 1, 2]);
    const first = await client.move(b.added.id, 0);
    expect(names(first)).toEqual(["Home", "local", "x", "b", "c", "a"]);
    expect((await failure(client.move(b.added.id, 3))).code).toBe("invalid_argument");
    expect((await failure(client.move("home", 0))).code).toBe("not_allowed");
    expect((await failure(client.remove("home"))).code).toBe("not_allowed");
    expect((await failure(client.rename("home", "x"))).code).toBe("not_allowed");
    expect((await failure(client.setPath("home", "/tmp"))).code).toBe("not_allowed");
    expect((await client.list())[0]?.id).toBe("home");
  });

  it("project_remove on Home is refused with the reason 'Home holds This computer's shells'", async () => {
    const { client } = rig();
    const error = await failure(client.remove("home"));
    expect(error.code).toBe("not_allowed");
    expect(error.message).toBe("Home holds This computer's shells");
    expect((await client.list())[0]?.id).toBe("home");
  });

  it("checks names and keeps origin apart from anything a tab runs", async () => {
    const { client } = rig();
    const error = await failure(client.add({ host: "web", path: "/srv/api", name: "a\nb" }));
    expect(errorField(error)).toBe("name");
    const made = await client.add({
      host: "web",
      path: "/srv/web",
      name: "  Site ",
      origin: "assignSession",
    });
    expect(made.added.name).toBe("Site");
    expect(made.added.origin).toEqual({ kind: "assignSession" });
    expect((await client.add({ host: "web", path: "/srv/api" })).added.origin).toEqual({
      kind: "manual",
    });
  });

  it("stops at 512 projects on a host and 2 000 in all", async () => {
    const hosts = ["h0", "h1", "h2", "h3", "h4"];
    const folders = hosts.flatMap((host) =>
      Array.from({ length: 520 }, (_, i) => ({ host, path: `/p${i}` })),
    );
    const client = fakeProjects({ folders, hosts: () => hosts });
    await sequentially(512, (i) => client.add({ host: "h0", path: `/p${i}` }));
    const perHost = await failure(client.add({ host: "h0", path: "/p512" }));
    expect(perHost.code).toBe("limit_reached");
    // 512 on each of h1 to h3 would pass 2 000, so h3 gets what is left.
    await sequentially(512, (i) => client.add({ host: "h1", path: `/p${i}` }));
    await sequentially(512, (i) => client.add({ host: "h2", path: `/p${i}` }));
    await sequentially(464, (i) => client.add({ host: "h3", path: `/p${i}` }));
    expect(await client.list()).toHaveLength(2000);
    const all = await failure(client.add({ host: "h4", path: "/p519" }));
    expect(all.code).toBe("limit_reached");
  });
});

describe("path rules added after review", () => {
  it("refuses a `..` segment, which a link in the path would turn into another folder", () => {
    for (const bad of ["/a/..", "/a/link/../y", "/..", "/a/b/../../c"]) {
      expect(() => normalisePath("posix", bad)).toThrow(/no `\.\.`/u);
    }
    for (const bad of ["C:\\a\\..", "C:/a/../b", "\\\\srv\\share\\..\\x"]) {
      expect(() => normalisePath("windows", bad)).toThrow(/no `\.\.`/u);
    }
    expect(normalisePath("posix", "/a/.../b")).toBe("/a/.../b");
    expect(normalisePath("posix", "/a/..b/c..")).toBe("/a/..b/c..");
  });

  it("refuses Windows device names, trailing dots and spaces", () => {
    for (const bad of [
      "C:\\CON",
      "C:\\a\\NUL",
      "C:\\a\\com1.txt",
      "C:\\foo.",
      "C:\\foo ",
      "\\\\srv\\share ",
    ]) {
      expect(() => normalisePath("windows", bad)).toThrow(/^path: /u);
    }
    for (const good of ["C:\\com0", "C:\\com10", "C:\\console", "C:\\.git"]) {
      expect(() => normalisePath("windows", good)).not.toThrow();
    }
    expect(normalisePath("posix", "/CON/foo./bar ")).toBe("/CON/foo./bar ");
  });

  it("refuses direction and line-separator characters", () => {
    for (const char of ["\u2028", "\u202e", "\u2066", "\u200f"]) {
      expect(() => normalisePath("posix", `/a${char}b`)).toThrow(/^path: /u);
    }
  });

  it("folds case by simple pairs and keeps the Kelvin sign apart", async () => {
    const client = fakeProjects({
      localWindows: true,
      folders: [
        { host: null, path: "C:\\Éa" },
        { host: null, path: "C:\\\u212a" },
        { host: null, path: "C:\\k" },
      ],
    });
    await client.add({ path: "C:\\Éa" });
    await expect(client.add({ path: "c:\\éA" })).rejects.toThrow(/already the project/u);
    await client.add({ path: "C:\\\u212a" });
    const both = await client.add({ path: "C:\\k" });
    expect(both.projects).toHaveLength(3);
  });
});

describe("fakeProjects after review", () => {
  it("refuses a network share on This computer and accepts it on a saved host", async () => {
    const local = fakeProjects({ localWindows: true, folders: [] });
    const refused = await failure(local.add({ path: "\\\\srv\\share\\x" }));
    expect(refused.message).toMatch(/^path: a network share/u);
    expect(local.commandsRun()).toBe(0);
    const remote = fakeProjects({
      windowsHosts: ["win"],
      hosts: () => ["win"],
      folders: [{ host: "win", path: "\\\\srv\\share\\x" }],
    });
    const added = await remote.add({ host: "win", path: "\\\\srv\\share\\x" });
    expect(added.added.host).toBe("win");
  });

  it("refuses the home folder as a second project", async () => {
    const client = fakeProjects({
      home: "/home/me",
      folders: [
        { host: null, path: "/home/me" },
        { host: null, path: "/w/a" },
      ],
    });
    const error = await failure(client.add({ path: "/home/me/" }));
    expect(error.message).toBe('path: this folder is already the project "Home"');
    const { added } = await client.add({ path: "/w/a" });
    const moved = await failure(client.setPath(added.id, "/home/me"));
    expect(errorField(moved)).toBe("path");
  });

  it("names a deleted host and says unreachable, not a path error", async () => {
    const hosts = ["web"];
    const client = fakeProjects({
      hosts: () => hosts,
      folders: [
        { host: "web", path: "/a" },
        { host: "web", path: "/b" },
      ],
    });
    const { added } = await client.add({ host: "web", path: "/a" });
    hosts.length = 0;
    const error = await failure(client.setPath(added.id, "/b"));
    expect(error.code).toBe("unavailable");
    expect(error.message).toContain("web");
    expect(errorField(error)).toBeNull();
    const checked = await client.check(added.id);
    expect(checked.problem?.kind).toBe("unreachable");
    expect(checked.problem?.message).toContain("web");
  });
});

describe("fake folder browsing", () => {
  const folders = [
    { host: "web", path: "/srv/api" },
    { host: "web", path: "/srv/web/public" },
    { host: "web", path: "/srv/root", problem: "unreadable" as const },
    { host: "web", path: "/srv/notes.txt", problem: "notADirectory" as const },
    { host: "win", path: "C:\\Work\\App" },
  ];
  const make = () =>
    fakeProjects({
      folders,
      hosts: () => ["web", "win"],
      windowsHosts: ["win"],
      homes: { web: "/srv" },
    });

  it("lists the folders one level down, marks projects and denied ones, and starts at home", async () => {
    const client = make();
    await client.add({ host: "web", path: "/srv/api", name: "API" });
    const view = await client.browse("web", null);
    expect(view.path).toBe("/srv");
    expect(view.parent).toBe("/");
    expect(view.crumbs).toEqual([
      { name: "/", path: "/" },
      { name: "srv", path: "/srv" },
    ]);
    expect(view.folders.map((f) => [f.name, f.denied, f.project?.name ?? null])).toEqual([
      ["api", null, "API"],
      ["root", "permission denied", null],
      ["web", null, null],
    ]);
    expect(client.browsed()).toEqual(["web:/srv"]);
  });

  it("goes up a Windows drive to its root and refuses a folder it cannot list", async () => {
    const client = make();
    const view = await client.browse("win", "C:/Work");
    expect(view.family).toBe("windows");
    expect(view.parent).toBe("C:\\");
    expect(view.folders[0]?.path).toBe("C:\\Work\\App");
    expect((await failure(client.browse("web", "/srv/root"))).message).toMatch(/^path: /u);
    expect((await failure(client.browse("web", "/nope"))).message).toMatch(/does not exist/u);
  });

  it("says a host that is not connected is unavailable until it answers again", async () => {
    const client = make();
    client.setReachable("web", false);
    expect((await failure(client.browse("web", "/srv"))).code).toBe("unavailable");
    expect(await client.checkPath({ kind: "host", host: "web" }, "/srv/api")).toMatchObject({
      kind: "problem",
      problem: { kind: "unreachable" },
    });
    expect((await failure(client.add({ host: "web", path: "/srv/api" }))).code).toBe("unavailable");
    client.setReachable("web", true);
    expect((await client.browse("web", "/srv")).folders).toHaveLength(3);
  });

  it("checks a typed path for each cause apart", async () => {
    const client = make();
    const added = await client.add({ host: "web", path: "/srv/api" });
    const web = { kind: "host", host: "web" } as const;
    expect(await client.checkPath(web, "")).toMatchObject({ kind: "invalid", reason: "empty" });
    expect(await client.checkPath(web, "srv")).toMatchObject({
      kind: "invalid",
      reason: "notAbsolute",
    });
    expect(await client.checkPath(web, "/srv/api/")).toEqual({
      kind: "taken",
      project: { id: added.added.id, name: "api" },
    });
    expect(await client.checkPath({ kind: "project", id: added.added.id }, "/srv/api")).toEqual({
      kind: "ok",
      path: "/srv/api",
    });
    expect(await client.checkPath(web, "/srv/gone")).toMatchObject({
      kind: "problem",
      problem: { kind: "missing" },
    });
    expect(await client.checkPath(web, "/srv/web")).toEqual({ kind: "ok", path: "/srv/web" });
  });
});
