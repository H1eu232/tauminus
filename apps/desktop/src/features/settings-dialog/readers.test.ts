// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { BUILTIN_DEFINITIONS, fakeSettings } from "@/ipc/fake-settings.ts";

import { valueOf } from "./appearance.ts";
import { CATALOG, GROUPS } from "./catalog.ts";
import {
  effectiveCloseBehavior,
  effectiveMinimizeBehavior,
  readAgentsRegion,
  readCloseBehavior,
  readHintShown,
  readLaunchMode,
  readMinimizeBehavior,
  readRailLabels,
  readShowAvatars,
} from "./readers.ts";
import { searchEntries } from "./search.ts";

describe("readers", () => {
  it("each setting reads its default, then the stored value", async () => {
    const client = fakeSettings();
    const before = await client.list();
    expect(readLaunchMode(before)).toBe("restore");
    expect(readRailLabels(before)).toBe(true);
    expect(readAgentsRegion(before)).toBe(true);
    expect(readCloseBehavior(before)).toBe("tray");
    expect(readMinimizeBehavior(before)).toBe("taskbar");
    expect(readShowAvatars(before)).toBe(true);
    expect(readHintShown(before)).toBe(false);
    await client.set("appearance.avatars", false);
    await client.set("workspace.onLaunch", "terminal");
    await client.set("start.hintShown", true);
    await client.set("workspace.railLabels", false);
    await client.set("workspace.agentsRegion", false);
    await client.set("workspace.closeButton", "quit");
    await client.set("workspace.minimizeButton", "tray");
    const after = await client.list();
    expect(readLaunchMode(after)).toBe("terminal");
    expect(readRailLabels(after)).toBe(false);
    expect(readAgentsRegion(after)).toBe(false);
    expect(readCloseBehavior(after)).toBe("quit");
    expect(readMinimizeBehavior(after)).toBe("tray");
    expect(readShowAvatars(after)).toBe(false);
    expect(readHintShown(after)).toBe(true);
  });

  it("falls back to the defaults when the store holds none of them", () => {
    expect(readLaunchMode([])).toBe("restore");
    expect(readHintShown([])).toBe(false);
    expect(readRailLabels([])).toBe(true);
    expect(readAgentsRegion([])).toBe(true);
    expect(readCloseBehavior([])).toBe("tray");
    expect(readMinimizeBehavior([])).toBe("taskbar");
    expect(readShowAvatars([])).toBe(true);
  });

  it("Close and Minimize honor the tray setting and fall back when no tray is available", async () => {
    const client = fakeSettings();
    await client.set("workspace.closeButton", "tray");
    await client.set("workspace.minimizeButton", "tray");
    const views = await client.list();
    expect(effectiveCloseBehavior(views, true)).toBe("tray");
    expect(effectiveMinimizeBehavior(views, true)).toBe("tray");
    expect(effectiveCloseBehavior(views, false)).toBe("minimize");
    expect(effectiveMinimizeBehavior(views, false)).toBe("taskbar");
  });
});

describe("transfer queue settings", () => {
  it("are read by the backend queue, with defaults and limits the store enforces", async () => {
    const client = fakeSettings();
    const views = await client.list();
    const value = (id: string) => valueOf(views, id);
    expect(value("files.concurrent")).toBe(3);
    expect(value("files.historyKeep")).toBe(200);
    await expect(client.set("files.concurrent", 0)).rejects.toThrow(/does not accept/);
    await expect(client.set("files.concurrent", 9)).rejects.toThrow(/does not accept/);
    await expect(client.set("files.historyKeep", 201)).rejects.toThrow(/does not accept/);
    await client.set("files.concurrent", 8);
    expect(valueOf(await client.list(), "files.concurrent")).toBe(8);
  });

  it("are catalogued under Files & transfers", () => {
    const ids = CATALOG.filter((e) => e.group === "files").map((e) => e.id);
    expect(ids).toEqual(["files.concurrent", "files.historyKeep", "files.autoSave"]);
  });
});

describe("catalog", () => {
  it("has twelve groups and an entry for a setting the store defines", () => {
    expect(GROUPS).toHaveLength(12);
    const ids = new Set(BUILTIN_DEFINITIONS.map((d) => d.id));
    for (const entry of CATALOG) expect(ids.has(entry.id)).toBe(true);
    expect(new Set(CATALOG.map((e) => e.id)).size).toBe(CATALOG.length);
    expect(CATALOG.some((e) => e.id.includes("language"))).toBe(false);
  });

  it("offers an unavailable choice only with a reason", () => {
    for (const entry of CATALOG) {
      for (const reason of Object.values(entry.unavailableOptions ?? {})) {
        expect(reason.length).toBeGreaterThan(10);
      }
    }
  });

  it("copy has no middle dot connector and no em dash", () => {
    const text = JSON.stringify([CATALOG, GROUPS]);
    expect(text).not.toContain(" · ");
    expect(text).not.toContain("—");
  });
});

describe("searchEntries", () => {
  it("needs every word, ignores case, and returns nothing for an empty query", () => {
    expect(searchEntries(CATALOG, "")).toEqual([]);
    expect(searchEntries(CATALOG, "   ")).toEqual([]);
    expect(searchEntries(CATALOG, "INTERFACE font").map((e) => e.id)).toEqual([
      "appearance.uiFont",
      "appearance.uiSize",
    ]);
    expect(searchEntries(CATALOG, "typeface").map((e) => e.id)).toEqual([
      "appearance.uiFont",
      "terminal.font",
    ]);
    expect(searchEntries(CATALOG, "interface zzz")).toEqual([]);
    expect(searchEntries(CATALOG, "appearance")).toHaveLength(6);
    expect(searchEntries(CATALOG, "github").map((e) => e.id)).toEqual(["appearance.avatars"]);
  });
});
