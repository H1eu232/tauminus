// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";

import { fakeSettings } from "@/ipc/fake-settings.ts";

import { SettingsHub } from "./hub.ts";

describe("SettingsHub.load", () => {
  it("tells the shell what it read", async () => {
    const changed = vi.fn<() => void>();
    const settings = fakeSettings();
    await settings.set("appearance.avatars", false);
    const hub = new SettingsHub(settings, document.createElement("div"), changed);
    await hub.load();
    expect(changed).toHaveBeenCalledOnce();
    expect(hub.showAvatars).toBe(false);
  });

  it("tells the shell when the read fails, with avatars off as in the backend", async () => {
    const changed = vi.fn<() => void>();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const settings = { ...fakeSettings(), list: () => Promise.reject(new Error("no store")) };
    const hub = new SettingsHub(settings, document.createElement("div"), changed);
    await hub.load();
    warn.mockRestore();
    expect(changed).toHaveBeenCalledOnce();
    expect(hub.showAvatars).toBe(false);
  });
});
