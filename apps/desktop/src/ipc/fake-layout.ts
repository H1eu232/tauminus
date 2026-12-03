// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The device layout in memory for tests and the `e2e` build. It keeps the
// backend's bounds (at most 512 flipped nodes, none twice, ids as the
// backend parses them). The `e2e` build
// keeps it in session storage, so a reload finds the open branches and the
// sidebar as a restart does. A sidebar width is checked and clamped as the
// backend does.

import {
  MAX_FLIPPED,
  type LayoutClient,
  type OpenBranchesSpec,
  type SidebarSpec,
} from "./layout.ts";
import { SessionCommandError } from "./sessions.ts";

const KEY = "tauminus.e2e.layout";
const SIDEBAR_KEY = "tauminus.e2e.sidebar";
/** The backend's bounds for the tree's width (`tauminus_domain::sidebar`). */
const MIN_WIDTH = 184;
const MAX_WIDTH = 420;
const DEFAULT_WIDTH = 256;
const DEFAULT: OpenBranchesSpec = { hostsOpen: true, projectsOpen: false, flipped: [] };

export interface FakeLayout extends LayoutClient {
  /** How many saves the client took, for tests. */
  readonly saves: number;
  /** Makes the next calls fail, as a store that cannot be opened would. */
  fail(failing: boolean): void;
}

/** Ids as `HostId::parse` and `ProjectId::parse` take them. */
const ID = /^[A-Za-z0-9_-]{1,64}$/u;

function check(branches: OpenBranchesSpec): void {
  for (const node of branches.flipped) {
    if (node.id !== null && !ID.test(node.id)) {
      throw new SessionCommandError({
        code: "invalid_argument",
        message: `id ${JSON.stringify(node.id)} must be 1 to 64 letters, digits, '-' or '_'`,
      });
    }
  }
  if (branches.flipped.length > MAX_FLIPPED) {
    throw new SessionCommandError({
      code: "invalid_argument",
      message: `at most ${MAX_FLIPPED} branches can differ from their default`,
    });
  }
  const seen = new Set<string>();
  for (const node of branches.flipped) {
    const key = `${node.kind}:${node.id ?? ""}`;
    if (seen.has(key)) {
      throw new SessionCommandError({
        code: "invalid_argument",
        message: "a branch is listed twice",
      });
    }
    seen.add(key);
  }
}

function isBranches(value: unknown): value is OpenBranchesSpec {
  if (typeof value !== "object" || value === null) return false;
  const v: { hostsOpen?: unknown; projectsOpen?: unknown; flipped?: unknown } = value;
  return (
    typeof v.hostsOpen === "boolean" &&
    typeof v.projectsOpen === "boolean" &&
    Array.isArray(v.flipped)
  );
}

function read(storage: Storage | undefined): OpenBranchesSpec | undefined {
  try {
    const text = storage?.getItem(KEY);
    const value: unknown = text ? JSON.parse(text) : undefined;
    return isBranches(value) ? value : undefined;
  } catch {
    return undefined;
  }
}

/** The width as `Sidebar::new` keeps it: clamped, and the default when it is not a number. */
function clampWidth(width: number): number {
  if (!Number.isFinite(width)) return DEFAULT_WIDTH;
  return Math.min(MAX_WIDTH, Math.max(MIN_WIDTH, Math.round(width)));
}

/** The command takes a whole number of px, as its `u32` parses it. */
function checkWidth(width: number): void {
  if (!Number.isInteger(width) || width < 0 || width > 0xffff_ffff) {
    throw new SessionCommandError({
      code: "invalid_argument",
      message: `width ${width} must be a whole number of px`,
    });
  }
}

function isSidebar(value: unknown): value is SidebarSpec {
  if (typeof value !== "object" || value === null) return false;
  const v: { form?: unknown; width?: unknown } = value;
  return (v.form === "tree" || v.form === "rail") && typeof v.width === "number";
}

function readSidebar(storage: Storage | undefined): SidebarSpec | null {
  try {
    const text = storage?.getItem(SIDEBAR_KEY);
    const value: unknown = text ? JSON.parse(text) : null;
    return isSidebar(value) ? { form: value.form, width: clampWidth(value.width) } : null;
  } catch {
    return null;
  }
}

function unavailable(): SessionCommandError {
  return new SessionCommandError({ code: "store_failed", message: "state.db could not be opened" });
}

export function fakeLayout(options: { storage?: Storage } = {}): FakeLayout {
  let saved = read(options.storage);
  let sidebar = readSidebar(options.storage);
  let saves = 0;
  let failing = false;
  return {
    get saves() {
      return saves;
    },
    fail(value) {
      failing = value;
    },
    async openBranches() {
      if (failing) throw unavailable();
      return structuredClone(saved ?? DEFAULT);
    },
    async saveOpenBranches(branches) {
      if (failing) throw unavailable();
      check(branches);
      saves += 1;
      saved = structuredClone(branches);
      try {
        options.storage?.setItem(KEY, JSON.stringify(saved));
      } catch {
        // A full or blocked storage keeps the value in memory only.
      }
    },
    async sidebar() {
      if (failing) throw unavailable();
      return sidebar && { ...sidebar };
    },
    async saveSidebar(spec) {
      if (failing) throw unavailable();
      if (spec.form !== "tree" && spec.form !== "rail") {
        throw new SessionCommandError({
          code: "invalid_argument",
          message: `unknown sidebar form ${JSON.stringify(spec.form)}`,
        });
      }
      checkWidth(spec.width);
      saves += 1;
      sidebar = { form: spec.form, width: clampWidth(spec.width) };
      try {
        options.storage?.setItem(SIDEBAR_KEY, JSON.stringify(sidebar));
      } catch {
        // A full or blocked storage keeps the value in memory only.
      }
    },
  };
}
