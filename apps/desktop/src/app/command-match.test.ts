// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { groupCommands, scoreCommand } from "./command-match.ts";
import type { Command } from "./commands.ts";

const makeCommand = (
  id: string,
  group: Command["group"],
  fields: Partial<Command> = {},
): Command => ({
  id,
  label: id,
  group,
  keywords: [],
  run: () => {},
  ...fields,
});

const disabled = () => "No connection";

describe("palette ranking", () => {
  it.each([
    ["terminal settings", [], "", "terminal", 100],
    ["open the terminal", [], "", "term", 60],
    ["preferences", ["terminal font"], "", "terminal font", 50],
    ["preferences", ["switch project"], "", "project", 50],
    ["preferences", ["switch project"], "", "proj", 30],
    ["Café", [], "", "cafe", 100],
    ["Settings", [], "", "s e", 0],
    ["open terminal", ["inally commands"], "", "inal", 40],
    ["preferences", ["terminal"], "term", "term", 30],
    ["preferences", [], "/usr/local", "usr", 20],
    ["preferences", ["terminal"], "", "minal", 10],
    ["preferences", ["terminal"], "", "unrelated", 0],
  ] as const)(
    "scores %s with keywords %j and target %s for %s",
    (label, keywords, target, query, score) => {
      expect(scoreCommand({ label, keywords, target }, query)).toBe(score);
    },
  );

  it("finds contextual results when the query spans the label and target", () => {
    const forward = { label: "Start forward: database", target: "Production", keywords: [] };
    const snippet = { label: "Run snippet: greet", target: "Demo", keywords: [] };
    expect(scoreCommand(forward, "production database")).toBe(10);
    expect(scoreCommand(snippet, "greet demo")).toBe(10);
    expect(scoreCommand(forward, "staging database")).toBe(0);
  });

  it("keeps the fixed group order and available recents in most-recent order", () => {
    const commands = [
      makeCommand("settings", "Settings"),
      makeCommand("host", "Host tools"),
      makeCommand("session", "Project & sessions"),
      makeCommand("terminal", "Terminal & agents"),
      makeCommand("navigate", "Navigate"),
      makeCommand("disabled", "Navigate", { available: () => "Unavailable" }),
    ];
    const groups = groupCommands(commands, "   ", ["session", "removed", "disabled", "navigate"]);
    expect(groups.map(({ group }) => group)).toEqual([
      "Recent",
      "Navigate",
      "Terminal & agents",
      "Project & sessions",
      "Host tools",
      "Settings",
    ]);
    expect(groups[0]?.rows.map(({ command }) => command.id)).toEqual(["session", "navigate"]);
  });

  it("sorts groups by their best row and ranks rows within their group", () => {
    const commands = [
      makeCommand("substring", "Navigate", { label: "Lock midterminal" }),
      makeCommand("word", "Navigate", { label: "Open terminal" }),
      makeCommand("keyword", "Settings", { keywords: ["term"] }),
      makeCommand("prefix", "Settings", { label: "Terminal colours" }),
    ];
    const groups = groupCommands(commands, " TERM ", ["word"]);
    expect(groups.map(({ group, rows }) => [group, rows.map(({ command }) => command.id)])).toEqual(
      [
        ["Settings", ["prefix", "keyword"]],
        ["Navigate", ["word", "substring"]],
      ],
    );
  });

  it("preserves fixed group and registration order on score ties", () => {
    const commands = [
      makeCommand("settings", "Settings", { label: "Test settings" }),
      makeCommand("later", "Navigate", { label: "Test the panel" }),
      makeCommand("earlier", "Navigate", { label: "Test the sidebar" }),
    ];
    const groups = groupCommands(commands, "test", []);
    expect(groups.map(({ group, rows }) => [group, rows.map(({ command }) => command.id)])).toEqual(
      [
        ["Navigate", ["later", "earlier"]],
        ["Settings", ["settings"]],
      ],
    );
  });

  it("normalizes extra whitespace and diacritics in the query", () => {
    const vault = makeCommand("vault", "Host tools", { label: "Open the vault" });
    const cafe = makeCommand("cafe", "Navigate", { label: "Café" });
    expect(groupCommands([vault], " OPEN   THE ", [])[0]?.rows[0]?.score).toBe(100);
    expect(groupCommands([cafe], " CÁFE ", [])[0]?.rows[0]?.score).toBe(100);
  });

  it("deducts 15 points from disabled matches and keeps even negative scores visible", () => {
    const commands = [
      makeCommand("word", "Navigate", { label: "Open terminal", available: disabled }),
      makeCommand("keyword", "Settings", { keywords: ["term"] }),
      makeCommand("inside", "Host tools", { keywords: ["midterm"], available: disabled }),
      makeCommand("unrelated", "Host tools", { available: disabled }),
    ];
    const groups = groupCommands(commands, "term", []);
    expect(
      groups.flatMap(({ rows }) => rows.map(({ command, score }) => [command.id, score])),
    ).toEqual([
      ["keyword", 50],
      ["word", 45],
      ["inside", -5],
    ]);
  });
});
