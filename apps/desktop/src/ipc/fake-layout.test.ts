// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { fakeLayout } from "./fake-layout.ts";
import { MAX_FLIPPED } from "./layout.ts";

class MemoryStorage implements Storage {
  #items = new Map<string, string>();
  get length() {
    return this.#items.size;
  }
  clear() {
    this.#items.clear();
  }
  getItem(key: string) {
    return this.#items.get(key) ?? null;
  }
  key(index: number) {
    return [...this.#items.keys()][index] ?? null;
  }
  removeItem(key: string) {
    this.#items.delete(key);
  }
  setItem(key: string, value: string) {
    this.#items.set(key, value);
  }
}

describe("fakeLayout", () => {
  it("starts with hosts open and tab lists closed", async () => {
    expect(await fakeLayout().openBranches()).toEqual({
      hostsOpen: true,
      projectsOpen: false,
      flipped: [],
    });
  });

  it("finds what was saved after a reload of the same storage", async () => {
    const storage = new MemoryStorage();
    const branches = {
      hostsOpen: false,
      projectsOpen: false,
      flipped: [{ kind: "host" as const, id: null }],
    };
    await fakeLayout({ storage }).saveOpenBranches(branches);
    expect(await fakeLayout({ storage }).openBranches()).toEqual(branches);
  });

  it("refuses what the backend refuses", async () => {
    const layout = fakeLayout();
    const twice = { kind: "project" as const, id: "a" };
    await expect(
      layout.saveOpenBranches({ hostsOpen: true, projectsOpen: false, flipped: [twice, twice] }),
    ).rejects.toMatchObject({ code: "invalid_argument" });
    const many = Array.from({ length: MAX_FLIPPED + 1 }, (_, i) => ({
      kind: "project" as const,
      id: `p${i}`,
    }));
    await expect(
      layout.saveOpenBranches({ hostsOpen: true, projectsOpen: false, flipped: many }),
    ).rejects.toMatchObject({ code: "invalid_argument" });
    expect(layout.saves).toBe(0);
  });

  it("refuses an id the backend would not parse", async () => {
    const layout = fakeLayout();
    const save = (node: { kind: "host" | "project"; id: string }) =>
      layout.saveOpenBranches({ hostsOpen: true, projectsOpen: false, flipped: [node] });
    const bad = ["", "a b", "a/b", "é", "x".repeat(65)];
    await Promise.all(
      bad.flatMap((id) =>
        (["host", "project"] as const).map((kind) =>
          expect(save({ kind, id })).rejects.toMatchObject({ code: "invalid_argument" }),
        ),
      ),
    );
    await save({ kind: "host", id: "web-1_A" });
    await save({ kind: "project", id: "x".repeat(64) });
    expect(layout.saves).toBe(2);
  });
});
