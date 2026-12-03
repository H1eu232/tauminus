// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { describe, expect, it } from "vitest";
import { render } from "vitest-browser-react";

import { type FakeProjectsOptions, fakeProjects } from "@/ipc/fake-projects.ts";

import { AvatarStore, RECHECK_MS } from "./avatar-store.ts";
import { ProjectIcon } from "./ProjectIcon.tsx";

/** A 1 px PNG. */
const PNG =
  "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";
/** PNG by its type, but no image a browser can decode. */
const BROKEN = "data:image/png;base64,AAAA";

/** Projects `api` and `web` in GitHub repositories of `octo`, `lab` on GitLab. */
async function projects(options: FakeProjectsOptions = {}) {
  const client = fakeProjects({
    folders: [
      { host: null, path: "/w/api" },
      { host: null, path: "/w/web" },
      { host: null, path: "/w/lab" },
    ],
    repos: [
      { host: null, root: "/w/api", branch: "main", forge: "github", owner: "octo" },
      { host: null, root: "/w/web", branch: "main", forge: "github", owner: "octo" },
      { host: null, root: "/w/lab", branch: "main", forge: "gitlab" },
    ],
    ...options,
  });
  const ids = { api: "", web: "", lab: "" };
  for (const name of ["api", "web", "lab"] as const) {
    // oxlint-disable-next-line no-await-in-loop -- the fake numbers projects as they are added
    const added = await client.add({ host: null, path: `/w/${name}`, name });
    ids[name] = added.added.id;
  }
  return { client, ids };
}

/** A store with Show repository avatars read as on. */
function onStore(client: ConstructorParameters<typeof AvatarStore>[0]) {
  const store = new AvatarStore(client);
  store.setEnabled(true);
  return store;
}

async function show(store: AvatarStore, rows: Array<{ id: string; path: string }>) {
  return render(
    <div>
      {rows.map((row) => (
        <div key={row.id} data-row={row.id}>
          <ProjectIcon store={store} id={row.id} path={row.path} />
        </div>
      ))}
    </div>,
  );
}

function icons(screen: Awaited<ReturnType<typeof show>>, row: string) {
  const at = screen.container.querySelector(`[data-row="${row}"]`);
  return {
    marks: [...(at?.querySelectorAll("[data-icon]") ?? [])].map((el) =>
      el.getAttribute("data-icon"),
    ),
    img: at?.querySelector("img") ?? null,
    avatar: at?.querySelector("[data-avatar]")?.getAttribute("data-avatar") ?? null,
  };
}

