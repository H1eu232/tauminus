// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it } from "vitest";
import { render } from "vitest-browser-react";
import { FakeAgents } from "@/ipc/fake-agents.ts";
import { agentKeyId } from "@/ipc/agents.ts";
import { AgentTabStatus } from "./AgentTabStatus.tsx";

it("follows the launched session from Starting through evidence and link loss", async () => {
  const client = new FakeAgents();
  client.trackHooks("build");
  const request = {
    hostId: "build",
    projectId: "p",
    folder: "/work",
    cli: "codex",
    executable: null,
    args: [],
  };
  const key = await client.start(request);
  const other = await client.start(request);
  const screen = await render(
    <AgentTabStatus agents={async () => client} session={agentKeyId(key)} id="status" />,
  );
  client.report(other, { activity: "idle" });
  await expect.element(screen.getByText("Starting")).toBeVisible();
  client.report(key, { activity: "needsInput" });
  await expect.element(screen.getByText("Needs input")).toBeVisible();
  client.loseLink("build");
  await expect.element(screen.getByText("Needs input (cached)")).toBeVisible();
  client.remove(key);
  await expect.element(screen.getByText("Unknown")).toBeVisible();
});
