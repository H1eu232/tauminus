// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { HostView, ProjectView } from "@/ipc/index.ts";

/** Recent projects Start lists at most. */
export const MAX_START_RECENTS = 4;

/** One recent project as Start lists it. */
export interface RecentRow {
  readonly project: ProjectView;
  /** Where it is: "This computer" or the saved host's name. */
  readonly where: string;
}

/**
 * The recent projects Start lists, newest first, at most four. An id whose
 * project is gone, whose saved host was deleted, or that is Home, is left
 * out; the next ones move up. O(r + p + h) for r ids, p projects, h hosts.
 */
export function recentRows(
  ids: readonly string[],
  projects: readonly ProjectView[],
  hosts: readonly Pick<HostView, "id" | "label">[],
): RecentRow[] {
  const byId = new Map(projects.map((p) => [p.id, p]));
  const labels = new Map(hosts.map((h) => [h.id, h.label]));
  const rows: RecentRow[] = [];
  for (const id of ids) {
    if (rows.length === MAX_START_RECENTS) break;
    const project = byId.get(id);
    if (!project || project.home) continue;
    if (project.host === null) {
      rows.push({ project, where: "This computer" });
      continue;
    }
    const label = project.hostKnown ? labels.get(project.host) : undefined;
    if (label !== undefined) rows.push({ project, where: label });
  }
  return rows;
}
