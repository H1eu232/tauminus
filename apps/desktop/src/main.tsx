// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import { EditorStore } from "@/features/editor/editor-store.ts";
import { editorPolicy } from "@/features/editor/policy.ts";
import { InspectorStore } from "@/features/inspector/inspector-store.ts";
import { inspectorClient, gitClient } from "@/ipc/index.ts";

import { Root } from "@/app/Root.tsx";
import { openSettingsStorage } from "@/app/settings-storage.ts";
import { importLegacyWorkspaces } from "@/features/workspace/persist.ts";
import { AppShell } from "@/app/shell.ts";
import {
  type ForwardSpec,
  agentsClient,
  filesClient,
  runtimeClient,
  migrationNoticeClient,
  forwardsClient,
  historyClient,
  hostsClient,
  hostLinksClient,
  layoutClient,
  lifecycleClient,
  linkOpener,
  projectsClient,
  recentsClient,
  installClient,
  hostDependenciesClient,
  preflightClient,
  sessionInventoryClient,
  zmodemClient,
  recordingsClient,
  serialClient,
  sessionClient,
  settingsClient,
  snippetsClient,
  syncClient,
  triggersClient,
  clipboardGateClient,
  textClipboard,
  updatesClient,
  vaultClient,
  workspacesClient,
} from "@/ipc/index.ts";
import "@/app/styles.css";

// xterm.js measures its cell from the font when a terminal opens, so the
// bundled fonts load first. They come from disk; the cap only guards a
// webview that never settles the promise.
await Promise.race([
  Promise.all([
    document.fonts.load('13px "JetBrains Mono Variable"'),
    document.fonts.load('600 13px "JetBrains Mono Variable"'),
    document.fonts.load('14px "Geist Variable"'),
  ]),
  new Promise((resolve) => setTimeout(resolve, 500)),
]).catch(() => {});

const root = document.getElementById("root");
if (!root) {
  throw new Error("index.html is missing #root");
}

// The old `tauminus.*` keys move into the backend's settings store before the
// shell reads them; the shell then reads and writes them through `storage`.
const settingsStore = await settingsClient(safeLocalStorage());
const storage = await openSettingsStorage(safeLocalStorage(), settingsStore);

// Created outside React so StrictMode's double mount cannot open or close sessions.
const inspector = new InspectorStore(await inspectorClient(), await gitClient());
const shell = new AppShell({
  sessions: await sessionClient(),
  gateInput: (await agentsClient()).gateInput,
  preflight: await preflightClient(),
  installs: await installClient(),
  dependencies: await hostDependenciesClient(),
  hosts: await hostsClient(),
  hostLinks: await hostLinksClient(),
  inventory: await sessionInventoryClient(),
  vault: await vaultClient(),
  history: await historyClient(),
  projects: await projectsClient(),
  layout: await layoutClient(),
  lifecycle: await lifecycleClient(),
  recents: await recentsClient(),
  forwards: await forwardsClient((host, rule) => ruleLabel(host, rule), {
    list: (host) => shell.hosts.getSnapshot().view.hosts.find((h) => h.id === host)?.forwards ?? [],
    save: (host, forwards) => saveRules(host, forwards),
  }),
  files: await filesClient(),
  serial: await serialClient(),
  recordings: await recordingsClient(),
  runtime: await runtimeClient(),
  migrationNotice: await migrationNoticeClient(),
  zmodem: await zmodemClient(),
  snippets: await snippetsClient(
    (host) => shell.hosts.getSnapshot().view.hosts.find((h) => h.id === host)?.startup ?? [],
  ),
  sync: await syncClient(),
  triggers: await triggersClient((host) => triggersOf(host)),
  links: await linkOpener(),
  userAgent: navigator.userAgent,
  storage,
  root: document.documentElement,
  clipboard: await textClipboard(),
  clipboardGate: await clipboardGateClient(),
  // End-to-end tests read the screen from the DOM renderer; a benchmark
  // build may pin one to compare them.
  renderer: import.meta.env.MODE === "e2e" ? "dom" : rendererOverride(),
  updates: await updatesClient(safeLocalStorage()),
  settings: settingsStore,
});
// Holds the open files; CodeMirror itself loads on the first one. It reads the
// auto save setting and each host's policy when a save would start, and
// watches both.
const editor = new EditorStore(undefined, editorPolicy(shell));
// The theme and the other appearance settings apply before the first paint.
await shell.settings.load();
// The old saved workspaces move into `state.db` once. Then the tabs the
// backend kept open again and every change to them is saved. When the
// person chose a new terminal at launch, one opens instead and the kept
// tabs wait for Restore session on Start.
const workspaces = await workspacesClient();
void importLegacyWorkspaces(safeLocalStorage(), workspaces).then((notice) => {
  if (notice) shell.hosts.notify(notice);
});
await shell.restoreWorkspace(workspaces, shell.settings.launchMode === "restore");
// The sidebar, its tree and the Inspector open as they were left, with the projects in.
await Promise.all([
  shell.projects.load(),
  shell.tree.load(),
  shell.loadSidebar(),
  shell.loadInspector(),
]);
void shell.snippets?.load();
void shell.sync?.listen().catch((error: unknown) => console.warn("sync listen failed", error));
void shell.triggers?.load();
void shell.updates?.startup();
// Only a benchmark build has this flag; other builds drop the import.
if (import.meta.env.VITE_TAUMINUS_BENCH === "1") {
  void import("@/bench/run.ts").then(({ runBenchmark }) => runBenchmark(shell));
}

createRoot(root).render(
  <StrictMode>
    <Root shell={shell} inspector={inspector} editor={editor} />
  </StrictMode>,
);

/**
 * The highlight sets a saved host and its groups name, nearest first, for
 * the `e2e` build's fake. O(d·k).
 */
function triggersOf(host: string): string[] {
  const { hosts, groups } = shell.hosts.getSnapshot().view;
  const saved = hosts.find((h) => h.id === host);
  const out: string[] = [...(saved?.settings.triggers ?? [])];
  let group = saved?.group ?? null;
  for (let depth = 0; group !== null && depth < 16; depth += 1) {
    const level = groups.find((g) => g.id === group);
    out.push(...(level?.settings.triggers ?? []));
    group = level?.parent ?? null;
  }
  return [...new Set(out)];
}

/** A rule's name, for the `e2e` build's fake forwarding. */
function ruleLabel(host: string, rule: string): string {
  const saved = shell.hosts.getSnapshot().view.hosts.find((h) => h.id === host);
  return saved?.forwards.find((r) => r.id === rule)?.label ?? "";
}

/** Saves `forwards` as a saved host's rules, for the `e2e` build's fake forwarding. */
async function saveRules(host: string, forwards: ForwardSpec[]): Promise<void> {
  const saved = shell.hosts.getSnapshot().view.hosts.find((h) => h.id === host);
  if (!saved) throw new Error(`no host ${host}`);
  await shell.hosts.saveHost({
    id: saved.id,
    label: saved.label,
    address: saved.address,
    group: saved.group,
    tags: saved.tags,
    settings: saved.settings,
    forwards,
    startup: saved.startup,
    protocol: saved.protocol,
  });
}

function rendererOverride(): "auto" | "dom" | "webgl" {
  const value = import.meta.env.VITE_TAUMINUS_RENDERER;
  return value === "dom" || value === "webgl" ? value : "auto";
}

function safeLocalStorage(): Storage | undefined {
  try {
    return window.localStorage;
  } catch {
    return undefined;
  }
}
