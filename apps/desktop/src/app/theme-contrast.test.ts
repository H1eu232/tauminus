// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The color tokens in design/tokens.css, checked against WCAG 2.2 contrast
// ratios. Each theme is written twice (light as :root and .light, dark inside
// the media query and as .dark); the copies must match.

import { readFileSync } from "node:fs";

import { describe, expect, test } from "vitest";

const css = readFileSync(new URL("../design/tokens.css", import.meta.url), "utf8");
const styles = readFileSync(new URL("./styles.css", import.meta.url), "utf8");

/** The custom properties declared in the first block that opens with `selector {`. */
function block(selector: string): Map<string, string> {
  const start = css.indexOf(`${selector} {`);
  if (start < 0) throw new Error(`tokens.css has no ${selector} block`);
  const end = css.indexOf("}", start);
  const vars = new Map<string, string>();
  for (const match of css.slice(start, end).matchAll(/(--[\w-]+):\s*([^;]+);/gu)) {
    vars.set(match[1] ?? "", (match[2] ?? "").trim());
  }
  return vars;
}

type Rgba = [number, number, number, number];

function toSrgb(linear: number): number {
  const v = Math.min(1, Math.max(0, linear));
  return (v <= 0.003_130_8 ? 12.92 * v : 1.055 * v ** (1 / 2.4) - 0.055) * 255;
}

/** oklch to sRGB, 0 to 255, using Bjorn Ottosson's matrices. */
function oklch(l: number, c: number, hue: number, alpha: number): Rgba {
  const h = (hue * Math.PI) / 180;
  const a = c * Math.cos(h);
  const b = c * Math.sin(h);
  const lc = (l + 0.396_337_777_4 * a + 0.215_803_757_3 * b) ** 3;
  const mc = (l - 0.105_561_345_8 * a - 0.063_854_172_8 * b) ** 3;
  const sc = (l - 0.089_484_177_5 * a - 1.291_485_548 * b) ** 3;
  return [
    toSrgb(4.076_741_662_1 * lc - 3.307_711_591_3 * mc + 0.230_969_929_2 * sc),
    toSrgb(-1.268_438_004_6 * lc + 2.609_757_401_1 * mc - 0.341_319_396_5 * sc),
    toSrgb(-0.004_196_086_3 * lc - 0.703_418_614_7 * mc + 1.707_614_701 * sc),
    alpha,
  ];
}

function parse(color: string): Rgba {
  const hex = /^#([\da-f]{6})$/iu.exec(color);
  if (hex) {
    const n = Number.parseInt(hex[1] ?? "", 16);
    return [(n >> 16) & 255, (n >> 8) & 255, n & 255, 1];
  }
  const ok = /^oklch\(([\d.]+) ([\d.]+) ([\d.]+)(?: \/ ([\d.]+))?\)$/u.exec(color);
  if (ok) return oklch(Number(ok[1]), Number(ok[2]), Number(ok[3]), Number(ok[4] ?? 1));
  throw new Error(`unsupported color ${color}`);
}

/** A translucent color painted over an opaque one. */
function over([r, g, b, a]: Rgba, [br, bg, bb]: Rgba): Rgba {
  return [r * a + br * (1 - a), g * a + bg * (1 - a), b * a + bb * (1 - a), 1];
}

function channel(v: number): number {
  const s = v / 255;
  return s <= 0.040_45 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
}

function luminance([r, g, b]: Rgba): number {
  return 0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b);
}

