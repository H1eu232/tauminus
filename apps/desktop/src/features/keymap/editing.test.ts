// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import {
  changedCount,
  defaultsOf,
  isChanged,
  isShellKey,
  loadKeymap,
  overridesFor,
  plan,
  recordKey,
  withBindings,
  withoutPlatform,
} from "./editing.ts";
import { ACTIONS, type Platform, defaultBindings } from "./keymap.ts";

const key = (
  code: string,
  value: string,
  mods: Partial<Record<"ctrl" | "alt" | "shift" | "meta" | "altGraph", boolean>> = {},
) => ({
  code,
  key: value,
  ctrlKey: mods.ctrl ?? false,
  altKey: mods.alt ?? false,
  shiftKey: mods.shift ?? false,
  metaKey: mods.meta ?? false,
  getModifierState: (name: "AltGraph") => name === "AltGraph" && (mods.altGraph ?? false),
});

const PLATFORMS: readonly Platform[] = ["other", "mac"];

describe("the saved form", () => {
  it("reads nothing saved as the defaults", () => {
    for (const text of [undefined, "", "{}", "  "]) {
      const { keymap, problems } = loadKeymap(text, "other");
      expect(problems).toEqual([]);
      expect(keymap.chords("tab.new")).toEqual(["ctrl+shift+t"]);
    }
  });

  it("keeps a section per platform", () => {
    const text = JSON.stringify({ other: { "tab.new": ["ctrl+alt+n"] }, mac: { "tab.new": [] } });
    expect(loadKeymap(text, "other").keymap.chords("tab.new")).toEqual(["ctrl+alt+n"]);
    expect(loadKeymap(text, "mac").keymap.chords("tab.new")).toEqual([]);
  });

  it("reads the old flat form as this platform and moves it into its section on a write", () => {
    const old = JSON.stringify({ "tab.new": ["Ctrl+Alt+N"] });
    expect(loadKeymap(old, "other").keymap.chords("tab.new")).toEqual(["ctrl+alt+n"]);
    const next = withBindings(old, "other", new Map([["tab.close", ["ctrl+alt+w"]]]));
    expect(JSON.parse(next ?? "")).toEqual({
      other: { "tab.new": ["ctrl+alt+n"], "tab.close": ["ctrl+alt+w"] },
    });
  });

  it("normalizes the chords of an old flat entry and keeps what does not parse", () => {
    const old = JSON.stringify({
      "tab.new": ["Ctrl+Alt+N", " Shift + Ctrl + T ", "Ctrl+Nope"],
      "tab.close": "Ctrl+W",
    });
    const next = withBindings(old, "other", new Map());
    expect(JSON.parse(next ?? "")).toEqual({
      other: { "tab.new": ["ctrl+alt+n", "ctrl+shift+t", "Ctrl+Nope"], "tab.close": "Ctrl+W" },
    });
  });

  it("lets the platform section win over an old flat entry", () => {
    const text = JSON.stringify({ "tab.new": ["ctrl+t"], other: { "tab.new": ["ctrl+alt+t"] } });
    expect(overridesFor(text, "other").overrides["tab.new"]).toEqual(["ctrl+alt+t"]);
  });

  it("reports text it cannot read and falls back to the defaults", () => {
    for (const text of ["not json", "[1]", '"x"', JSON.stringify({ other: [] })]) {
      const { keymap, problems } = loadKeymap(text, "other");
      expect([text, problems.length]).toEqual([text, 1]);
      expect(keymap.chords("tab.new")).toEqual(["ctrl+shift+t"]);
    }
  });

  it("keeps the other platform's section on every write", () => {
    const text = JSON.stringify({ mac: { "tab.new": ["meta+n"] } });
    const next = withBindings(text, "other", new Map([["tab.new", ["ctrl+alt+n"]]]));
    expect(JSON.parse(next ?? "")).toEqual({
      mac: { "tab.new": ["meta+n"] },
      other: { "tab.new": ["ctrl+alt+n"] },
    });
    expect(JSON.parse(withoutPlatform(next, "other") ?? "")).toEqual({
      mac: { "tab.new": ["meta+n"] },
    });
  });

  it("saves nothing when every binding is back to its default", () => {
    const text = JSON.stringify({ other: { "tab.new": ["ctrl+alt+n"] } });
    expect(withBindings(text, "other", new Map([["tab.new", undefined]]))).toBeUndefined();
    expect(withoutPlatform(JSON.stringify({ "tab.new": ["ctrl+t"] }), "other")).toBeUndefined();
  });

  it("counts the actions that differ from their defaults", () => {
    expect(changedCount(undefined, "other")).toBe(0);
    const text = JSON.stringify({ other: { "tab.new": [], "tab.close": ["ctrl+shift+w"] } });
    // tab.close is saved but equals its default, so it is not a change.
    expect(changedCount(text, "other")).toBe(1);
    const { keymap } = loadKeymap(text, "other");
    expect(isChanged(keymap, "tab.new", "other")).toBe(true);
    expect(isChanged(keymap, "tab.close", "other")).toBe(false);
  });
});

