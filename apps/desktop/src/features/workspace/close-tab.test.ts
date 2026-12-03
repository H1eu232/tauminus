// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { SessionSpec } from "@/ipc/index.ts";

import { closeImpact, isLive } from "./close-tab.ts";

const local: SessionSpec = { kind: "local", project: "home" };
const tmux: SessionSpec = { kind: "tmux", hostId: "h", label: "web" };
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
  it("asks before ending a live local shell, and the answer ends its process", () => {
    expect(closeImpact([{ spec: local, live: true }])).toEqual({
      ask: true,
      ends: true,
      closesPort: false,
      lines: ["This is a local shell. Closing the tab ends its process."],
    });
  });

  it("closes a tab whose sessions ended without a question", () => {
    expect(closeImpact([{ spec: local, live: false }])).toEqual({
      ask: false,
      ends: false,
      closesPort: false,
      lines: [],
    });
  });

  it("says a tmux tab detaches, which ends nothing", () => {
    const impact = closeImpact([{ spec: tmux, live: true }]);
    expect(impact.ask).toBe(true);
    expect(impact.ends).toBe(false);
    expect(impact.lines[0]).toMatch(/detaches it; the session keeps running/u);
  });

  it("says each kind once, in pane order", () => {
    const impact = closeImpact([
      { spec: mosh, live: true },
      { spec: local, live: true },
      { spec: mosh, live: true },
      { spec: tmux, live: true },
    ]);
    expect(impact.ends).toBe(true);
    expect(impact.lines).toEqual([
      "This is a Mosh session. Closing ends the remote process.",
      "This is a local shell. Closing the tab ends its process.",
      "This tab shows a tmux session. Closing the tab detaches it; the session keeps running.",
    ]);
  });

  it("says a serial port closes, which ends no process", () => {
    expect(closeImpact([{ spec: serial, live: true }])).toEqual({
      ask: true,
      ends: false,
      closesPort: true,
      lines: ["This is a serial port. Closing the tab closes the port."],
    });
    // Beside a local shell, the process that ends decides the answer.
    expect(
      closeImpact([
        { spec: serial, live: true },
        { spec: local, live: true },
      ]),
    ).toMatchObject({ ends: true, closesPort: false });
  });

  it("says what closing one pane does in a pane's words", () => {
    expect(
      closeImpact(
        [
          { spec: local, live: true },
          { spec: tmux, live: true },
          { spec: serial, live: true },
        ],
        "pane",
      ).lines,
    ).toEqual([
      "This is a local shell. Closing the pane ends its process.",
      "This pane shows a tmux session. Closing the pane detaches it; the session keeps running.",
      "This is a serial port. Closing the pane closes the port.",
    ]);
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
  it("counts every status but exited and failed, so a reconnecting session asks", () => {
    expect(["starting", "running", "reconnecting"].map(isLive)).toEqual([true, true, true]);
    expect(["exited", "failed", undefined].map(isLive)).toEqual([false, false, false]);
  });
});
