// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Shared by the editor's browser tests: a project of files in the fake, the
// store over it, the pane as the app mounts it, and ways to reach the text.

import { EditorView } from "@codemirror/view";
import { expect, vi } from "vitest";
import { page } from "vitest/browser";

import { AppShell } from "@/app/shell.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeForwards } from "@/ipc/fake-forwards.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { FakeProjectFilesClient } from "@/ipc/fake-project-files.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type { InspectorClient } from "@/ipc/inspector.ts";

import type * as Chunk from "./codemirror.ts";
import { EditorStore, type EditorFiles, type OpenRequest } from "./editor-store.ts";
import { EditorPane } from "./EditorPane.tsx";

/** Shells a test made; `afterEach` disposes them with `disposeShells`. */
const shells: AppShell[] = [];
export function disposeShells(): void {
  for (const shell of shells.splice(0)) shell.dispose();
}

export const SOURCE = "function a() {\n  if (b) {\n    c();\n  }\n}\n";

/** What the store reads when a save would start; tests change them as they go. */
export interface Policy {
  autoSave: boolean;
  hostManual: string | undefined;
}

export async function fixture(load?: () => Promise<typeof Chunk>, policy: Partial<Policy> = {}) {
  const settings: Policy = { autoSave: false, hostManual: undefined, ...policy };
  const files = new FakeProjectFilesClient();
  await files.create("p", "src", "dir");
  await files.write("p", "src/app.ts", SOURCE);
  await files.write("p", "src/main.py", "def f():");
  await files.write("p", "notes.txt", "list (");
  await files.write("p", "locked.txt", "fixed\n");
  await files.write("p", "image.bin", "a\u0000b");
  await files.write("p", "big.log", "x".repeat(10 * 1024 * 1024 + 1));
  await files.write("q", "other.txt", "other project\n");
  const client: EditorFiles = {
    read: vi.fn<InspectorClient["read"]>(async (project, path) => {
      const read = await files.read(project, path);
      // A file whose mode lets no one write.
      return path === "locked.txt" ? { ...read, entry: { ...read.entry, mode: 0o444 } } : read;
    }),
    readRange: (project, path, offset, length) => files.readRange(project, path, offset, length),
    write: vi.fn<InspectorClient["write"]>((project, _scope, path, text, options) =>
      files.save(project, path, text, options.expected),
    ),
  };
  const shell = new AppShell({
    sessions: fakeSessions,
    hosts: fakeHosts(),
    vault: fakeVault(),
    forwards: fakeForwards((_host, rule) => rule),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(shell);
  const watchers = new Set<() => void>();
  const store = new EditorStore(load, {
    autoSave: () => settings.autoSave,
    hostManual: () => settings.hostManual,
    watch: (changed) => watchers.add(changed),
  });
  /** As the host list does when a host's policy changes. */
  const policyChanged = () => {
    for (const changed of watchers) changed();
  };
  const request = (path: string, projectId = "p"): OpenRequest => ({
    projectId,
    projectName: projectId === "p" ? "Work" : "Other",
    host: "This computer",
    hostId: null,
    scope: { host: null, root: `/${projectId}`, context: "test" },
    files: client,
    path,
  });
  const text = async (path: string, projectId = "p") => {
    const read = await files.read(projectId, path);
    return read.kind === "text" ? new TextDecoder().decode(read.bytes) : undefined;
  };
  return { files, client, shell, store, request, text, settings, policyChanged };
}

export type Fixture = Awaited<ReturnType<typeof fixture>>;

export function Mounted({ f, projectId = "p" }: { f: Fixture; projectId?: string }) {
  return (
    <>
      <div style={{ position: "relative", width: 640, height: 360 }}>
        <EditorPane store={f.store} projectId={projectId} shell={f.shell} />
      </div>
      <button type="button">After the editor</button>
    </>
  );
}

export const textbox = (path: string) => page.getByRole("textbox", { name: `Edit ${path}` });

/** The CodeMirror view the store mounted, found from its DOM as a test may. */
export async function viewOf(path: string): Promise<EditorView> {
  await expect.element(textbox(path)).toBeVisible();
  const content = textbox(path).element();
  const view = content instanceof HTMLElement ? EditorView.findFromDOM(content) : null;
  if (!view) throw new Error("no editor view");
  return view;
}

/** Puts the cursor at the end of the text and focuses it. */
export async function toEnd(path: string): Promise<EditorView> {
  const view = await viewOf(path);
  view.focus();
  view.dispatch({ selection: { anchor: view.state.doc.length } });
  return view;
}

export const mod = () => (navigator.platform.startsWith("Mac") ? "Meta" : "Control");
