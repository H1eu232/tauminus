// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it } from "vitest";

import { HOSTS, PROJECTS, TEN_HOSTS } from "../../e2e/fixtures/data.ts";
import { fakeHosts } from "./fake-hosts.ts";
import { fakeSeededProjects } from "./fake-seed.ts";

afterEach(() => {
  globalThis.tauminusSeed = undefined;
});

describe("a seeded fake", () => {
  it("starts empty with no seed, as every spec expects", async () => {
    const view = await fakeHosts().list();
    expect(view.hosts).toEqual([]);
    expect(view.groups).toEqual([]);
    const projects = await (await fakeSeededProjects()).list();
    expect(projects.map((project) => project.name)).toEqual(["Home"]);
  });

  it("lists the reference's saved hosts and groups", async () => {
    globalThis.tauminusSeed = TEN_HOSTS;
    const view = await fakeHosts().list();
    expect(view.hosts.map((host) => host.label)).toEqual(
      HOSTS.map((host) => host.label).toSorted(),
    );
    expect(view.groups.map((group) => group.name).toSorted()).toEqual([
      "Development",
      "Edge",
      "Home lab",
      "Production",
    ]);
    expect(view.hosts.find((host) => host.label === "prod-web")?.guarded).toBe(true);
    expect(view.hosts.find((host) => host.label === "dev-box")?.target?.destination.user).toBe(
      "vinh",
    );
  });

  it("lists the reference's 17 projects, Home first", async () => {
    globalThis.tauminusSeed = TEN_HOSTS;
    const projects = await (await fakeSeededProjects()).list();
    expect(projects).toHaveLength(PROJECTS.length + 1);
    expect(projects[0]?.name).toBe("Home");
    expect(projects[0]?.path).toBe("C:\\Users\\vinh");
    expect(projects.map((project) => project.name)).toContain("customer-portal-billing-migration");
  });
});
