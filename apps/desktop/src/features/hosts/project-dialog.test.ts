// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import {
  checkWords,
  displayName,
  familyOfText,
  parentOf,
  projectNameFrom,
  skippedLinksWords,
} from "./project-dialog.ts";

describe("projectNameFrom", () => {
  it("takes the last folder of a POSIX path, as the backend names it", () => {
    expect(projectNameFrom("/srv/app", "posix")).toBe("app");
    expect(projectNameFrom("/srv/app/", "posix")).toBe("app");
    expect(projectNameFrom("/srv/./app/../web//", "posix")).toBe("web");
    expect(projectNameFrom("/srv/a\\b", "posix")).toBe("a\\b");
    expect(projectNameFrom("/srv/my app", "posix")).toBe("my app");
    expect(projectNameFrom("/", "posix")).toBe("/");
    expect(projectNameFrom("/..", "posix")).toBe("/");
    expect(projectNameFrom("", "posix")).toBe("");
    expect(projectNameFrom("   ", "posix")).toBe("");
  });

  it("takes the last folder of a Windows path, with either separator", () => {
    expect(projectNameFrom("C:\\Work\\App", "windows")).toBe("App");
    expect(projectNameFrom("C:/Work/App/", "windows")).toBe("App");
    expect(projectNameFrom("c:\\", "windows")).toBe("C:\\");
    expect(projectNameFrom("C:\\Work\\..", "windows")).toBe("C:\\");
    expect(projectNameFrom("\\\\server\\share", "windows")).toBe("\\\\server\\share");
    expect(projectNameFrom("\\\\server\\share\\app", "windows")).toBe("app");
  });

  it("cuts a long name to 128 characters, counting a surrogate pair once", () => {
    const long = "😀".repeat(130);
    expect(Array.from(projectNameFrom(`/srv/${long}`, "posix"))).toHaveLength(128);
  });
});

describe("parentOf", () => {
  it("goes up one folder, and stops at a root", () => {
    expect(parentOf("/srv/app", "posix")).toBe("/srv");
    expect(parentOf("/srv", "posix")).toBe("/");
    expect(parentOf("/", "posix")).toBeNull();
    expect(parentOf("C:\\Work\\App", "windows")).toBe("C:\\Work");
    expect(parentOf("C:\\Work", "windows")).toBe("C:\\");
    expect(parentOf("C:\\", "windows")).toBeNull();
    expect(parentOf("\\\\server\\share\\app", "windows")).toBe("\\\\server\\share");
    expect(parentOf("\\\\server\\share", "windows")).toBeNull();
  });
});

describe("familyOfText", () => {
  it("reads a drive letter or a share as Windows, anything else as POSIX", () => {
    expect(familyOfText("C:\\x")).toBe("windows");
    expect(familyOfText("d:/x")).toBe("windows");
    expect(familyOfText("\\\\server\\share")).toBe("windows");
    expect(familyOfText("/srv")).toBe("posix");
    expect(familyOfText("srv")).toBe("posix");
  });
});

describe("checkWords", () => {
  it("gives each verdict its own words, with the host's example path", () => {
    expect(checkWords({ kind: "ok", path: "/srv" }, "web", "posix")).toEqual({
      kind: "ok",
      hint: "Folder found on web and readable",
    });
    expect(checkWords({ kind: "invalid", reason: "empty", message: "x" }, "web", "posix")).toEqual({
      kind: "error",
      error: "Enter a folder path",
    });
    expect(
      checkWords({ kind: "invalid", reason: "notAbsolute", message: "x" }, "pc", "windows"),
    ).toEqual({ kind: "error", error: "Use a full path such as C:\\work\\app" });
    expect(
      checkWords(
        { kind: "invalid", reason: "other", message: "the path holds a control character" },
        "web",
        "posix",
      ),
    ).toEqual({ kind: "error", error: "the path holds a control character" });
    expect(
      checkWords({ kind: "taken", project: { id: "p1", name: "api" } }, "web", "posix"),
    ).toEqual({ kind: "taken", error: "api already uses this folder on web", project: "p1" });
    expect(
      checkWords(
        { kind: "problem", problem: { kind: "unreachable", message: "did not answer" } },
        "web",
        "posix",
      ),
    ).toEqual({
      kind: "error",
      error: "Cannot check the folder: web is not connected (did not answer)",
    });
    expect(
      checkWords(
        { kind: "problem", problem: { kind: "unreadable", message: "permission denied" } },
        "web",
        "posix",
      ),
    ).toEqual({ kind: "error", error: "permission denied" });
    // A slow host is not called offline.
    expect(
      checkWords(
        {
          kind: "problem",
          problem: { kind: "timedOut", message: "the host did not answer in time" },
        },
        "web",
        "posix",
      ),
    ).toEqual({
      kind: "error",
      error: "Cannot check the folder: web did not answer in time. Edit the path to try again",
    });
  });
});

describe("displayName", () => {
  it("shows hidden characters as text and keeps the rest", () => {
    expect(displayName("report")).toBe("report");
    expect(displayName("caf\u00e9 \u{1F600} \u0645")).toBe("caf\u00e9 \u{1F600} \u0645");
    expect(displayName("invoice\u202Etxt.exe")).toBe("invoice\\u{202E}txt.exe");
    expect(displayName("a\nb\tc\u0007")).toBe("a\\u{000A}b\\u{0009}c\\u{0007}");
    expect(displayName("x\u200By\u2066z\u061C\uFEFF\u0085")).toBe(
      "x\\u{200B}y\\u{2066}z\\u{061C}\\u{FEFF}\\u{0085}",
    );
  });
});

describe("skippedLinksWords", () => {
  it("counts links left unfollowed, and says nothing for none", () => {
    expect(skippedLinksWords(0)).toBeNull();
    expect(skippedLinksWords(1)).toBe("1 link was not followed. Type the path to use one.");
    expect(skippedLinksWords(1200)).toBe(
      "1,200 links were not followed. Type the path to use one.",
    );
  });
});
