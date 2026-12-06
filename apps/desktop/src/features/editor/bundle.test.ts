// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// A session that never opens a file pays nothing for the editor (ADR 0041).
// This builds the app as it ships and reads the chunks: CodeMirror stays out
// of everything the app loads at start, comes in one chunk loaded with
// `import()` on the first open, and each language package comes in a chunk
// of its own that the editor chunk loads with `import()` on first use. The
// merge view that Compare shows loads with `import()` on the first Compare.

import { join } from "node:path";

import { type Rolldown, build } from "vite";
import { expect, test } from "vitest";

type Chunk = Rolldown.OutputChunk;

const desktop = join(import.meta.dirname, "../../..");

/** The language packages and the module of each that only its file type needs. */
const LANGUAGES: readonly [string, RegExp][] = [
  ["JavaScript and TypeScript", /@codemirror\/lang-javascript\//u],
  ["Python", /@codemirror\/lang-python\//u],
  ["Rust", /@codemirror\/lang-rust\//u],
  ["Go", /@codemirror\/lang-go\//u],
  ["JSON", /@codemirror\/lang-json\//u],
  ["YAML", /@codemirror\/lang-yaml\//u],
  ["Markdown", /@codemirror\/lang-markdown\//u],
  ["CSS", /@codemirror\/lang-css\//u],
  ["HTML", /@codemirror\/lang-html\//u],
  ["SQL", /@codemirror\/lang-sql\//u],
  ["Shell", /@codemirror\/legacy-modes\/mode\/shell\./u],
  ["TOML", /@codemirror\/legacy-modes\/mode\/toml\./u],
];

const CODEMIRROR = /\/(?:@codemirror|@lezer)\//u;
const EDITOR_CHUNK = /\/src\/features\/editor\/codemirror\.ts$/u;

/** The chunks `roots` load before they run: themselves and their static imports. O(chunks). */
function staticClosure(roots: readonly Chunk[], byFile: ReadonlyMap<string, Chunk>): Set<Chunk> {
  const seen = new Set<Chunk>();
  const queue = [...roots];
  for (let chunk = queue.pop(); chunk; chunk = queue.pop()) {
    if (seen.has(chunk)) continue;
    seen.add(chunk);
    for (const file of chunk.imports) {
      const next = byFile.get(file);
      if (next) queue.push(next);
    }
  }
  return seen;
}

test("the editor chunk and each language chunk load only on first use", async () => {
  const result = await build({
    root: desktop,
    configFile: join(desktop, "vite.config.ts"),
    logLevel: "silent",
    build: { write: false, sourcemap: false },
  });
  const outputs = Array.isArray(result) ? result : [result];
  const chunks = outputs
    .flatMap((output) => ("output" in output ? output.output : []))
    .filter((item): item is Chunk => item.type === "chunk");
  const byFile = new Map(chunks.map((chunk) => [chunk.fileName, chunk]));
  const owner = (module: RegExp): Chunk => {
    const found = chunks.filter((chunk) => chunk.moduleIds.some((id) => module.test(id)));
    expect(
      found.map((chunk) => chunk.fileName),
      `chunks holding ${module.source}`,
    ).toHaveLength(1);
    return found[0]!;
  };

  const entries = chunks.filter((chunk) => chunk.isEntry);
  expect(entries.length).toBeGreaterThan(0);
  const startup = staticClosure(entries, byFile);
  const atStart = [...startup].flatMap((chunk) =>
    chunk.moduleIds.filter((id) => CODEMIRROR.test(id) || EDITOR_CHUNK.test(id)),
  );
  expect(atStart).toEqual([]);

  const editor = owner(EDITOR_CHUNK);
  expect(startup.has(editor)).toBe(false);
  expect(chunks.some((chunk) => chunk.dynamicImports.includes(editor.fileName))).toBe(true);
  const withEditor = staticClosure([editor], byFile);
  expect(
    [...withEditor].some((c) => c.moduleIds.some((id) => id.includes("@codemirror/view/"))),
  ).toBe(true);

  // What the editor chunk's `import()` calls load. A call may land on a small
  // facade chunk that imports the shared chunk holding the package.
  const onDemand = staticClosure(
    editor.dynamicImports.flatMap((file) => byFile.get(file) ?? []),
    byFile,
  );
  const languageChunks = new Set<Chunk>();
  for (const [name, module] of LANGUAGES) {
    const language = owner(module);
    languageChunks.add(language);
    expect(startup.has(language), `${name} at start`).toBe(false);
    expect(withEditor.has(language), `${name} with the editor chunk`).toBe(false);
    expect(onDemand.has(language), `${name} loaded by the editor`).toBe(true);
  }
  expect(languageChunks.size, "one chunk per language").toBe(LANGUAGES.length);

  // The merge view comes with Compare, after a conflict, and with nothing else.
  const compare = owner(/features\/editor\/compare\.ts$/u);
  const merge = owner(/@codemirror\/merge\//u);
  for (const chunk of [compare, merge]) {
    expect(startup.has(chunk), `${chunk.fileName} at start`).toBe(false);
    expect(withEditor.has(chunk), `${chunk.fileName} with the editor chunk`).toBe(false);
  }
  expect(chunks.some((chunk) => chunk.dynamicImports.includes(compare.fileName))).toBe(true);
  expect(staticClosure([compare], byFile).has(merge)).toBe(true);
}, 120_000);
