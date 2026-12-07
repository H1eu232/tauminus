// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { SessionSpec } from "@/ipc/index.ts";

import { lifecycleOf, originOf, tabLifecycleOf, tabOriginOf } from "./origin.ts";

const DIRECT = { kind: "direct" } as const;
const local: SessionSpec = { kind: "local", project: "home" };
const tmux: SessionSpec = {
  kind: "runtime",
  hostId: "h",
  label: "jobs",
  key: { instance: "tmux:1:2", runtimeId: "$0" },
  witness: 3,
};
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

const onHost = (hostId: string, label: string): SessionSpec => ({
  kind: "host",
  hostId,
  label,
  target: { destination: { user: "me", host: `${label}.test`, port: 22 }, route: DIRECT },
});

describe("originOf", () => {
  it("names where a session runs when the project does not say it", () => {
    expect(originOf(tmux, null)).toEqual({ kind: "tmux", label: "tmux session on jobs" });
    expect(originOf(serial, null)).toEqual({ kind: "serial", label: "Serial port /dev/ttyUSB0" });
    expect(originOf({ kind: "telnet", hostId: "h", label: "router" }, null)).toEqual({
      kind: "remote",
      label: "Telnet to router",
    });
    expect(originOf({ kind: "mosh", hostId: "h", label: "web" }, null)).toEqual({
      kind: "remote",
      label: "Mosh to web",
    });
  });

  it("gives a plain shell of the project's host no mark", () => {
    expect(originOf(local, null)).toBeUndefined();
    expect(originOf(undefined, null)).toBeUndefined();
    expect(originOf(onHost("h", "web"), "h")).toBeUndefined();
  });

  it("marks a saved SSH session of a host the tab is not shown under", () => {
    expect(originOf(onHost("h", "web"), null)).toEqual({ kind: "remote", label: "SSH to web" });
    expect(originOf(onHost("h", "web"), "other")).toEqual({
      kind: "remote",
      label: "SSH to web",
    });
  });
});

describe("tabOriginOf", () => {
  it("takes the first pane that has an origin", () => {
    expect(tabOriginOf([local, serial, tmux], null)?.kind).toBe("serial");
    expect(tabOriginOf([local, local], null)).toBeUndefined();
  });

  it("marks a tab spanning two saved SSH hosts, shown under neither", () => {
    const panes = [onHost("a", "web"), onHost("b", "db")];
    expect(tabOriginOf(panes, null)).toEqual({ kind: "remote", label: "SSH to web" });
    expect(tabOriginOf(panes, "a")).toEqual({ kind: "remote", label: "SSH to db" });
    expect(tabOriginOf([onHost("a", "web")], "a")).toBeUndefined();
  });
});

const plainAgent = (hostId: string | null): SessionSpec => ({
  kind: "plain-agent",
  label: "Codex",
  hostId,
  hostLabel: hostId ?? "This computer",
});

describe("lifecycleOf", () => {
  it("records that a plain terminal ends with its process or its connection", () => {
    expect(lifecycleOf(local)).toBe("process");
    expect(lifecycleOf(undefined)).toBe("process");
    expect(lifecycleOf(onHost("h", "web"))).toBe("connection");
    expect(lifecycleOf(serial)).toBe("connection");
    expect(lifecycleOf({ kind: "telnet", hostId: "h", label: "t" })).toBe("connection");
    expect(lifecycleOf({ kind: "mosh", hostId: "h", label: "m" })).toBe("connection");
  });

  it("ends a plain agent with its process here and its connection on a saved host", () => {
    expect(lifecycleOf(plainAgent(null))).toBe("process");
    expect(lifecycleOf(plainAgent("h"))).toBe("connection");
  });

  it("says a runtime session keeps running and gives a placeholder none", () => {
    expect(lifecycleOf(tmux)).toBe("persistent");
    expect(lifecycleOf({ kind: "runtime-new", hostId: "h", label: "jobs" })).toBe("persistent");
    expect(
      lifecycleOf({
        kind: "unavailable",
        label: "x",
        message: "m",
        saved: { kind: "local", folder: null },
      }),
    ).toBeUndefined();
  });

  it("shows no runtime mark on a plain terminal, whatever its lifecycle", () => {
    for (const spec of [local, onHost("h", "web"), serial]) {
      expect(originOf(spec, "h")?.kind).not.toBe("tmux");
    }
    expect(tabLifecycleOf([onHost("h", "web")])).toBe("connection");
  });
});

const herdr = (space: string | undefined): SessionSpec => ({
  kind: "runtime",
  hostId: "h",
  label: "gpu",
  key: { instance: "herdr:core", runtimeId: "t3" },
  witness: 3,
  session: "train",
  ...(space === undefined ? {} : { space }),
});

describe("a Herdr tab's origin", () => {
  it("names the session, its space and the host", () => {
    expect(originOf(herdr("s1"), null)).toEqual({
      kind: "herdr",
      label: "Herdr session train in space s1 on gpu",
    });
    expect(originOf(herdr(undefined), "h")).toEqual({
      kind: "herdr",
      label: "Herdr session train, in no space, on gpu",
    });
    expect(lifecycleOf(herdr("s1"))).toBe("persistent");
    // Restored with its key only: whether it has a space is not known.
    const keyOnly: SessionSpec = {
      kind: "runtime",
      hostId: "h",
      label: "gpu",
      key: { instance: "herdr:core", runtimeId: "t3" },
      witness: 3,
    };
    expect(originOf(keyOnly, null)).toEqual({
      kind: "herdr",
      label: "Herdr session t3, space not known, on gpu",
    });
  });
});
