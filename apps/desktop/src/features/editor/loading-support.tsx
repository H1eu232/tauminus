// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The first-use check that loading.test.tsx and loading-reverse.test.tsx run
// in opposite orders. Each test file has its own module registry, and a
// mocked package records itself the first time anything imports it by name.
// A loader that imports a package it should not is caught in the order where
// that package comes after it; the two orders between them cover every pair.
// A package's own imports of another language package (Markdown needs HTML,
// HTML needs CSS and JavaScript) are pre-bundled with it and not recorded:
// the record holds what the app imports by name.

import { language } from "@codemirror/language";
import { EditorView } from "@codemirror/view";
import { expect } from "vitest";
import { render } from "vitest-browser-react";
import { page } from "vitest/browser";

import { AppShell } from "@/app/shell.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeForwards } from "@/ipc/fake-forwards.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { FakeProjectFilesClient } from "@/ipc/fake-project-files.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";

import { EditorStore, type OpenRequest } from "./editor-store.ts";
import { EditorPane } from "./EditorPane.tsx";

/** A file of each type: its text, the package it loads and the grammar it gets. */
const FILES: Readonly<Record<string, { text: string; loads: string; grammar: string }>> = {
  "main.py": { text: "def f():\n    pass\n", loads: "python", grammar: "python" },
  "lib.pyi": { text: "x: int\n", loads: "python", grammar: "python" },
  "app.ts": { text: "const a = 1;\n", loads: "javascript", grammar: "typescript" },
  "view.tsx": { text: "const v = <b />;\n", loads: "javascript", grammar: "typescript" },
  "util.mjs": { text: "export {};\n", loads: "javascript", grammar: "javascript" },
  "build.sh": { text: "echo hi\n", loads: "shell", grammar: "shell" },
  ".bashrc": { text: "alias l=ls\n", loads: "shell", grammar: "shell" },
  "lib.rs": { text: "fn main() {}\n", loads: "rust", grammar: "rust" },
  "main.go": { text: "package main\n", loads: "go", grammar: "go" },
  "data.json": { text: "{}\n", loads: "json", grammar: "json" },
  "ci.yml": { text: "on: push\n", loads: "yaml", grammar: "yaml" },
  "Cargo.toml": { text: "[package]\n", loads: "toml", grammar: "toml" },
  "style.css": { text: "a { color: red; }\n", loads: "css", grammar: "css" },
  "page.html": { text: "<p>hi</p>\n", loads: "html", grammar: "html" },
  "README.md": { text: "# Title\n", loads: "markdown", grammar: "markdown" },
  "query.sql": { text: "select 1;\n", loads: "sql", grammar: "sql" },
};

/** The files in one order; the reverse test runs them backwards. */
export const IN_ORDER: readonly string[] = Object.keys(FILES);

/** Every language package the editor loads with import(): one each. */
const PACKAGES = new Set(Object.values(FILES).map((file) => file.loads));

const shells: AppShell[] = [];
export function disposeShells(): void {
  for (const shell of shells.splice(0)) shell.dispose();
}

/**
 * Opens a plain file, then `paths` in turn. The plain file loads the editor
 * chunk alone; each other file adds its own package on the first file of its
 * type and nothing else, and gets that package's grammar.
 */
export async function checkFirstUse(loaded: readonly string[], paths: readonly string[]) {
  const files = new FakeProjectFilesClient();
  await files.write("p", "notes.txt", "plain\n");
  for (const [path, { text }] of Object.entries(FILES))
    // oxlint-disable-next-line no-await-in-loop -- the fake writes in order
    await files.write("p", path, text);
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
  const client = {
    read: (project: string, path: string) => files.read(project, path),
    readRange: (project: string, path: string, offset: number, length: number) =>
      files.readRange(project, path, offset, length),
    write: () => Promise.reject(new Error("This test never saves.")),
  };
  const request = (path: string): OpenRequest => ({
    projectId: "p",
    projectName: "Work",
    host: "This computer",
    hostId: null,
    scope: { host: null, root: "/p", context: "test" },
    files: client,
    path,
  });
  const store = new EditorStore();
  await render(
    <div style={{ position: "relative", width: 640, height: 360 }}>
      <EditorPane store={store} projectId="p" shell={shell} />
    </div>,
  );
  // Nothing opened, nothing loaded.
  expect(loaded).toEqual([]);

  /** Opens `path`, waits for its grammar, and returns the view. */
  const open = async (path: string, expected: readonly string[]) => {
    store.open(request(path));
    const text = page.getByRole("textbox", { name: `Edit ${path}` });
    await expect.element(text).toBeVisible();
    await expect.poll(() => [...loaded], { message: `loaded after ${path}` }).toEqual(expected);
    const content = text.element();
    const view = content instanceof HTMLElement ? EditorView.findFromDOM(content) : null;
    if (!view) throw new Error("no editor view");
    return view;
  };
  const seen = ["editor"];
  await open("notes.txt", seen);
  for (const path of paths) {
    const file = FILES[path];
    if (!file) throw new Error(`no file ${path}`);
    if (!seen.includes(file.loads)) seen.push(file.loads);
    // oxlint-disable-next-line no-await-in-loop -- each open is checked before the next
    const view = await open(path, seen);
    // oxlint-disable-next-line no-await-in-loop -- as above
    await expect
      .poll(() => view.state.facet(language)?.name, { message: `grammar of ${path}` })
      .toBe(file.grammar);
  }
  expect(seen).toHaveLength(PACKAGES.size + 1);
  // Give a late import time to show up, then check nothing else came.
  await new Promise((resolve) => setTimeout(resolve, 200));
  expect(loaded).toEqual(seen);
  return seen;
}