describe("recordKey", () => {
  it("takes a chord with Ctrl, Alt or Cmd", () => {
    expect(recordKey(key("KeyN", "N", { ctrl: true, alt: true }), "other")).toEqual({
      kind: "chord",
      chord: "ctrl+alt+n",
    });
    expect(recordKey(key("KeyB", "b", { alt: true }), "other")).toEqual({
      kind: "chord",
      chord: "alt+b",
    });
    expect(recordKey(key("KeyJ", "j", { meta: true }), "mac")).toEqual({
      kind: "chord",
      chord: "meta+j",
    });
  });

  it("takes a function key on its own", () => {
    expect(recordKey(key("F5", "F5"), "other")).toEqual({ kind: "chord", chord: "f5" });
    expect(recordKey(key("F12", "F12", { ctrl: true }), "other")).toEqual({
      kind: "chord",
      chord: "ctrl+f12",
    });
    // Shift alone is not enough: the key is no longer bare, and Shift is no app modifier.
    expect(recordKey(key("F12", "F12", { shift: true }), "other").kind).toBe("refused");
  });

  it("refuses a plain or Shift key, which would take a character from the terminal", () => {
    for (const event of [
      key("KeyA", "a"),
      key("KeyA", "A", { shift: true }),
      key("Enter", "Enter"),
      key("ArrowLeft", "ArrowLeft", { shift: true }),
      key("Digit1", "!", { shift: true }),
    ]) {
      expect([event.code, recordKey(event, "other").kind]).toEqual([event.code, "refused"]);
    }
    const mac = recordKey(key("KeyA", "a"), "mac");
    expect(mac).toEqual({
      kind: "refused",
      reason: "Use ⌘, ⌃ or ⌥ with a key, or a function key on its own.",
    });
  });

  it("refuses the terminal's own keys and names them", () => {
    expect(recordKey(key("KeyR", "r", { ctrl: true }), "other")).toEqual({
      kind: "refused",
      reason: "Ctrl+R stays with the terminal (Reverse search).",
    });
    expect(recordKey(key("KeyC", "c", { ctrl: true }), "mac").kind).toBe("refused");
    expect(recordKey(key("KeyL", "l", { ctrl: true }), "other").kind).toBe("refused");
  });

  it("refuses keys the system takes first", () => {
    expect(recordKey(key("F4", "F4", { alt: true }), "other").kind).toBe("refused");
    expect(recordKey(key("KeyQ", "q", { meta: true }), "mac").kind).toBe("refused");
  });

  it("cancels on Escape, lets Tab move on and waits on a modifier alone", () => {
    expect(recordKey(key("Escape", "Escape"), "other")).toEqual({ kind: "cancel" });
    expect(recordKey(key("Escape", "Escape", { ctrl: true }), "other")).toEqual({
      kind: "cancel",
    });
    expect(recordKey(key("Tab", "Tab"), "other")).toEqual({ kind: "leave" });
    expect(recordKey(key("Tab", "Tab", { shift: true }), "other")).toEqual({ kind: "leave" });
    expect(recordKey(key("ControlLeft", "Control", { ctrl: true }), "other")).toEqual({
      kind: "wait",
    });
    expect(recordKey(key("AltRight", "AltGraph"), "other")).toEqual({ kind: "wait" });
  });

  it("refuses AltGr, which types a character", () => {
    const got = recordKey(key("KeyQ", "@", { ctrl: true, alt: true, altGraph: true }), "other");
    expect(got.kind).toBe("refused");
  });

  it("records the physical key when an input method hides the letter", () => {
    // Vietnamese Telex and a Russian layout: the printed key is not a Latin letter.
    expect(recordKey(key("KeyD", "Process", { ctrl: true, alt: true }), "other")).toEqual({
      kind: "chord",
      chord: "ctrl+alt+d",
    });
    expect(recordKey(key("KeyN", "т", { ctrl: true, alt: true }), "other")).toEqual({
      kind: "chord",
      chord: "ctrl+alt+n",
    });
  });
});

