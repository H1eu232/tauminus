// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { Broadcast, typedByUser } from "./broadcast.ts";

describe("Broadcast", () => {
  it("ignores older acknowledgements after a rejoin or a close", async () => {
    const replies: (() => void)[] = [];
    const broadcast = new Broadcast(() => new Promise<void>((resolve) => replies.push(resolve)));
    broadcast.set(["a", "b"]);
    replies[0]!();
    replies[1]!();
    await Promise.resolve();
    const original = broadcast.membership("b");
    broadcast.remove("b");
    expect(broadcast.targets("a")).toEqual([]);
    broadcast.toggle("b");
    replies[3]!();
    await Promise.resolve();
    replies[2]!();
    await Promise.resolve();
    expect(broadcast.targets("a")).toEqual(["b"]);
    expect(broadcast.membership("b")).not.toBe(original);
    broadcast.toggle("c");
    broadcast.retain(new Set(["a", "b"]));
    replies[5]!();
    replies[4]!();
    await Promise.resolve();
    expect(broadcast.has("c")).toBe(false);
  });

  it("can retry a rejected removal without reviving a previously accepted route", async () => {
    let fail = false;
    const errors: unknown[] = [];
    const broadcast = new Broadcast(
      () => (fail ? Promise.reject(new Error("IPC unavailable")) : undefined),
      (error) => errors.push(error),
    );
    broadcast.set(["a", "b"]);
    const original = broadcast.membership("b");
    fail = true;
    broadcast.remove("b");
    expect(broadcast.targets("a")).toEqual([]);
    await Promise.resolve();
    expect(errors).toHaveLength(1);
    expect(broadcast.targets("a")).toEqual(["b"]);
    expect(broadcast.membership("b")).not.toBe(original);
    fail = false;
    broadcast.remove("b");
    expect(broadcast.has("b")).toBe(false);
  });

  it("types from a member into the other members only", () => {
    const broadcast = new Broadcast();
    let changes = 0;
    broadcast.subscribe(() => (changes += 1));
    broadcast.toggle("a");
    broadcast.toggle("b");
    broadcast.toggle("c");
    expect(broadcast.targets("a")).toEqual(["b", "c"]);
    expect(broadcast.targets("z")).toEqual([]);
    broadcast.toggle("b");
    expect(broadcast.targets("a")).toEqual(["c"]);
    broadcast.remove("c");
    broadcast.remove("c");
    expect([...broadcast.getSnapshot()]).toEqual(["a"]);
    broadcast.clear();
    broadcast.clear();
    expect(changes).toBe(6);
  });
});

describe("typedByUser", () => {
  it.each(["ls", "\r", "\u0003", "\u001b[A", "\u001bb", "\u001b[200~x\u001b[201~"])(
    "%j is the user's",
    (data) => expect(typedByUser(data)).toBe(true),
  );
  it.each([
    "\u001b[12;40R",
    "\u001b[?2004;1$y",
    "\u001b[20;2$y",
    "\u001b[8;24;80t",
    "\u001b[?1;2c",
    "\u001b[>0;276;0c",
    "\u001b[I",
    "\u001b[O",
    "\u001b[<0;10;5M",
    "\u001b[M !!",
    "\u001b]11;rgb:0000/0000/0000\u0007",
    "\u001bP1$r0m\u001b\\",
  ])("%j is the terminal's", (data) => expect(typedByUser(data)).toBe(false));
});
