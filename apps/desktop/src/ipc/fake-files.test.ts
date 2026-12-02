// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { type FakeFilesOptions, fakeFiles } from "./fake-files.ts";
import type { FilesClient, TransferView } from "./files.ts";
import type { PromptHandler } from "./sessions.ts";

const kinds = (views: TransferView[]) => views.map((v) => v.status.kind);
const cancelPrompt: PromptHandler = () => Promise.resolve({ kind: "cancel" });

/** The id at `index`, which a test queued. */
function at(ids: readonly number[], index: number): number {
  const id = ids[index];
  if (id === undefined) throw new Error(`no transfer ${index}`);
  return id;
}

async function session(options?: FakeFilesOptions): Promise<{ client: FilesClient; id: number }> {
  const client = fakeFiles(options);
  const { id } = await client.open("db", cancelPrompt);
  return { client, id };
}

/** Queues the remote file and the local ones, as many as `n` distinct targets allow. */
async function queue(client: FilesClient, id: number, n: number): Promise<number[]> {
  const targets = Array.from({ length: n }, (_, i) => `/home/me/into-${i}`);
  return await Promise.all(
    targets.map((into) => client.download(id, "/home/ops/app.log", into, true)),
  );
}

describe("fake queue", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("runs at most the concurrency at once and starts the next as one ends", async () => {
    const { client, id } = await session({ concurrent: 2, steps: 4 });
    await queue(client, id, 5);
    expect(kinds(await client.transfers())).toEqual([
      "transferring",
      "transferring",
      "queued",
      "queued",
      "queued",
    ]);
    for (let tick = 0; tick < 40; tick += 1) {
      // oxlint-disable-next-line no-await-in-loop -- each tick is read before the next
      await vi.advanceTimersByTimeAsync(100);
      // oxlint-disable-next-line no-await-in-loop -- as above
      const now = kinds(await client.transfers());
      expect(now.filter((k) => k === "transferring").length).toBeLessThanOrEqual(2);
    }
    expect(kinds(await client.transfers())).toEqual(Array(5).fill("completed"));
  });

  it("pauses a running transfer, says where it resumes, and continues from there", async () => {
    const { client, id } = await session({ concurrent: 1, steps: 4 });
    const ids = await queue(client, id, 2);
    const first = at(ids, 0);
    await vi.advanceTimersByTimeAsync(200);
    await client.pause(first);
    const [paused, waiting] = await client.transfers();
    expect(paused?.status.kind).toBe("paused");
    expect(paused?.resume).toEqual({ kind: "from", offset: 2_500_000 });
    // A paused transfer holds no slot: the next one starts.
    expect(waiting?.status.kind).toBe("transferring");
    await vi.advanceTimersByTimeAsync(1000);
    expect((await client.transfers())[1]?.status.kind).toBe("completed");
    await client.resume(first);
    await vi.advanceTimersByTimeAsync(1000);
    const [done] = await client.transfers();
    expect(done).toMatchObject({ status: { kind: "completed" }, resumedFrom: 2_500_000 });
    expect(done?.done).toBe(done?.total);
  });

  it("refuses moves a state does not allow", async () => {
    const { client, id } = await session();
    const first = at(await queue(client, id, 1), 0);
    await expect(client.resume(first)).rejects.toThrow(/cannot resume/);
    await expect(client.retry(first)).rejects.toThrow(/cannot retry/);
    await expect(client.pause(99)).rejects.toThrow(/no such transfer/);
    await vi.advanceTimersByTimeAsync(1000);
    await expect(client.pause(first)).rejects.toThrow(/cannot pause/);
  });

  it("a failure names its cause and a retry resumes it", async () => {
    const { client, id } = await session({ failOnce: ["app.log"], steps: 4 });
    const first = at(await queue(client, id, 1), 0);
    await vi.advanceTimersByTimeAsync(300);
    const [failed] = await client.transfers();
    expect(failed?.status).toEqual({ kind: "failed", reason: "the connection closed" });
    expect(failed?.resume).toEqual({ kind: "from", offset: 2_500_000 });
    await client.retry(first);
    await vi.advanceTimersByTimeAsync(1000);
    expect((await client.transfers())[0]).toMatchObject({
      status: { kind: "completed" },
      resumedFrom: 2_500_000,
    });
  });

  it("cancels a group and removes the part files", async () => {
    const { client, id } = await session({ concurrent: 2 });
    const ids = await queue(client, id, 4);
    await vi.advanceTimersByTimeAsync(100);
    expect(await client.cancelGroup(ids)).toBe(4);
    const views = await client.transfers();
    expect(kinds(views)).toEqual(Array(4).fill("cancelled"));
    expect(views.every((v) => v.done === 0 && v.resume === null)).toBe(true);
    expect(await client.cancelGroup(ids)).toBe(0);
    expect(await client.cancel(at(ids, 0))).toBe(false);
  });

  it("clearing the history removes rows and no file", async () => {
    const { client, id } = await session({ concurrent: 3, steps: 2 });
    await client.download(id, "/home/ops/app.log", "/home/me", true);
    await vi.advanceTimersByTimeAsync(500);
    const kept = await client.localList("/home/me");
    expect(kept.entries.map((e) => e.name)).toContain("app.log");
    const slow = at(await queue(client, id, 1), 0);
    await client.pause(slow);
    expect(await client.clearHistory()).toBe(1);
    expect(kinds(await client.transfers())).toEqual(["paused"]);
    const after = await client.localList("/home/me");
    expect(after.entries.map((e) => e.name)).toContain("app.log");
  });

  it("shows speed and time left only after 3 s of data", async () => {
    const { client, id } = await session({ steps: 100, tickMs: 100 });
    await client.download(id, "/home/ops/app.log", "/home/me", true);
    await vi.advanceTimersByTimeAsync(1500);
    const [early] = await client.transfers();
    expect(early?.status.kind).toBe("transferring");
    expect([early?.speed, early?.secondsLeft]).toEqual([null, null]);
    await vi.advanceTimersByTimeAsync(2500);
    const [later] = await client.transfers();
    expect(later?.speed).toBeGreaterThan(0);
    expect(later?.secondsLeft).toBeGreaterThan(0);
  });

  it("goes on after the session that queued it closes", async () => {
    const { client, id } = await session({ steps: 4 });
    await client.download(id, "/home/ops/app.log", "/home/me", true);
    await client.close(id);
    await vi.advanceTimersByTimeAsync(1000);
    expect(kinds(await client.transfers())).toEqual(["completed"]);
  });

  it("copies between two sessions as a copy row with both ends", async () => {
    const { client, id } = await session({ steps: 2 });
    const { id: other } = await client.open("web", cancelPrompt);
    const copy = await client.copy(id, "/home/ops/app.log", other, "/srv", true);
    const [row] = await client.transfers();
    expect(row).toMatchObject({
      id: copy,
      session: other,
      direction: "copy",
      source: "/home/ops/app.log",
      destination: "/srv/app.log",
    });
    await vi.advanceTimersByTimeAsync(2000);
    expect(kinds(await client.transfers())).toEqual(["completed"]);
    await expect(client.copy(999, "/home/ops/app.log", other, "/srv", true)).rejects.toThrow(
      "no such file session",
    );
  });

  it("refuses the same target twice while the first is in the queue", async () => {
    const { client, id } = await session();
    await client.download(id, "/home/ops/app.log", "/home/me", true);
    await expect(client.download(id, "/home/ops/app.log", "/home/me", true)).rejects.toThrow(
      /already being transferred/,
    );
  });
});
