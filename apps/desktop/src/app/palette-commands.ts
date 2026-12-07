// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { formatEndpoint } from "@/features/ssh/destination.ts";
import { snippetTitle } from "@/features/snippets/snippets-store.ts";
import type { Tab } from "@/features/workspace/workspace.ts";
import type { HostView, ProjectView, SnippetView } from "@/ipc/index.ts";

import type { Command } from "./commands.ts";
import { type AppShell, type PaletteScope, specFor } from "./shell.ts";

export function paletteCommands(
  shell: AppShell,
  scope: PaletteScope,
  tabs: readonly Tab[],
  hosts: readonly HostView[],
  projects: readonly ProjectView[],
  names: ReadonlyMap<string, string>,
  snippets: readonly SnippetView[],
): Command[] {
  const hostNames = new Map(hosts.map((host) => [host.id, host.label]));
  const projectsById = new Map(projects.map((project) => [project.id, project]));
  const openTabs = tabs.map((tab): Command => {
    const label = names.get(tab.id) ?? "Terminal";
    const place = shell.tabPlace(tab);
    const host =
      place.host === null
        ? "This computer"
        : (hostNames.get(place.host) ?? place.hostLabel ?? "Saved host");
    const project = place.project === null ? undefined : projectsById.get(place.project);
    const folder = project?.host === place.host ? project.path || project.name : undefined;
    return {
      id: `nav.tab.${tab.id}`,
      group: "Project & sessions",
      label,
      target: folder ? `${folder} on ${host}` : host,
      keywords: ["tab", "session", `go to ${label}`, ...(tab.kind === "agent" ? ["agent"] : [])],
      run: () => shell.showTabFromPalette(tab.id),
    };
  });
  const savedProjects = projects.map((project): Command => {
    const host =
      project.host === null ? "This computer" : (hostNames.get(project.host) ?? "Saved host");
    return {
      id: `nav.project.${project.id}`,
      group: "Project & sessions",
      label: project.name,
      target: project.path ? `${project.path} on ${host}` : host,
      keywords: ["project", "folder"],
      available: () => (project.hostKnown ? undefined : "This project's saved host was removed"),
      run: () => shell.selectProject(project),
    };
  });
  if (scope === "projects") return [...openTabs, ...savedProjects];

  return [
    ...shell.commands.list().filter(({ id }) => id !== "palette.open"),
    ...openTabs,
    ...savedProjects,
    ...(shell.preflight
      ? [
          { host: null, label: "This computer" },
          ...hosts
            .filter((host) => host.protocol === "ssh")
            .map((host) => ({ host: host.id, label: host.label })),
        ].map(({ host, label }): Command => ({
          id: `preflight.run.${host ?? "local"}`,
          group: "Host tools",
          label: `Check environment on ${label}`,
          keywords: ["preflight", "shells", "agents", "runtimes"],
          run: () => shell.checkEnvironment(host, label),
        }))
      : []),
    ...hosts.map((host): Command => ({
      id: `nav.host.${host.id}`,
      group: "Host tools",
      label: `Connect to ${host.label}`,
      target: host.target ? formatEndpoint(host.target.destination) : host.address,
      keywords: ["saved host", host.label],
      available: () => {
        const spec = specFor(host);
        return typeof spec === "string" ? spec : undefined;
      },
      run: () => {
        shell.connectHost(host);
      },
    })),
    // Attach the scanned runtime identity in its project when one was confirmed.
    ...hosts.flatMap((host) =>
      (shell.inventory?.state(host.id).view?.sessions ?? [])
        .filter((session) => session.runtime === "tmux")
        .map((session): Command => ({
          id: `runtime.attach.${host.id}.${session.id}`,
          group: "Project & sessions",
          label: `Attach tmux session ${session.name}`,
          target: host.label,
          keywords: ["tmux", "session", "attach", session.name, host.label],
          run: () => {
            const placement = shell.inventory
              ?.state(host.id)
              .view?.sessions.find(
                (current) => current.instance === session.instance && current.id === session.id,
              )?.placement;
            const project =
              placement?.kind === "project" && placement.confirmed
                ? shell.projects
                    .getSnapshot()
                    .projects.find((p) => p.host === host.id && p.id === placement.projectId)
                : undefined;
            shell.attachRuntimeSession(
              host.id,
              { instance: session.instance, runtimeId: session.id },
              session.witness ?? 0,
              project ? { host: host.id, project: project.id, kind: "terminal" } : undefined,
            );
          },
        })),
    ),
    ...snippets.map((snippet): Command => ({
      id: `snippet.run.${snippet.id}`,
      group: "Terminal & agents",
      label: `Run snippet: ${snippet.name}`,
      ...(snippet.folder ? { target: snippet.folder } : {}),
      keywords: ["snippet", `run snippet: ${snippetTitle(snippet)}`],
      available: () =>
        shell.activeController() ? undefined : "Open a terminal to run a snippet in",
      run: () => shell.chooseSnippet(snippet.id),
    })),
    ...hosts.flatMap((host) =>
      host.forwards.flatMap((rule): Command[] => {
        const id = rule.id;
        const { forwards } = shell;
        if (!forwards || !id) return [];
        const stop = forwards.isRunning(host.id, id) || forwards.isStarting(host.id, id);
        const verb = stop ? "Stop" : "Start";
        return [
          {
            id: `forward.toggle.${JSON.stringify([host.id, id])}`,
            group: "Host tools",
            label: `${verb} forward: ${rule.label}`,
            target: host.label,
            keywords: ["forward", "tunnel", rule.label],
            run: () => shell.toggleForward(host.id, id),
          },
        ];
      }),
    ),
  ];
}
