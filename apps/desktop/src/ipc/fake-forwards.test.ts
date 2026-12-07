// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it, vi } from "vitest";

import { duplicateRule, fakeForwards } from "./fake-forwards.ts";
import type { FakeRules, ForwardSpec } from "./forwards.ts";
import { SessionCommandError } from "./sessions.ts";

const prompt = () => Promise.resolve({ kind: "cancel" as const });

const rule = (id: string, label: string, port = 8080): ForwardSpec => ({
  id,
  label,
  kind: "local",
  bind: "loopback",
  port,
  toHost: "dev-box",
  toPort: 3000,
  autoStart: true,
});

function setup(initial: ForwardSpec[]) {
  let rules = initial;
  const saved: FakeRules = {
    list: () => rules,
    save: (_host, next) => {
      rules = next;
      return Promise.resolve();
    },
  };
  const label = (_host: string, id: string) => rules.find((r) => r.id === id)?.label ?? "";
  return {
    client: fakeForwards(label, saved),
    rules: () => rules,
    set: (r: ForwardSpec[]) => (rules = r),
  };
}

afterEach(() => vi.useRealTimers());

describe("the fake forwarding", () => {
  it("a busy rule fails as a port in use, with a free port beside it", async () => {
    const { client } = setup([rule("a", "busy", 1080)]);
    await expect(client.start("db", "a", prompt)).rejects.toMatchObject({ code: "port_in_use" });
    const [state] = await client.status();
    expect(state).toMatchObject({ phase: "failed", port: null });
    expect(state?.failure).toMatchObject({ kind: "portInUse", owner: null, suggestion: 1081 });
  });

  it("a tunnel can run while its service does not answer", async () => {
    const { client } = setup([rule("a", "down")]);
    await client.start("db", "a", prompt);
    const [state] = await client.status();
    expect(state?.phase).toBe("active");
    expect(state?.failure).toBeNull();
    expect(state?.ended).toBeNull();
    expect(state?.service).toMatchObject({ state: "notResponding", cause: "connection refused" });
  });

  it("an edit of a running rule changes nothing until apply", async () => {
    const env = setup([rule("a", "web", 8080)]);
    const port = await env.client.start("db", "a", prompt);
    expect(port).toBe(8080);
    env.set([rule("a", "web", 9090)]);
    expect(await env.client.start("db", "a", prompt)).toBe(8080);
    const [before] = await env.client.status();
    expect(before?.running).toMatchObject({ port: 8080 });
    expect(await env.client.apply("db", "a", prompt)).toBe(9090);
    const [after] = await env.client.status();
    expect(after).toMatchObject({ port: 9090, phase: "active" });
    expect(after?.running).toMatchObject({ port: 9090 });
  });

  it("a failed apply leaves the old tunnel running with the failure beside it", async () => {
    const env = setup([rule("a", "web", 8080)]);
    await env.client.start("db", "a", prompt);
    env.set([rule("a", "busy", 9090)]);
    await expect(env.client.apply("db", "a", prompt)).rejects.toMatchObject({
      code: "port_in_use",
    });
    const [state] = await env.client.status();
    expect(state).toMatchObject({ phase: "active", port: 8080 });
    expect(state?.failure?.kind).toBe("portInUse");
  });

  it("a rule bound to every interface is flagged", async () => {
    const env = setup([{ ...rule("a", "web"), bind: "any" }, rule("b", "web")]);
    await env.client.start("db", "a", prompt);
    await env.client.start("db", "b", prompt);
    const states = await env.client.status();
    expect(states.map((s) => [s.rule, s.exposed])).toEqual([
      ["a", true],
      ["b", false],
    ]);
  });

  it("checks at most once per two seconds and only for a running tunnel", async () => {
    const env = setup([rule("a", "web")]);
    await expect(env.client.check("db", "a")).rejects.toBeInstanceOf(SessionCommandError);
    await expect(env.client.check("db", "a")).rejects.toMatchObject({ code: "not_allowed" });
    await env.client.start("db", "a", prompt);
    const first = await env.client.check("db", "a");
    // Inside the floor of the probe made on start, the held answer comes back.
    expect(await env.client.check("db", "a")).toBe(first);
  });

  it("a check after the floor asks again", async () => {
    vi.spyOn(performance, "now").mockReturnValue(1000);
    const env = setup([rule("a", "web")]);
    await env.client.start("db", "a", prompt);
    vi.spyOn(performance, "now").mockReturnValue(1500);
    const held = await env.client.check("db", "a");
    vi.spyOn(performance, "now").mockReturnValue(3500);
    vi.spyOn(Date, "now").mockReturnValue(123_456);
    const asked = await env.client.check("db", "a");
    expect(asked).not.toBe(held);
    expect(asked).toMatchObject({ state: "answering", at: 123_456 });
  });

  it("stopping resets the tunnel to nothing", async () => {
    const env = setup([rule("a", "web")]);
    await env.client.start("db", "a", prompt);
    expect(await env.client.stop("db", "a")).toBe(true);
    expect(await env.client.status()).toEqual([]);
    await expect(env.client.check("db", "a")).rejects.toMatchObject({ code: "not_allowed" });
  });

  it("duplicates a rule under a new id and a free name, without auto start", async () => {
    const env = setup([rule("a", "web")]);
    const first = await env.client.duplicate("db", "a");
    expect(first).toMatchObject({ label: "web copy", autoStart: false, port: 8080 });
    expect(first.id).not.toBe("a");
    const second = await env.client.duplicate("db", "a");
    expect(second.label).toBe("web copy 2");
    expect(env.rules().map((r) => r.label)).toEqual(["web", "web copy", "web copy 2"]);
    await expect(env.client.duplicate("db", "nope")).rejects.toMatchObject({
      code: "invalid_argument",
    });
  });

  it("a long name leaves room for the copy suffix", () => {
    const long = rule("a", "é".repeat(128));
    const copy = duplicateRule(long, [long], "b");
    expect(Array.from(copy.label).length).toBeLessThanOrEqual(128);
    expect(copy.label.endsWith(" copy")).toBe(true);
  });
});
