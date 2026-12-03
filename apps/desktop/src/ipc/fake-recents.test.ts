// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { fakeRecents } from "./fake-recents.ts";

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

describe("fakeRecents", () => {
  it("keeps the backend's order and rules", async () => {
    const recents = fakeRecents();
    await recents.noteProject("api");
    await recents.noteProject("web");
    await recents.noteProject("api");
    await recents.noteProject("home");
    expect(await recents.projects()).toEqual(["api", "web"]);
    await expect(recents.noteProject("../etc")).rejects.toMatchObject({
      code: "invalid_argument",
    });
  });

  it("keeps at most 50, and survives a reload through its storage", async () => {
    const storage = new MemoryStorage();
    const first = fakeRecents({ storage });
    for (let i = 0; i < 60; i += 1) {
      // oxlint-disable-next-line no-await-in-loop -- the order of notes is the order kept
      await first.noteProject(`p${i}`);
    }
    const again = fakeRecents({ storage });
    const listed = await again.projects();
    expect(listed).toHaveLength(50);
    expect(listed[0]).toBe("p59");
  });

  it("fails as a store that cannot be opened", async () => {
    const recents = fakeRecents();
    recents.fail(true);
    await expect(recents.projects()).rejects.toMatchObject({ code: "store_failed" });
  });
});
