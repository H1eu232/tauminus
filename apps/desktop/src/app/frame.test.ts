// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import {
  INSPECTOR_WIDTH,
  MAIN_MIN,
  SIDEBAR_WIDTH,
  frameMode,
  statusHostOf,
  statusText,
} from "./frame.ts";

describe("frameMode", () => {
  it("is wide at sidebar + inspector + 520 px", () => {
    const edge = SIDEBAR_WIDTH + INSPECTOR_WIDTH + MAIN_MIN;
    expect(frameMode(edge)).toBe("wide");
    expect(frameMode(edge + 400)).toBe("wide");
    expect(frameMode(edge - 1)).toBe("medium");
  });

  it("is medium at sidebar + 520 px", () => {
    const edge = SIDEBAR_WIDTH + MAIN_MIN;
    expect(frameMode(edge)).toBe("medium");
    expect(frameMode(edge - 1)).toBe("narrow");
  });

  it("is narrow below, down to nothing", () => {
    expect(frameMode(0)).toBe("narrow");
    expect(frameMode(390)).toBe("narrow");
  });

  it("follows the widths it is given", () => {
    expect(frameMode(1000, 200, 280)).toBe("wide");
    expect(frameMode(999, 200, 280)).toBe("medium");
    expect(frameMode(719, 200, 280)).toBe("narrow");
  });
});

describe("the status bar text", () => {
  it("says Local shell for This computer", () => {
    expect(statusText(statusHostOf(undefined))).toBe("Local shell");
    expect(statusText(statusHostOf({ kind: "local", project: "home" }))).toBe("Local shell");
  });

  it("names the selected host otherwise", () => {
    const target = {
      destination: { user: "me", host: "10.0.0.2", port: 22 },
      route: { kind: "direct" as const },
    };
    expect(statusText(statusHostOf({ kind: "host", hostId: "h1", label: "db", target }))).toBe(
      "db",
    );
    expect(statusText(statusHostOf({ kind: "telnet", hostId: "h2", label: "router" }))).toBe(
      "router",
    );
    expect(statusText(statusHostOf({ kind: "ssh", target }))).toBe("me@10.0.0.2");
  });
});
