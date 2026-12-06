// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The recent projects in memory for tests and the `e2e` build. It keeps
// the backend's rules: ids as `ProjectId::parse` takes them, Home never
// kept, newest first, at most 50. The `e2e` build keeps them in session
// storage, so a reload finds them as a restart does.

import type { RecentsClient } from "./recents.ts";
import { SessionCommandError } from "./sessions.ts";

const KEY = "tauminus.e2e.recents";
const MAX = 50;
/** Ids as `ProjectId::parse` takes them. */
const ID = /^[A-Za-z0-9_-]{1,64}$/u;

export interface FakeRecents extends RecentsClient {
  /** Makes the next calls fail, as a store that cannot be opened would. */
  fail(failing: boolean): void;
}

function read(storage: Storage | undefined): string[] {
  try {
    const parsed: unknown = JSON.parse(storage?.getItem(KEY) ?? "[]");
    return Array.isArray(parsed) ? parsed.filter((id): id is string => typeof id === "string") : [];
  } catch {
    // An unreadable copy starts empty; this is a test fake.
    return [];
  }
}

export function fakeRecents(options: { storage?: Storage; projects?: string[] } = {}): FakeRecents {
  const { storage } = options;
  let list = options.projects ?? read(storage);
  let failing = false;
  const check = () => {
    if (failing) {
      throw new SessionCommandError({ code: "store_failed", message: "state.db is unavailable" });
    }
  };
  const checkProject = (project: string) => {
    check();
    if (!ID.test(project)) {
      throw new SessionCommandError({
        code: "invalid_argument",
        message: `id ${JSON.stringify(project)} must be 1 to 64 letters, digits, '-' or '_'`,
      });
    }
  };
  const save = (projects: string[]) => {
    list = projects;
    try {
      storage?.setItem(KEY, JSON.stringify(list));
    } catch {
      // The in-memory copy still serves this window.
    }
  };
  return {
    projects: async () => {
      check();
      return list.filter((id) => id !== "home").slice(0, MAX);
    },
    noteProject: async (project) => {
      checkProject(project);
      if (project === "home") return;
      save([project, ...list.filter((id) => id !== project)].slice(0, MAX));
    },
    forgetProject: async (project) => {
      checkProject(project);
      save(list.filter((id) => id !== project));
    },
    fail(next) {
      failing = next;
    },
  };
}
