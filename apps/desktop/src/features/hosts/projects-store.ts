// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The projects the host tree shows, Home first, then by host and order, as
// the backend lists them. Without a client, or while the list cannot be
// read, This computer still shows Home, so its tabs stay in reach.

import type {
  AddedProjectView,
  BrowseView,
  CheckFor,
  PathCheckView,
  ProjectAddInput,
  ProjectCheck,
  ProjectMoveTarget,
  ProjectView,
  ProjectsClient,
} from "@/ipc/index.ts";
import type { PromptHandler } from "@/ipc/sessions.ts";
import { HOME_PROJECT } from "@/features/workspace/workspace.ts";

import type { MoveOutcome } from "./reorder.ts";

export interface ProjectsSnapshot {
  readonly status: "loading" | "ready" | "failed";
  readonly projects: readonly ProjectView[];
  readonly error?: string;
}

/** Home as the tree shows it when the list is not in. */
export const HOME_ONLY: readonly ProjectView[] = [
  {
    id: HOME_PROJECT,
    host: null,
    hostKnown: true,
    path: "",
    name: "Home",
    origin: { kind: "manual" },
    order: 0,
    home: true,
  },
];

export class ProjectsStore {
  readonly #client: ProjectsClient | undefined;
  readonly #listeners = new Set<() => void>();
  #snapshot: ProjectsSnapshot;
  #loads = 0;
  #moveQueue: Promise<unknown> = Promise.resolve();

  constructor(client?: ProjectsClient) {
    this.#client = client;
    this.#snapshot = client
      ? { status: "loading", projects: HOME_ONLY }
      : { status: "ready", projects: HOME_ONLY };
  }

  subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  getSnapshot = (): ProjectsSnapshot => this.#snapshot;

  /**
   * Reads the list again. Only the last of overlapping loads lands. A list
   * that failed shows as loading again while it is read.
   */
  async load(): Promise<void> {
    if (!this.#client) return;
    const load = ++this.#loads;
    if (this.#snapshot.status === "failed") this.#set({ status: "loading", projects: HOME_ONLY });
    try {
      const projects = await this.#client.list();
      if (load !== this.#loads) return;
      this.#set({ status: "ready", projects });
    } catch (error) {
      if (load !== this.#loads) return;
      this.#set({
        status: "failed",
        projects: HOME_ONLY,
        error: error instanceof Error ? error.message : String(error),
      });
    }
  }

  /** Inspect a local folder without opening a connection to a saved host. */
  async checkLocal(project: ProjectView): Promise<ProjectCheck | undefined> {
    if (project.host === null && project.path) return this.#client?.check(project.id);
    return undefined;
  }

  async remove(id: string): Promise<void> {
    this.#landed(await this.#needClient().remove(id));
  }

  /** Adds a project after the backend checked its folder; lists it at once. */
  async add(input: ProjectAddInput): Promise<AddedProjectView> {
    const added = await this.#needClient().add(input);
    this.#landed(added.projects);
    return added;
  }

  async rename(id: string, name: string): Promise<void> {
    this.#landed(await this.#needClient().rename(id, name));
  }

  /** Open tabs keep their folder: only the project's path changes. */
  async setPath(id: string, path: string): Promise<void> {
    this.#landed(await this.#needClient().setPath(id, path));
  }

  async browse(host: string | null, path: string | null): Promise<BrowseView> {
    return this.#needClient().browse(host, path);
  }

  async checkPath(target: CheckFor, path: string): Promise<PathCheckView> {
    return this.#needClient().checkPath(target, path);
  }

  /** Logs in to a saved host for browsing, asking `onPrompt` what it needs. */
  async connect(host: string, onPrompt: PromptHandler): Promise<void> {
    return this.#needClient().connect(host, onPrompt);
  }

  #needClient(): ProjectsClient {
    if (!this.#client) throw new Error("Project storage is unavailable");
    return this.#client;
  }

  /** A list a change returned wins over any load still in flight. */
  #landed(projects: readonly ProjectView[]): void {
    this.#loads++;
    this.#set({ status: "ready", projects });
  }

  /**
   * Moves stored project `id` to 0-based `position` among its host's stored
   * projects, serialized so rapid drags/keys stay ordered and supersede any
   * older in-flight `load()`.
   */
  move(id: string, position: number): Promise<MoveOutcome | undefined> {
    return this.#enqueueMove(async () => {
      if (!this.#client) return undefined;
      const before = this.#snapshot.projects.find((p) => p.id === id);
      if (!before || before.home) return undefined;
      const siblings = this.#storedOnHost(before.host);
      const from = siblings.findIndex((p) => p.id === id);
      if (from < 0 || from === position) return undefined;
      const projects = await this.#client.move(id, position);
      // Invalidate any older load that started before this move committed.
      this.#loads += 1;
      this.#set({ status: "ready", projects });
      const updated = this.#storedOnHost(before.host);
      const index = updated.findIndex((p) => p.id === id);
      return index < 0 || index === from ? undefined : { index, total: updated.length };
    });
  }

  /**
   * Moves stored project `id` before/after `targetId` (or after Home when
   * `targetId === null`), sending the anchor through IPC so the backend
   * resolves it under the same lock that commits sync updates.
   */
  moveRelative(
    id: string,
    targetId: string | null,
    after: boolean,
  ): Promise<MoveOutcome | undefined> {
    return this.#enqueueMove(async () => {
      if (!this.#client) return undefined;
      const before = this.#snapshot.projects.find((p) => p.id === id);
      if (!before || before.home) return undefined;
      const target: ProjectMoveTarget =
        targetId === null
          ? { kind: "afterHome" }
          : after
            ? { kind: "after", id: targetId }
            : { kind: "before", id: targetId };
      const result = await this.#client.moveRelative(id, target);
      this.#loads += 1;
      this.#set({ status: "ready", projects: result.projects });
      if (!result.moved) return undefined;
      const updated = this.#storedOnHost(before.host);
      const index = updated.findIndex((p) => p.id === id);
      return index < 0 ? undefined : { index, total: updated.length };
    });
  }

  /**
   * Moves stored project `id` one slot up (`-1`) or down (`1`) within its own
   * host, sending the direction through IPC so the backend resolves the
   * adjacent sibling under the same lock that commits sync updates.
   */
  step(id: string, delta: -1 | 1): Promise<MoveOutcome | undefined> {
    return this.#enqueueMove(async () => {
      if (!this.#client) return undefined;
      const current = this.#snapshot.projects.find((p) => p.id === id);
      if (!current || current.home) return undefined;
      const target: ProjectMoveTarget = delta < 0 ? { kind: "stepUp" } : { kind: "stepDown" };
      const result = await this.#client.moveRelative(id, target);
      this.#loads += 1;
      this.#set({ status: "ready", projects: result.projects });
      if (!result.moved) return undefined;
      const updated = this.#storedOnHost(current.host);
      const index = updated.findIndex((p) => p.id === id);
      return index < 0 ? undefined : { index, total: updated.length };
    });
  }

  #storedOnHost(host: string | null): ProjectView[] {
    return this.#snapshot.projects.filter((p) => p.host === host && !p.home);
  }

  #enqueueMove<T>(task: () => Promise<T>): Promise<T> {
    const run = this.#moveQueue.then(task, task);
    this.#moveQueue = run.then(
      () => undefined,
      () => undefined,
    );
    return run;
  }

  #set(snapshot: ProjectsSnapshot): void {
    this.#snapshot = snapshot;
    for (const listener of this.#listeners) listener();
  }
}