describe("isShellKey", () => {
  it("names the keys the shell uses for editing", () => {
    const chords = [
      "ctrl+k",
      "ctrl+a",
      "ctrl+bracketleft",
      "ctrl+backspace",
      "ctrl+delete",
      "ctrl+arrowleft",
      "ctrl+arrowright",
      "alt+b",
      "alt+period",
      "alt+backspace",
      "alt+delete",
    ];
    expect(chords.filter((chord) => !isShellKey(chord))).toEqual([]);
  });

  it("leaves Ctrl+Shift, Cmd, other arrows and function keys to the app", () => {
    const chords = [
      "ctrl+shift+k",
      "meta+k",
      "ctrl+alt+k",
      "alt+arrowleft",
      "ctrl+arrowup",
      "ctrl+shift+arrowleft",
      "f5",
      "ctrl+tab",
      "ctrl+f5",
    ];
    expect(chords.filter(isShellKey)).toEqual([]);
  });

  it("is never true for a default binding", () => {
    for (const platform of PLATFORMS) {
      for (const chords of Object.values(defaultBindings(platform))) {
        expect(chords.filter(isShellKey)).toEqual([]);
      }
    }
  });
});

describe("plan", () => {
  it("binds a free chord without a clash", () => {
    const { keymap } = loadKeymap(undefined, "other");
    const next = plan(keymap, "other", "vault.open", ["ctrl+alt+v"]);
    expect(next.clashes).toEqual([]);
    expect(next.shellKeys).toEqual([]);
    expect([...next.changes]).toEqual([["vault.open", ["ctrl+alt+v"]]]);
  });

  it("names the action that holds the chord and unassigns it there", () => {
    const { keymap } = loadKeymap(undefined, "other");
    const next = plan(keymap, "other", "vault.open", ["ctrl+shift+t"]);
    expect(next.clashes).toEqual([{ chord: "ctrl+shift+t", owner: "tab.new" }]);
    expect(next.changes.get("tab.new")).toEqual([]);
    const saved = withBindings(undefined, "other", next.changes);
    const after = loadKeymap(saved, "other").keymap;
    expect(after.owner("ctrl+shift+t")).toBe("vault.open");
    expect(after.chords("tab.new")).toEqual([]);
  });

  it("leaves the other action its remaining chords", () => {
    const { keymap } = loadKeymap(undefined, "other");
    const next = plan(keymap, "other", "vault.open", ["ctrl+pagedown"]);
    expect(next.changes.get("tab.next")).toEqual(["ctrl+tab"]);
  });

  it("never clashes with an unassigned action", () => {
    const { keymap } = loadKeymap(undefined, "other");
    expect(keymap.chords("vault.lock")).toEqual([]);
    for (const action of ACTIONS) {
      if (action === "vault.lock") continue;
      const next = plan(keymap, "other", action, ["ctrl+alt+9"]);
      expect(next.clashes).toEqual([]);
    }
  });

  it("stores a reset to the defaults as no entry", () => {
    const text = JSON.stringify({ other: { "tab.new": ["ctrl+alt+n"] } });
    const { keymap } = loadKeymap(text, "other");
    const next = plan(keymap, "other", "tab.new", defaultsOf("tab.new", "other"));
    expect(next.changes.get("tab.new")).toBeUndefined();
    expect(withBindings(text, "other", next.changes)).toBeUndefined();
  });

  it("gives a reset its default back from whoever took it", () => {
    // Close tab was given Ctrl+Shift+T, so New tab lost it.
    const text = JSON.stringify({ other: { "tab.close": ["ctrl+shift+t"], "tab.new": [] } });
    const { keymap } = loadKeymap(text, "other");
    const next = plan(keymap, "other", "tab.new", defaultsOf("tab.new", "other"));
    expect(next.clashes).toEqual([{ chord: "ctrl+shift+t", owner: "tab.close" }]);
    expect(next.changes.get("tab.close")).toEqual([]);
    expect(next.changes.get("tab.new")).toBeUndefined();
  });

  it("flags a chord the shell uses for editing", () => {
    const { keymap } = loadKeymap(undefined, "other");
    expect(plan(keymap, "other", "vault.open", ["ctrl+k"]).shellKeys).toEqual(["ctrl+k"]);
    expect(plan(keymap, "mac", "vault.open", ["alt+b"]).shellKeys).toEqual(["alt+b"]);
  });
});
