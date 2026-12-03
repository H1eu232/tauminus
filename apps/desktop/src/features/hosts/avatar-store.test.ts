// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { ProjectForge } from "@/ipc/index.ts";

import { AVATAR_REQUESTS, AvatarStore, RECHECK_MS, RETRY_MS } from "./avatar-store.ts";

const settle = () => new Promise((r) => setTimeout(r, 0));

interface Pending<T> {
  resolve: (value: T) => void;
  reject: (error: Error) => void;
}

function pending<T>(into: Array<Pending<T>>): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    into.push({ resolve, reject });
  });
}

/** A client whose answers the test releases one by one, in order. */
function held() {
  const forges: string[] = [];
  const owners: string[] = [];
  const pendingForges: Array<Pending<ProjectForge>> = [];
  const pendingImages: Array<Pending<string | null>> = [];
  const client = {
    forge: (id: string) => {
      forges.push(id);
      return pending(pendingForges);
    },
    ownerAvatar: (owner: string) => {
      owners.push(owner);
      return pending(pendingImages);
    },
  };
  const forge = async (view: ProjectForge) => {
    pendingForges.shift()?.resolve(view);
    await settle();
  };
  const image = async (value: string | null) => {
    pendingImages.shift()?.resolve(value);
    await settle();
  };
  /** The command itself fails, as a host not connected makes `forge` fail. */
  const failForge = async (message: string) => {
    pendingForges.shift()?.reject(new Error(message));
    await settle();
  };
  const failImage = async (message: string) => {
    pendingImages.shift()?.reject(new Error(message));
    await settle();
  };
  return { client, forges, owners, pendingImages, forge, image, failForge, failImage };
}

/** A clock the test moves. */
function clock() {
  let now = 1_000;
  return {
    now: () => now,
    advance: (ms: number) => {
      now += ms;
    },
  };
}

const OCTO: ProjectForge = { forge: "github", owner: "octo", reachable: true };
/** The host answered: no remote, or a forge with no mark. */
const NONE: ProjectForge = { forge: null, owner: null, reachable: true };
/** The host was not asked: not connected. */
const UNKNOWN: ProjectForge = { forge: null, owner: null, reachable: false };
const github = (owner: string): ProjectForge => ({ forge: "github", owner, reachable: true });
const GITLAB: ProjectForge = { forge: "gitlab", owner: null, reachable: true };
const PNG = "data:image/png;base64,AA==";

