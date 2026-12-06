// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { beforeEach, expect, it } from "vitest";

import { type AgentRowView, type AgentStartView, applyAgentEvent } from "./agents.ts";
import { FakeAgents, HOOKS_TRACKED, MAX_ATTACHED, NOTHING_TRACKED } from "./fake-agents.ts";

const request: AgentStartView = {
  hostId: "web",
  cli: "claude-code",
  args: [],
  projectId: "shop",
  folder: "/srv/shop",
  executable: null,
};

let agents: FakeAgents;
let rows: Map<string, AgentRowView>;

beforeEach(async () => {
  agents = new FakeAgents();
  rows = new Map();
  await agents.list((event) => {
    rows = applyAgentEvent(rows, event);
  });
});

it("keeps two sessions of one agent in one project as two rows", async () => {
  agents.trackHooks("web");
  const first = await agents.start(request);
  const second = await agents.start(request);
  expect(first).not.toEqual(second);
  expect(rows.size).toBe(2);
  expect([...rows.values()].map((row) => row.activity)).toEqual(["starting", "starting"]);
});

it("marks a host's rows stale on a lost link and removes none", async () => {
  const web = await agents.start(request);
  const db = await agents.start({ ...request, hostId: "db" });
  agents.loseLink("web");
  expect(rows.size).toBe(2);
  const stale = Object.fromEntries([...rows.values()].map((row) => [row.key.hostId, row.stale]));
  expect(stale).toEqual({ web: true, db: false });
  agents.report(web, { activity: "idle" });
  agents.detach(db);
  expect(rows.size).toBe(2);
  expect([...rows.values()].map((row) => row.stale)).toEqual([false, true]);
});

it("lists a session as Unknown where nothing reports status, and says so", async () => {
  await agents.start(request);
  const [row] = rows.values();
  expect(row?.activity).toBe("unknown");
  expect(row?.tracked).toBe(NOTHING_TRACKED);
  agents.trackHooks("web");
  expect([...rows.values()][0]?.tracked).toBe(HOOKS_TRACKED);
});

it("refuses the 65th attached stream with the cap while detached rows are unlimited", async () => {
  const keys = await Promise.all(
    Array.from({ length: MAX_ATTACHED + 10 }, () => agents.start(request)),
  );
  for (const key of keys.slice(0, MAX_ATTACHED)) agents.attach(key);
  const next = keys[MAX_ATTACHED];
  if (!next) throw new Error("a key past the cap");
  expect(() => {
    agents.attach(next);
  }).toThrow(expect.objectContaining({ code: "limit_reached" }));
  expect(rows.size).toBe(MAX_ATTACHED + 10);
});

it("sends nothing more to a listener that stopped", async () => {
  let events = 0;
  const stop = await agents.list(() => {
    events += 1;
  });
  await agents.start(request);
  stop();
  await agents.start(request);
  expect(events).toBe(2);
  expect(rows.size).toBe(2);
});

it("resumes only a session with a conversation, in a new row", async () => {
  const key = await agents.start(request);
  await expect(agents.resume(key)).rejects.toMatchObject({ code: "not_allowed" });
  agents.report(key, { conversation: "c0ffee" });
  const resumed = await agents.resume(key);
  expect(rows.size).toBe(2);
  expect([...rows.values()].find((row) => row.key.runtimeId === resumed.runtimeId)).toMatchObject({
    conversation: "c0ffee",
    projectId: "shop",
  });
});
