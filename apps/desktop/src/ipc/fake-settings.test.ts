// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { type FakeDefinition, fakeSettings } from "./fake-settings.ts";
import { fromSpec } from "./settings.ts";

const DEFS: FakeDefinition[] = [
  {
    id: "term.font",
    group: "term",
    kind: { type: "int", min: 8, max: 40 },
    default: 13,
    apply: "newSessions",
    host: true,
    device: false,
  },
  {
    id: "term.bell",
    group: "term",
    kind: { type: "bool" },
    default: false,
    apply: "now",
    host: true,
    device: false,
  },
  {
    id: "files.depth",
    group: "files",
    kind: { type: "int", min: 1, max: 8 },
    default: 3,
    apply: "apply",
    host: false,
    device: false,
  },
];

const value = (list: Awaited<ReturnType<ReturnType<typeof fakeSettings>["list"]>>, id: string) => {
  const view = list.find((v) => v.id === id);
  return view ? [fromSpec(view.value), view.source] : undefined;
};

describe("fake settings client", () => {
  it("a host inherits the app value until overridden, and clearing brings it back", async () => {
    const s = fakeSettings(undefined, DEFS);
    await s.set("term.font", 16);
    expect(value(await s.list("a"), "term.font")).toEqual([16, "app"]);
    await s.override("a", "term.font", 20);
    expect(value(await s.list("a"), "term.font")).toEqual([20, "host"]);
    expect(value(await s.list("b"), "term.font")).toEqual([16, "app"]);
    await s.clearOverride("a", "term.font");
    expect(value(await s.list("a"), "term.font")).toEqual([16, "app"]);
  });

  it("a write in host scope never changes the app value", async () => {
    const s = fakeSettings(undefined, DEFS);
    await s.set("term.bell", true);
    await s.override("a", "term.bell", false);
    expect(value(await s.list(), "term.bell")).toEqual([true, "app"]);
  });

  it("refuses host scope for a setting without the host flag", async () => {
    const s = fakeSettings(undefined, DEFS);
    await expect(s.override("a", "files.depth", 2)).rejects.toThrow(/not overridable/u);
    await expect(s.clearOverride("a", "files.depth")).rejects.toThrow(/not overridable/u);
  });

  it("rejects a value of the wrong type or range, and an unknown id", async () => {
    const s = fakeSettings(undefined, DEFS);
    await expect(s.set("term.font", 99)).rejects.toThrow(/does not accept/u);
    await expect(s.set("term.font", "big")).rejects.toThrow(/does not accept/u);
    await expect(s.set("nope", 1)).rejects.toThrow(/no setting/u);
  });

  it("resets one group in one scope and leaves the rest", async () => {
    const s = fakeSettings(undefined, DEFS);
    await s.set("term.font", 16);
    await s.set("files.depth", 5);
    await s.override("a", "term.font", 20);
    await s.override("b", "term.font", 22);
    await s.resetGroup("term", "a");
    expect(value(await s.list("a"), "term.font")).toEqual([16, "app"]);
    expect(value(await s.list("b"), "term.font")).toEqual([22, "host"]);
    await s.resetGroup("term");
    expect(value(await s.list(), "term.font")).toEqual([13, "default"]);
    expect(value(await s.list("b"), "term.font")).toEqual([22, "host"]);
    expect(value(await s.list(), "files.depth")).toEqual([5, "app"]);
    await expect(s.resetGroup("nope")).rejects.toThrow(/no group/u);
  });

  it("sets on a compare that matches and refuses one that does not", async () => {
    const client = fakeSettings(undefined, DEFS);
    // Nothing saved: the value `list` shows is the default.
    expect(value(await client.setIf("term.font", 13, 16), "term.font")).toEqual([16, "app"]);
    // Another writer lands between the read and the conditional write.
    await client.set("term.font", 20);
    await expect(client.setIf("term.font", 16, 18)).rejects.toMatchObject({ code: "stale" });
    await expect(client.setIf("term.font", 16, undefined)).rejects.toMatchObject({
      code: "stale",
    });
    expect(value(await client.list(), "term.font")).toEqual([20, "app"]);
    // `undefined` removes the App value.
    const list = await client.setIf("term.font", 20, undefined);
    expect(value(list, "term.font")).toEqual([13, "default"]);
    await expect(client.setIf("term.font", 13, 99)).rejects.toThrow(/does not accept/);
  });

  it("keeps its state in storage so a reload finds it", async () => {
    const data = new Map<string, string>();
    const storage: Storage = {
      length: 0,
      key: () => null,
      getItem: (k: string) => data.get(k) ?? null,
      setItem: (k: string, v: string) => void data.set(k, v),
      removeItem: (k: string) => void data.delete(k),
      clear: () => data.clear(),
    };
    await fakeSettings(storage, DEFS).set("term.font", 18);
    expect(value(await fakeSettings(storage, DEFS).list(), "term.font")).toEqual([18, "app"]);
  });
});