describe("ProjectIcon", () => {
  it("shows the folder icon until the image has loaded, then the avatar", async () => {
    const { client, ids } = await projects({ avatars: { octo: PNG } });
    const store = onStore(client);
    // What the row shows at the moment the image loads, before React hears of it.
    const atLoad: Array<{ folderHidden: boolean; opacity: string }> = [];
    const onLoad = (event: Event) => {
      const img = event.target;
      if (!(img instanceof HTMLImageElement)) return;
      const folder = img.parentElement?.querySelector('[data-icon="folder"]');
      atLoad.push({
        folderHidden: folder?.getAttribute("class")?.includes("invisible") ?? true,
        opacity: getComputedStyle(img).opacity,
      });
    };
    document.addEventListener("load", onLoad, true);
    try {
      const screen = await show(store, [{ id: ids.api, path: "/w/api" }]);
      await expect.poll(() => icons(screen, ids.api).avatar).toBe("loaded");
      expect(atLoad).toEqual([{ folderHidden: false, opacity: "0" }]);
      const after = icons(screen, ids.api);
      expect(after.img?.getAttribute("src")).toBe(PNG);
      const folder = screen.container.querySelector('[data-icon="folder"]');
      expect(folder?.getAttribute("class")).toContain("invisible");
      // Off, then on with the same bytes: the new <img> waits for its own load.
      store.setEnabled(false);
      await expect.poll(() => icons(screen, ids.api).marks).toEqual(["github"]);
      store.setEnabled(true);
      await expect.poll(() => atLoad.length).toBe(2);
      expect(atLoad[1]).toEqual({ folderHidden: false, opacity: "0" });
      await expect.poll(() => icons(screen, ids.api).avatar).toBe("loaded");
    } finally {
      document.removeEventListener("load", onLoad, true);
    }
  });

  it("shows the folder icon before the backend answers", async () => {
    const store = onStore({
      forge: () => new Promise(() => {}),
      ownerAvatar: () => new Promise(() => {}),
    });
    const screen = await show(store, [{ id: "p", path: "/w/p" }]);
    expect(icons(screen, "p")).toEqual({ marks: ["folder"], img: null, avatar: null });
  });

  it("two projects of one owner cause one request", async () => {
    const { client, ids } = await projects({ avatars: { octo: PNG } });
    const store = onStore(client);
    const screen = await show(store, [
      { id: ids.api, path: "/w/api" },
      { id: ids.web, path: "/w/web" },
    ]);
    await expect.poll(() => icons(screen, ids.web).avatar).toBe("loaded");
    await expect.poll(() => icons(screen, ids.api).avatar).toBe("loaded");
    expect(client.avatarRequests()).toEqual(["octo"]);
  });

  it("with the setting off shows the forge mark and sends no request", async () => {
    const { client, ids } = await projects({ avatars: { octo: PNG }, avatarsEnabled: () => false });
    const store = new AvatarStore(client);
    store.setEnabled(false);
    const screen = await show(store, [
      { id: ids.api, path: "/w/api" },
      { id: ids.lab, path: "/w/lab" },
    ]);
    await expect.poll(() => icons(screen, ids.api).marks).toEqual(["github"]);
    await expect.poll(() => icons(screen, ids.lab).marks).toEqual(["gitlab"]);
    expect(icons(screen, ids.api).img).toBeNull();
    expect(client.avatarRequests()).toEqual([]);
  });

  it("a failed fetch shows the folder icon and no image", async () => {
    const { client, ids } = await projects({ avatars: { octo: null } });
    const store = onStore(client);
    const screen = await show(store, [{ id: ids.api, path: "/w/api" }]);
    await expect.poll(() => client.avatarRequests()).toEqual(["octo"]);
    await expect.poll(() => icons(screen, ids.api).marks).toEqual(["folder"]);
    expect(icons(screen, ids.api).img).toBeNull();
  });

  it("a shown avatar whose refresh fails goes back to the folder icon", async () => {
    const { client, ids } = await projects();
    // The backend's answer for octo; null once its refetch failed.
    let served: string | null = PNG;
    let now = 1_000;
    const store = new AvatarStore(
      { forge: (id) => client.forge(id), ownerAvatar: async () => served },
      () => now,
    );
    store.setEnabled(true);
    const screen = await show(store, [{ id: ids.api, path: "/w/api" }]);
    await expect.poll(() => icons(screen, ids.api).avatar).toBe("loaded");
    served = null;
    now += RECHECK_MS;
    store.request(ids.api, "/w/api");
    await expect
      .poll(() => icons(screen, ids.api))
      .toEqual({ marks: ["folder"], img: null, avatar: null });
  });

  it("an image that does not decode falls back to the folder, never a broken image", async () => {
    const { client, ids } = await projects({ avatars: { octo: BROKEN } });
    const store = onStore(client);
    const screen = await show(store, [{ id: ids.api, path: "/w/api" }]);
    await expect.poll(() => client.avatarRequests()).toEqual(["octo"]);
    await expect
      .poll(() => icons(screen, ids.api))
      .toEqual({ marks: ["folder"], img: null, avatar: null });
  });

  it("another forge shows its mark, and no remote the folder", async () => {
    const { client, ids } = await projects();
    const store = onStore(client);
    const screen = await show(store, [
      { id: ids.lab, path: "/w/lab" },
      { id: "home", path: "/home/me" },
    ]);
    await expect.poll(() => icons(screen, ids.lab).marks).toEqual(["gitlab"]);
    // A failed answer, here an unknown project, keeps the folder.
    await expect.poll(() => icons(screen, "home").marks).toEqual(["folder"]);
    expect(client.avatarRequests()).toEqual([]);
  });

  it("shows the folder icon until the setting is read", async () => {
    const { client, ids } = await projects({ avatars: { octo: PNG } });
    const store = new AvatarStore(client);
    const screen = await show(store, [{ id: ids.api, path: "/w/api" }]);
    await expect.poll(() => store.snapshot(ids.api, "/w/api").forge?.owner).toBe("octo");
    expect(icons(screen, ids.api)).toEqual({ marks: ["folder"], img: null, avatar: null });
    expect(client.avatarRequests()).toEqual([]);
    store.setEnabled(true);
    await expect.poll(() => icons(screen, ids.api).avatar).toBe("loaded");
  });

  it("without a store shows the folder icon", async () => {
    const screen = await render(
      <div data-row="x">
        <ProjectIcon store={undefined} id="x" path="/" />
      </div>,
    );
    expect(screen.container.querySelector('[data-icon="folder"]')).not.toBeNull();
  });
});
