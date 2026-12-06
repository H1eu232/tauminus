// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, test } from "vitest";

import { FAILED_SAVE, autoSave, saveAsNameError, savePill } from "./save-state.ts";

const facts = { readOnly: false, dirty: false, saving: false, failed: false };

describe("savePill", () => {
  test("reads Saved with the time, Saving, Unsaved or Not saved", () => {
    const at = new Date(2026, 11, 5, 14, 5).getTime();
    expect(savePill(facts)).toEqual({ tone: "ok", text: "Saved" });
    expect(savePill({ ...facts, savedAt: at })).toEqual({ tone: "ok", text: "Saved 14:05" });
    expect(savePill({ ...facts, dirty: true })).toEqual({ tone: "warn", text: "Unsaved" });
    expect(savePill({ ...facts, dirty: true, saving: true })).toEqual({
      tone: "busy",
      text: "Saving",
    });
    expect(savePill({ ...facts, dirty: true, failed: true, savedAt: at })).toEqual({
      tone: "err",
      text: "Not saved",
    });
    // While a retry writes, it says so; a write never shows Saved before the host confirms.
    expect(savePill({ ...facts, dirty: true, failed: true, saving: true }).text).toBe("Saving");
    expect(savePill({ ...facts, readOnly: true, dirty: true }).text).toBe("Read-only");
  });
});

describe("autoSave", () => {
  const on = { setting: true, readOnly: false, failed: false };

  test("runs when the setting is on, the file writable and the host allows it", () => {
    expect(autoSave(on)).toEqual({ on: true });
  });

  test("is off without a reason when the setting is off or the file is read-only", () => {
    expect(autoSave({ ...on, setting: false })).toEqual({ on: false });
    expect(autoSave({ ...on, readOnly: true, hostManual: "Guarded" })).toEqual({ on: false });
  });

  test("a guarded or production host saves by hand, and says why", () => {
    expect(autoSave({ ...on, hostManual: "Production hosts never auto save." })).toEqual({
      on: false,
      manual: "Production hosts never auto save.",
    });
  });

  test("a failed save turns it off until a save by hand succeeds", () => {
    expect(autoSave({ ...on, failed: true })).toEqual({ on: false, manual: FAILED_SAVE });
    // The host's reason comes first: it stays after the failure is gone.
    expect(autoSave({ ...on, failed: true, hostManual: "Guarded" }).manual).toBe("Guarded");
  });
});

describe("saveAsNameError", () => {
  test("takes a new name in the same folder", () => {
    expect(saveAsNameError("app.copy.ts", "app.ts")).toBeUndefined();
    expect(saveAsNameError(".env.local", ".env")).toBeUndefined();
  });

  test("refuses an empty name, a path, dots, control or bidi characters and the same name", () => {
    expect(saveAsNameError("", "app.ts")).toBe("A name is required.");
    expect(saveAsNameError("   ", "app.ts")).toBe("A name is required.");
    for (const name of ["src/app.ts", "a\\b", ".", "..", "a\u0007b", "a\u202eb", "a:b"]) {
      expect(saveAsNameError(name, "app.ts")).toBe("The name contains forbidden characters.");
    }
    expect(saveAsNameError("app.ts", "app.ts")).toBe("That is this file's name. Choose a new one.");
  });
});
