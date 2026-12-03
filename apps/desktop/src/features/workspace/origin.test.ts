// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { SessionSpec } from "@/ipc/index.ts";

import { originOf, tabOriginOf } from "./origin.ts";

const DIRECT = { kind: "direct" } as const;
const local: SessionSpec = { kind: "local", project: "home" };
const tmux: SessionSpec = { kind: "tmux", hostId: "h", label: "jobs" };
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
    expect(
      originOf(
        {
          kind: "ssh",
          target: { destination: { user: "me", host: "box.test", port: 22 }, route: DIRECT },
        },
        null,
      ),
    ).toMatchObject({ kind: "remote", label: expect.stringMatching(/^SSH to .*box\.test/u) });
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
