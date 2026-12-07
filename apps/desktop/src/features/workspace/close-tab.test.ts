// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { SessionSpec } from "@/ipc/index.ts";

import { closeImpact, isLive } from "./close-tab.ts";

const local: SessionSpec = { kind: "local", project: "home" };
const tmux: SessionSpec = {
  kind: "runtime",
  hostId: "h",
  label: "web",
  key: { instance: "tmux:1:2", runtimeId: "$0" },
  witness: 3,
};
const runtimeNew: SessionSpec = { kind: "runtime-new", hostId: "h", label: "web" };
const herdr: SessionSpec = {
  kind: "runtime",
  hostId: "h",
  label: "prod",
  key: { instance: "herdr:core1", runtimeId: "t7" },
  witness: 3,
};
const mosh: SessionSpec = { kind: "mosh", hostId: "h", label: "web" };
const serial: SessionSpec = {
  kind: "serial",
  port: {
    path: "/dev/ttyUSB0",
    baud: 115200,
    dataBits: 8,
    parity: "none",
    stopBits: 1,
    flow: "none",
  },
};

describe("closeImpact", () => {
  it("asks two-way before ending a live local shell, with Cancel focused and End process as danger", () => {
    expect(closeImpact([{ spec: local, live: true }])).toEqual({
      ask: true,
      detaches: false,
      ends: true,
      closesPort: false,
      defaultAction: "cancel",
      lines: ["This is a local shell. Closing the tab ends its process."],
    });
  });

  it("closes a tab whose sessions ended without a question", () => {
    expect(closeImpact([{ spec: local, live: false }])).toEqual({
      ask: false,
      detaches: false,
      ends: false,
      closesPort: false,
      defaultAction: "cancel",
      lines: [],
    });
  });

  it("asks three-way with Detach as default for live tmux and Herdr sessions", () => {
    expect(closeImpact([{ spec: tmux, live: true }])).toEqual({
      ask: true,
      detaches: true,
      ends: false,
      closesPort: false,
      defaultAction: "detach",
      lines: [
        "Detach keeps the tmux session running on web; you can reattach later. End stops the process.",
      ],
    });
    expect(closeImpact([{ spec: runtimeNew, live: true }])).toMatchObject({
      ask: true,
      detaches: true,
      ends: false,
      defaultAction: "detach",
    });
    expect(closeImpact([{ spec: herdr, live: true }])).toEqual({
      ask: true,
      detaches: true,
      ends: false,
      closesPort: false,
      defaultAction: "detach",
      lines: [
        "Detach keeps the Herdr session running on prod; you can reattach later. End stops the process.",
      ],
    });
  });

  it("closes an already detached runtime tab without asking, and keeps cached behaviour", () => {
    expect(closeImpact([{ spec: tmux, live: true, detached: true }]).ask).toBe(false);
    expect(closeImpact([{ spec: { ...tmux, detached: true }, live: true }]).ask).toBe(false);
    expect(closeImpact([{ spec: tmux, live: false, cached: true }])).toEqual({
      ask: true,
      detaches: false,
      ends: false,
      closesPort: false,
      defaultAction: "cancel",
      lines: ["Closing this tab discards its cached terminal screen."],
    });
  });

  it("asks three-way for a mixed tab, keeping Cancel focused and listing both effects", () => {
    const impact = closeImpact([
      { spec: mosh, live: true },
      { spec: local, live: true },
      { spec: mosh, live: true },
      { spec: tmux, live: true },
    ]);
    expect(impact).toEqual({
      ask: true,
      detaches: true,
      ends: true,
      closesPort: false,
      defaultAction: "cancel",
      lines: [
        "Detach keeps the tmux session running on web; you can reattach later.",
        "This is a Mosh session. Closing ends the remote process.",
        "This is a local shell. Closing the tab ends its process.",
        "End process ends everything.",
      ],
    });
  });

  it("says a serial port closes, which ends no process", () => {
    expect(closeImpact([{ spec: serial, live: true }])).toEqual({
      ask: true,
      detaches: false,
      ends: false,
      closesPort: true,
      defaultAction: "cancel",
      lines: ["This is a serial port. Closing the tab closes the port."],
    });
    // Beside a local shell, the process that ends decides the answer.
    expect(
      closeImpact([
        { spec: serial, live: true },
        { spec: local, live: true },
      ]),
    ).toMatchObject({ detaches: false, ends: true, closesPort: false, defaultAction: "cancel" });
  });

  it("says what closing one pane does in a pane's words", () => {
    expect(
      closeImpact(
        [
          { spec: local, live: true },
          { spec: serial, live: true },
        ],
        "pane",
      ).lines,
    ).toEqual([
      "This is a local shell. Closing the pane ends its process.",
      "This is a serial port. Closing the pane closes the port.",
    ]);
    expect(closeImpact([{ spec: tmux, live: true }], "pane")).toMatchObject({
      ask: true,
      detaches: true,
      defaultAction: "detach",
    });
  });

  it("asks before closing a running plain agent, which ends its process", () => {
    const localAgent: SessionSpec = {
      kind: "plain-agent",
      label: "Codex",
      hostId: null,
      hostLabel: "This computer",
    };
    const remoteAgent: SessionSpec = {
      kind: "plain-agent",
      label: "Codex",
      hostId: "h",
      hostLabel: "web",
    };
    expect(closeImpact([{ spec: localAgent, live: true }])).toEqual({
      ask: true,
      detaches: false,
      ends: true,
      closesPort: false,
      defaultAction: "cancel",
      lines: ["This is an agent in a local terminal. Closing the tab ends its process."],
    });
    expect(closeImpact([{ spec: remoteAgent, live: true }], "pane")).toEqual({
      ask: true,
      detaches: false,
      ends: true,
      closesPort: false,
      defaultAction: "cancel",
      lines: ["This is an agent over plain SSH. Closing ends the remote process."],
    });
    expect(closeImpact([{ spec: remoteAgent, live: false }]).ask).toBe(false);
  });

  it("asks nothing for a pane that opens nothing", () => {
    const unavailable: SessionSpec = {
      kind: "unavailable",
      label: "gone",
      message: "the host is gone",
      saved: { kind: "local" },
    };
    expect(closeImpact([{ spec: unavailable, live: true }]).ask).toBe(false);
  });
});

describe("isLive", () => {
  it("counts starting and running sessions as live", () => {
    expect(["starting", "running"].map(isLive)).toEqual([true, true]);
    expect(["exited", "failed", "cached", undefined].map(isLive)).toEqual([
      false,
      false,
      false,
      false,
    ]);
  });
});

describe("closeImpact on one runtime pane", () => {
  it("says End process ends the whole session, and a tab question does not", () => {
    const spec = {
      kind: "runtime",
      hostId: "h",
      label: "jobs",
      key: { instance: "tmux:1:2", runtimeId: "$0" },
      witness: 1,
    } as const;
    const warning = "End process ends the whole session, including its other windows.";
    expect(closeImpact([{ spec, live: true }], "pane").lines).toContain(warning);
    expect(closeImpact([{ spec, live: true }]).lines).not.toContain(warning);
  });
});
