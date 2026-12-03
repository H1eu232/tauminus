// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The projects the host tree shows, Home first, then by host and order, as
// the backend lists them. Without a client, or while the list cannot be
// read, This computer still shows Home, so its tabs stay in reach.

import type { ProjectCheck, ProjectView, ProjectsClient } from "@/ipc/index.ts";
import { HOME_PROJECT } from "@/features/workspace/workspace.ts";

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
    if (!this.#client) throw new Error("Project storage is unavailable");
    const projects = await this.#client.remove(id);
    this.#loads++;
    this.#set({ status: "ready", projects });
  }

  #set(snapshot: ProjectsSnapshot): void {
    this.#snapshot = snapshot;
    for (const listener of this.#listeners) listener();
  }
}