function contrast(fg: Rgba, bg: Rgba): number {
  const [a, b] = [luminance(fg), luminance(bg)];
  return (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
}

function rule(rulename: string): Map<string, string> {
  const start = styles.indexOf(`${rulename} {`);
  if (start < 0) throw new Error(`styles.css has no ${rulename} rule`);
  const body = styles.slice(start, styles.indexOf("}", start));
  return new Map(
    [...body.matchAll(/([\w-]+):\s*var\((--[\w-]+)\);/gu)].map((m) => [m[1] ?? "", m[2] ?? ""]),
  );
}

const ANSI = ["red", "green", "yellow", "blue", "magenta", "cyan", "white"];
const SURFACES = ["--tm-bg", "--tm-rail", "--tm-pane", "--tm-elev"];

test("each theme's two copies match", () => {
  const dark = block(".dark");
  const darkMedia = block(":root:not(.light)");
  const light = block(".light");
  const root = block(":root");
  expect(Object.fromEntries(darkMedia)).toEqual(Object.fromEntries(dark));
  expect(Object.fromEntries(root)).toEqual(Object.fromEntries(light));
  expect([...dark.keys()].toSorted()).toEqual([...light.keys()].toSorted());
});

describe.each([".dark", ".light"])("%s", (selector) => {
  const vars = block(selector);
  const color = (name: string): Rgba => parse(vars.get(name) ?? `missing ${name}`);
  const solid = (name: string, base: string): Rgba => over(color(name), color(base));

  /** The names whose color falls under `min` against `bg`; empty when all pass. */
  const below = (names: readonly string[], bg: Rgba, min: number) =>
    names.filter((name) => contrast(color(name), bg) < min);

  test.each(SURFACES)("text levels read on %s", (surface) => {
    const bg = color(surface);
    expect(contrast(color("--tm-text"), bg)).toBeGreaterThanOrEqual(7);
    expect(below(["--tm-text2", "--tm-muted", "--tm-dim"], bg, 4.5)).toEqual([]);
  });

  test.each(SURFACES)("state and status colors read on %s", (surface) => {
    const states = ["--tm-accent", "--tm-green", "--tm-amber", "--tm-red", "--tm-sky"];
    expect(below(states, color(surface), 4.5)).toEqual([]);
    const git = ["--tm-git-m", "--tm-git-a", "--tm-git-d", "--tm-git-new"];
    expect(below(git, color(surface), 4.5)).toEqual([]);
    const status = ["attention", "progress", "completed", "idle"].map((n) => `--tm-status-${n}`);
    expect(below(status, color(surface), 4.5)).toEqual([]);
  });

  test("selection keeps text readable", () => {
    expect(contrast(color("--tm-text"), color("--tm-select"))).toBeGreaterThanOrEqual(7);
  });

  test("buttons, chips and banners keep their text readable", () => {
    expect(contrast(color("--tm-on-accent"), color("--tm-accent"))).toBeGreaterThanOrEqual(4.5);
    expect(contrast(color("--tm-on-primary"), color("--tm-primary"))).toBeGreaterThanOrEqual(4.5);
    expect(contrast(color("--tm-on-primary"), color("--tm-primary-hover"))).toBeGreaterThanOrEqual(
      4.5,
    );
    expect(contrast(color("--tm-on-primary"), color("--tm-prod-fill"))).toBeGreaterThanOrEqual(4.5);
    expect(
      contrast(color("--tm-red"), solid("--tm-prod-soft", "--tm-rail")),
    ).toBeGreaterThanOrEqual(4.5);
    expect(contrast(color("--tm-text"), color("--tm-red-soft"))).toBeGreaterThanOrEqual(7);
    expect(contrast(color("--tm-text"), color("--tm-warn-bg"))).toBeGreaterThanOrEqual(7);
    expect(contrast(color("--tm-tooltip-fg"), color("--tm-tooltip-bg"))).toBeGreaterThanOrEqual(7);
    expect(contrast(color("--tm-diff-add-fg"), color("--tm-diff-add-bg"))).toBeGreaterThanOrEqual(
      4.5,
    );
    expect(contrast(color("--tm-diff-del-fg"), color("--tm-diff-del-bg"))).toBeGreaterThanOrEqual(
      4.5,
    );
  });

  test("the rendered primary button uses the pair that is tested", () => {
    // .btn-primary in styles.css is what the host editor's Save button paints with.
    const rest = rule(".btn-primary");
    const hover = rule(".btn-primary:hover:not(:disabled)");
    const text = color(rest.get("color") ?? "missing color");
    expect(rest.get("background")).toBe("--tm-primary");
    expect(hover.get("background")).toBe("--tm-primary-hover");
    for (const bg of [rest.get("background"), hover.get("background")]) {
      expect(contrast(text, color(bg ?? "missing"))).toBeGreaterThanOrEqual(4.5);
    }
  });

  test("syntax and file-type colors read on the pane", () => {
    const names = [...vars.keys()].filter((n) => /^--tm-(syn|fi)-/u.test(n));
    expect(names.length).toBeGreaterThan(20);
    expect(below(names, color("--tm-pane"), 3)).toEqual([]);
    const text = names.filter((n) => n.startsWith("--tm-syn-"));
    expect(below(text, color("--tm-pane"), 4.5)).toEqual([]);
  });

  test("terminal text and ANSI colors read on the terminal background", () => {
    const bg = color("--terminal-background");
    expect(contrast(color("--terminal-foreground"), bg)).toBeGreaterThanOrEqual(7);
    expect(contrast(color("--terminal-cursor"), bg)).toBeGreaterThanOrEqual(3);
    const ansi = ANSI.flatMap((name) => [`--terminal-${name}`, `--terminal-bright-${name}`]);
    expect(below(ansi, bg, 4.5)).toEqual([]);
    // Bright black is the "dim" color, for comments and suggestions: 3:1 like large text.
    expect(contrast(color("--terminal-bright-black"), bg)).toBeGreaterThanOrEqual(3);
    expect(
      contrast(color("--terminal-foreground"), color("--terminal-selection")),
    ).toBeGreaterThanOrEqual(4.5);
  });
});
