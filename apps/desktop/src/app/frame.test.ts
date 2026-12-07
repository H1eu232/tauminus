// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import {
  INSPECTOR_MAX,
  INSPECTOR_MIN,
  INSPECTOR_WIDTH,
  MAIN_MIN,
  SIDEBAR_WIDTH,
  clampInspector,
  frameMode,
  inspectorKeyTo,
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
  });

  it("names a plain agent's host, never the agent", () => {
    const agent = { kind: "plain-agent" as const, label: "Codex" };
    expect(statusText(statusHostOf({ ...agent, hostId: null, hostLabel: "This computer" }))).toBe(
      "Local shell",
    );
    expect(statusText(statusHostOf({ ...agent, hostId: "h1", hostLabel: "build" }))).toBe("build");
  });
});

describe("the Inspector's width", () => {
  it("clamps to 200 to 460 px, and below 460 when the window has less room", () => {
    expect(clampInspector(150)).toBe(INSPECTOR_MIN);
    expect(clampInspector(200)).toBe(200);
    expect(clampInspector(300.6)).toBe(301);
    expect(clampInspector(460)).toBe(460);
    expect(clampInspector(9000)).toBe(INSPECTOR_MAX);
    expect(clampInspector(400, 350)).toBe(350);
    // The window's room never pushes it below its narrowest.
    expect(clampInspector(400, 100)).toBe(INSPECTOR_MIN);
    expect(clampInspector(Number.NaN)).toBe(INSPECTOR_WIDTH);
    expect(clampInspector(Number.NaN, 250)).toBe(248);
  });

  it("moves its edge by 16 px per arrow the way the arrow points, and Home and End to its bounds", () => {
    expect(inspectorKeyTo(320, "ArrowLeft")).toBe(336);
    expect(inspectorKeyTo(320, "ArrowRight")).toBe(304);
    expect(inspectorKeyTo(456, "ArrowLeft")).toBe(460);
    expect(inspectorKeyTo(204, "ArrowRight")).toBe(200);
    expect(inspectorKeyTo(320, "Home")).toBe(200);
    expect(inspectorKeyTo(320, "End")).toBe(460);
    expect(inspectorKeyTo(320, "End", 380)).toBe(380);
    expect(inspectorKeyTo(372, "ArrowLeft", 380)).toBe(380);
    expect(inspectorKeyTo(320, "ArrowUp")).toBeUndefined();
    expect(inspectorKeyTo(320, "a")).toBeUndefined();
  });
});
