// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// What an e2e scenario puts in the in-memory hosts and projects before the
// app boots (see e2e/fixtures). Only the `e2e` build loads this module. A
// test sets `window.tauminusSeed` from an init script; no seed means the
// empty start every spec had before.

import type { HostInput, GroupInput } from "./hosts.ts";
import type { FakeProjects } from "./fake-projects.ts";

export interface SeedProject {
  /** A seeded host's id, or `null` for This computer. */
  host: string | null;
  path: string;
  name: string;
}

export interface Seed {
  groups: readonly (GroupInput & { id: string })[];
  hosts: readonly (HostInput & { id: string })[];
  projects: readonly SeedProject[];
  /** This computer's home folder; it writes Windows paths. */
  home?: string;
}

declare global {
  /** Set by a test's init script before the app loads. */
  var tauminusSeed: Seed | undefined;
}

/** The seed a test asked for, if any. */
export function readSeed(): Seed | undefined {
  return globalThis.tauminusSeed;
}

/**
 * Projects for the e2e build: This computer's home and, with a seed, its
 * projects. The home folder and each seeded folder are declared to exist;
 * `add` runs the same checks as a user's. One list per seed, shared by
 * the projects client and the fake sessions. O(P) for P seeded projects.
 */
export function fakeSeededProjects(): Promise<FakeProjects> {
  const seed = readSeed();
  if (seeded === undefined || seeded.seed !== seed) {
    seeded = { seed, projects: seedProjects(seed) };
  }
  return seeded.projects;
}

/** The list made for the current seed. */
let seeded: { seed: Seed | undefined; projects: Promise<FakeProjects> } | undefined;

async function seedProjects(seed: Seed | undefined): Promise<FakeProjects> {
  const { fakeProjects, normalisePath } = await import("./fake-projects.ts");
  const home = seed?.home ?? "/home/me";
  const homeFolder = { host: null, path: home };
  if (!seed) return fakeProjects({ home, folders: [homeFolder] });
  const hostIds = seed.hosts.map((h) => h.id);
  const client = fakeProjects({
    home,
    ...(seed.home === undefined ? {} : { localWindows: true }),
    folders: [homeFolder, ...seed.projects.map((p) => ({ host: p.host, path: p.path }))],
    hosts: () => hostIds,
    ...(globalThis.sessionStorage ? { storage: globalThis.sessionStorage } : {}),
  });
  const savedOrder = readProjectOrder();
  const byHost = new Map<string, SeedProject[]>();
  for (const project of seed.projects) {
    const key = project.host ?? "";
    const list = byHost.get(key) ?? [];
    list.push(project);
    byHost.set(key, list);
  }
  for (const [hostKey, list] of byHost) {
    const order = savedOrder.get(hostKey);
    const family = hostKey === "" && seed.home !== undefined ? "windows" : "posix";
    const norm = (p: SeedProject) => normalisePath(family, p.path);
    const ordered = order
      ? [
          ...order
            .map((path) => list.find((p) => norm(p) === path))
            .filter((p): p is SeedProject => p !== undefined),
          ...list.filter((p) => !order.includes(norm(p))),
        ]
      : list;
    for (const project of ordered) {
      // oxlint-disable-next-line no-await-in-loop -- the fake orders projects as they are added
      await client.add({ host: project.host, path: project.path, name: project.name });
    }
  }
  return client;
}

function readProjectOrder(): Map<string, string[]> {
  const out = new Map<string, string[]>();
  try {
    const raw = globalThis.sessionStorage?.getItem("tauminus.e2e.projectOrder");
    if (!raw) return out;
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) return out;
    for (const [key, value] of Object.entries(parsed)) {
      if (Array.isArray(value)) {
        out.set(
          key,
          value.filter((item): item is string => typeof item === "string"),
        );
      }
    }
  } catch {
    return out;
  }
  return out;
}
