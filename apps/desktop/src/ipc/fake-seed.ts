// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// What an e2e scenario puts in the in-memory hosts and projects before the
// app boots (see e2e/fixtures). Only the `e2e` build loads this module. A
// test sets `window.tauminusSeed` from an init script; no seed means the
// empty start every spec had before.

import type { HostInput, GroupInput } from "./hosts.ts";
import type { SessionInventoryView } from "./bindings.ts";
import type { FakeProjects } from "./fake-projects.ts";

export interface FakeWindow {
  index: number;
  name: string;
  panes: number;
  /** The pane the window shows, when another client replaced the first one. */
  pane?: number;
  startDir?: string | null;
  currentDir?: string | null;
}

export interface FakeSession {
  id: string;
  name: string;
  witness: number;
  attached?: number;
  windows: FakeWindow[];
  placement?: SessionInventoryView["sessions"][number]["placement"];
}

export interface SeedProject {
  /** A seeded host's id, or `null` for This computer. */
  host: string | null;
  path: string;
  name: string;
}

export interface Seed {
  /** External tmux servers present before the workspace opens. */
  runtimes?: Record<string, { instance: string; sessions: FakeSession[] }>;
  groups: readonly (GroupInput & { id: string })[];
  hosts: readonly (HostInput & { id: string })[];
  projects: readonly SeedProject[];
  /** Existing file bytes in the root of a project, for Inspector scenarios. */
  files?: readonly { project: string; name: string; bytes: readonly number[] }[];
  /** Existing folders not already registered as projects; tests still add them through the UI. */
  folders?: readonly { host: string | null; path: string }[];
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

let liveHosts: { seed: Seed | undefined; ids: () => readonly string[] } | undefined;

/** The same inventory the running e2e app edits after loading its seed. */
export function setFakeProjectHosts(ids: () => readonly string[]): void {
  liveHosts = { seed: readSeed(), ids };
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
  const { fakeProjects } = await import("./fake-projects.ts");
  const home = seed?.home ?? "/home/me";
  const homeFolder = { host: null, path: home };
  const initialIds = seed?.hosts.map((host) => host.id) ?? [];
  const hostIds = () => (liveHosts && liveHosts.seed === seed ? liveHosts.ids() : initialIds);
  if (!seed) return fakeProjects({ home, folders: [homeFolder], hosts: hostIds });
  const client = fakeProjects({
    home,
    ...(seed.home === undefined ? {} : { localWindows: true }),
    folders: [
      homeFolder,
      ...(seed.folders ?? []),
      ...seed.projects.map((p) => ({ host: p.host, path: p.path })),
    ],
    hosts: hostIds,
    ...(globalThis.sessionStorage ? { storage: globalThis.sessionStorage } : {}),
  });
  // Stable persisted IDs must win over a seed, including an intentionally empty list.
  if (client.restored) return client;
  for (const project of seed.projects) {
    // oxlint-disable-next-line no-await-in-loop -- seed order is the project order
    await client.add({ host: project.host, path: project.path, name: project.name });
  }
  return client;
}