describe("AvatarStore", () => {
  it("asks once per project and folder, and once per owner", async () => {
    const { client, forges, owners, forge, image } = held();
    const store = new AvatarStore(client);
    store.setEnabled(true);
    store.request("a", "/srv/a");
    store.request("a", "/srv/a");
    store.request("b", "/srv/b");
    expect(forges).toEqual(["a", "b"]);
    expect(store.snapshot("a", "/srv/a").forge).toBeUndefined();
    await forge(OCTO);
    await forge(OCTO);
    // Two projects of one owner: one image request.
    expect(owners).toEqual(["octo"]);
    expect(store.snapshot("a", "/srv/a")).toEqual({ enabled: true, forge: OCTO, image: undefined });
    await image(PNG);
    expect(store.snapshot("a", "/srv/a").image).toBe(PNG);
    expect(store.snapshot("b", "/srv/b").image).toBe(PNG);
    // The same object while nothing changed, as useSyncExternalStore needs.
    expect(store.snapshot("a", "/srv/a")).toBe(store.snapshot("a", "/srv/a"));
    store.request("a", "/srv/a");
    expect(forges).toEqual(["a", "b"]);
    expect(owners).toEqual(["octo"]);
    // Another folder may have another remote.
    store.request("a", "/srv/c");
    expect(forges).toEqual(["a", "b", "a"]);
  });

  it("runs at most four forge requests at once and queues the rest", async () => {
    const { client, forges, forge } = held();
    const store = new AvatarStore(client);
    for (let i = 0; i < 10; i += 1) store.request(`p${i}`, "/");
    expect(forges).toHaveLength(AVATAR_REQUESTS);
    await forge(NONE);
    expect(forges).toHaveLength(AVATAR_REQUESTS + 1);
    for (let i = 0; i < 9; i += 1) {
      // oxlint-disable-next-line no-await-in-loop -- each release frees one slot in turn
      await forge(NONE);
    }
    expect(forges).toHaveLength(10);
  });

  it("does not hold a forge answer behind slow images", async () => {
    const { client, forges, owners, forge } = held();
    const store = new AvatarStore(client);
    store.setEnabled(true);
    for (let i = 0; i < 6; i += 1) store.request(`p${i}`, "/");
    for (let i = 0; i < 4; i += 1) {
      // oxlint-disable-next-line no-await-in-loop -- each answer starts one image
      await forge(github(`o${i}`));
    }
    // Four images hang; the remaining forges are still asked and answered.
    expect(owners).toEqual(["o0", "o1", "o2", "o3"]);
    expect(forges).toHaveLength(6);
    await forge(GITLAB);
    expect(store.snapshot("p4", "/").forge).toEqual(GITLAB);
  });

  it("asks for no image while the setting is off or not read yet", async () => {
    const { client, owners, forge } = held();
    const store = new AvatarStore(client);
    store.request("a", "/");
    await forge(OCTO);
    expect(store.snapshot("a", "/").enabled).toBeUndefined();
    store.setEnabled(false);
    store.request("a", "/");
    expect(owners).toEqual([]);
    store.setEnabled(true);
    store.request("a", "/");
    expect(owners).toEqual(["octo"]);
  });

  it("drops an image that arrives after the setting changed, and sends no queued one", async () => {
    const { client, owners, forge, image } = held();
    const store = new AvatarStore(client);
    store.setEnabled(true);
    for (let i = 0; i < 6; i += 1) store.request(`p${i}`, "/");
    for (let i = 0; i < 6; i += 1) {
      // oxlint-disable-next-line no-await-in-loop -- each answer queues one image
      await forge(github(`o${i}`));
    }
    expect(owners).toEqual(["o0", "o1", "o2", "o3"]);
    store.setEnabled(false);
    store.setEnabled(true);
    store.request("p0", "/");
    await image(PNG);
    // o0 is asked again for the new setting; o4 and o5 from before are not sent.
    expect(store.snapshot("p0", "/").image).toBeUndefined();
    for (let i = 0; i < 3; i += 1) {
      // oxlint-disable-next-line no-await-in-loop -- each answer frees one slot
      await image(PNG);
    }
    expect(owners).toEqual(["o0", "o1", "o2", "o3", "o0"]);
    await image(PNG);
    expect(store.snapshot("p0", "/").image).toBe(PNG);
  });

  it("keeps a known forge and owner while the host is not connected", async () => {
    const { client, forges, owners, forge, image, failForge } = held();
    const time = clock();
    const store = new AvatarStore(client, time.now);
    store.setEnabled(true);
    store.request("a", "/");
    store.request("lab", "/");
    await forge(OCTO);
    await forge(GITLAB);
    await image(PNG);
    time.advance(RECHECK_MS);
    store.request("a", "/");
    store.request("lab", "/");
    // The host dropped off: one forge comes back unknown, one command fails.
    await forge(UNKNOWN);
    await failForge("host not connected");
    expect(store.snapshot("a", "/").forge).toEqual(OCTO);
    expect(store.snapshot("lab", "/").forge).toEqual(GITLAB);
    // The kept owner's image is asked of the backend, which serves it from
    // its own cache without the host.
    expect(owners).toEqual(["octo", "octo"]);
    await image(PNG);
    expect(store.snapshot("a", "/")).toMatchObject({ forge: OCTO, image: PNG });
    // Kept forges are asked again after a minute, as unknown ones are.
    time.advance(RETRY_MS);
    store.request("lab", "/");
    expect(forges).toEqual(["a", "lab", "a", "lab", "lab"]);
  });

  it("drops a shown image when a re-ask finds none, and the folder icon returns", async () => {
    const { client, owners, forge, image, failImage } = held();
    const time = clock();
    const store = new AvatarStore(client, time.now);
    store.setEnabled(true);
    store.request("a", "/");
    await forge(OCTO);
    await image(PNG);
    expect(store.snapshot("a", "/").image).toBe(PNG);
    // Seven days on, the backend refetches, GitHub fails, and it answers null.
    time.advance(RECHECK_MS);
    store.request("a", "/");
    await forge(OCTO);
    expect(owners).toEqual(["octo", "octo"]);
    await image(null);
    expect(store.snapshot("a", "/")).toMatchObject({ forge: OCTO, image: null });
    // Asked again after a minute; a failed command also leaves no image.
    time.advance(RETRY_MS);
    store.request("a", "/");
    await image(PNG);
    expect(store.snapshot("a", "/").image).toBe(PNG);
    time.advance(RECHECK_MS);
    store.request("a", "/");
    await forge(OCTO);
    await failImage("unreachable");
    expect(store.snapshot("a", "/").image).toBeNull();
  });

  it("follows an owner that changed on a re-ask", async () => {
    const { client, owners, forge, image } = held();
    const time = clock();
    const store = new AvatarStore(client, time.now);
    store.setEnabled(true);
    store.request("a", "/");
    await forge(OCTO);
    await image(PNG);
    time.advance(RECHECK_MS);
    store.request("a", "/");
    await forge(github("kat"));
    expect(owners).toEqual(["octo", "kat"]);
    expect(store.snapshot("a", "/").image).toBeUndefined();
    await image(PNG);
    expect(store.snapshot("a", "/")).toMatchObject({ forge: { owner: "kat" }, image: PNG });
    // No project names octo now: its image is gone.
    expect(store.held().images).toBe(1);
  });

  it("keeps only the listed projects and paths, and the images they name", async () => {
    const { client, forge, image } = held();
    const store = new AvatarStore(client);
    store.setEnabled(true);
    store.request("a", "/w/a");
    store.request("b", "/w/b");
    await forge(OCTO);
    await forge(github("kat"));
    await image(PNG);
    await image(PNG);
    store.snapshot("a", "/w/a");
    store.snapshot("b", "/w/b");
    expect(store.held()).toEqual({ forges: 2, images: 2, snapshots: 2 });
    // Project a moved to another folder: its old path and octo go.
    store.retain([
      { id: "a", path: "/w/a2" },
      { id: "b", path: "/w/b" },
    ]);
    expect(store.held()).toEqual({ forges: 1, images: 1, snapshots: 1 });
    expect(store.snapshot("b", "/w/b")).toMatchObject({ forge: { owner: "kat" }, image: PNG });
    // b was removed.
    store.retain([{ id: "a", path: "/w/a2" }]);
    expect(store.held()).toEqual({ forges: 0, images: 0, snapshots: 0 });
  });

  it("stays at one entry per listed project over many path edits", async () => {
    const { client, forge, image } = held();
    const store = new AvatarStore(client);
    store.setEnabled(true);
    for (let i = 0; i < 50; i += 1) {
      const path = `/w/a${i}`;
      store.request("a", path);
      store.snapshot("a", path);
      // oxlint-disable-next-line no-await-in-loop -- each answer is released in turn
      await forge(github(`owner${i}`));
      // oxlint-disable-next-line no-await-in-loop -- each answer is released in turn
      await image(PNG);
      store.retain([{ id: "a", path }]);
      expect(store.held()).toEqual({ forges: 1, images: 1, snapshots: 1 });
    }
  });

  it("asks no image for a project dropped while its forge was asked", async () => {
    const { client, owners, forges, forge } = held();
    const store = new AvatarStore(client);
    store.setEnabled(true);
    store.request("a", "/w/a");
    store.request("b", "/w/b");
    for (let i = 0; i < AVATAR_REQUESTS; i += 1) store.request(`q${i}`, "/");
    // a, b, q0 and q1 are asked; q2 and q3 wait in the queue.
    store.retain([{ id: "b", path: "/w/b" }]);
    await forge(OCTO);
    expect(owners).toEqual([]);
    expect(store.held()).toEqual({ forges: 1, images: 0, snapshots: 0 });
    // b, q0 and q1 answer; the queued q2 and q3 were dropped and are not sent.
    await forge(NONE);
    await forge(NONE);
    await forge(NONE);
    expect(forges).toEqual(["a", "b", "q0", "q1"]);
  });

  it("asks again after the answer went stale", async () => {
    const { client, forges, owners, forge, image } = held();
    const time = clock();
    const store = new AvatarStore(client, time.now);
    store.setEnabled(true);
    store.request("a", "/");
    await forge(OCTO);
    await image(null);
    // A failed image is asked again after a minute, not before.
    time.advance(RETRY_MS - 1);
    store.request("a", "/");
    expect(owners).toEqual(["octo"]);
    time.advance(1);
    store.request("a", "/");
    expect(owners).toEqual(["octo", "octo"]);
    // The old answer stays shown while the new one is asked.
    expect(store.snapshot("a", "/").image).toBeNull();
    await image(PNG);
    expect(store.snapshot("a", "/").image).toBe(PNG);
    // A found forge is asked again an hour after its answer, not before.
    time.advance(RECHECK_MS - RETRY_MS - 1);
    store.request("a", "/");
    expect(forges).toEqual(["a"]);
    time.advance(1);
    store.request("a", "/");
    expect(forges).toEqual(["a", "a"]);
  });

  it("drops the owner and its image when the remote moves off GitHub", async () => {
    const { client, owners, forge, image } = held();
    const time = clock();
    const store = new AvatarStore(client, time.now);
    store.setEnabled(true);
    store.request("a", "/");
    store.request("b", "/");
    await forge(OCTO);
    await forge(OCTO);
    await image(PNG);
    time.advance(RECHECK_MS);
    store.request("a", "/");
    store.request("b", "/");
    // origin now points at another forge, or at a forge with no mark.
    await forge(GITLAB);
    await forge(NONE);
    expect(store.snapshot("a", "/")).toMatchObject({ forge: GITLAB, image: undefined });
    expect(store.snapshot("b", "/")).toMatchObject({ forge: NONE, image: undefined });
    expect(owners).toEqual(["octo"]);
  });

  it("asks an unknown forge again after a minute, a known one after an hour", async () => {
    const { client, forges, forge } = held();
    const time = clock();
    const store = new AvatarStore(client, time.now);
    store.request("a", "/");
    store.request("b", "/");
    await forge(UNKNOWN);
    await forge(NONE);
    time.advance(RETRY_MS);
    store.request("a", "/");
    store.request("b", "/");
    expect(forges).toEqual(["a", "b", "a"]);
    time.advance(RECHECK_MS - RETRY_MS);
    store.request("b", "/");
    expect(forges).toEqual(["a", "b", "a", "b"]);
  });

  it("treats a failed command as an unknown forge", async () => {
    const store = new AvatarStore({
      forge: () => Promise.reject(new Error("host not connected")),
      ownerAvatar: () => Promise.reject(new Error("unreachable")),
    });
    store.setEnabled(true);
    store.request("a", "/");
    await new Promise((r) => setTimeout(r, 0));
    expect(store.snapshot("a", "/").forge).toEqual(UNKNOWN);
  });

  it("asks nothing without a client", () => {
    const store = new AvatarStore();
    store.setEnabled(true);
    store.request("a", "/");
    expect(store.snapshot("a", "/")).toEqual({
      enabled: true,
      forge: undefined,
      image: undefined,
    });
  });
});
