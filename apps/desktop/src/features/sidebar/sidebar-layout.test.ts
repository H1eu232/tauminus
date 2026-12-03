// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import {
  COLLAPSE_AT,
  DEFAULT_WIDTH,
  EXPAND_AT,
  MAX_WIDTH,
  MIN_WIDTH,
  RAIL_WIDTH,
  clampWidth,
  dragTo,
  keyTo,
  sanitize,
} from "./sidebar-layout.ts";

const at = (width: number) => ({ form: "tree", width }) as const;

describe("sidebar layout", () => {
  it("matches the bounds the backend clamps to", () => {
    expect([RAIL_WIDTH, MIN_WIDTH, MAX_WIDTH, DEFAULT_WIDTH]).toEqual([60, 184, 420, 256]);
    expect([COLLAPSE_AT, EXPAND_AT]).toEqual([120, 200]);
  });

  it("clamps a width into the tree's bounds and the window's room", () => {
    expect(clampWidth(0)).toBe(184);
    expect(clampWidth(-40)).toBe(184);
    expect(clampWidth(300.6)).toBe(301);
    expect(clampWidth(9000)).toBe(420);
    expect(clampWidth(Number.NaN)).toBe(256);
    expect(clampWidth(Number.POSITIVE_INFINITY)).toBe(256);
    expect(clampWidth(400, 280)).toBe(280);
    // A window with less room than the narrowest tree still gets the narrowest tree.
    expect(clampWidth(400, 100)).toBe(184);
    expect(clampWidth(Number.NaN, 200)).toBe(200);
  });

  it("keeps a saved layout with a known form and clamps its width, else drops it", () => {
    expect(sanitize({ form: "rail", width: 300 })).toEqual({ form: "rail", width: 300 });
    expect(sanitize({ form: "tree", width: 9000 })).toEqual({ form: "tree", width: 420 });
    expect(sanitize({ form: "tree", width: "wide" })).toEqual({ form: "tree", width: 256 });
    expect(sanitize({ form: "tree" })).toEqual({ form: "tree", width: 256 });
    expect(sanitize({ form: "hidden", width: 300 })).toBeUndefined();
    expect(sanitize(null)).toBeUndefined();
    expect(sanitize("tree")).toBeUndefined();
    expect(sanitize(undefined)).toBeUndefined();
  });

  it("drags the tree to the rail below 120 px and the rail to the tree above 200 px", () => {
    const tree = { form: "tree", width: 256 } as const;
    expect(dragTo(tree, 300)).toEqual({ form: "tree", width: 300 });
    expect(dragTo(tree, 150)).toEqual({ form: "tree", width: 184 });
    expect(dragTo(tree, 120)).toEqual({ form: "tree", width: 184 });
    expect(dragTo(tree, 119)).toEqual({ form: "rail", width: 256 });
    const rail = { form: "rail", width: 256 } as const;
    // Between the thresholds nothing switches, so the edge does not flicker.
    expect(dragTo(rail, 150)).toBe(rail);
    expect(dragTo(rail, 200)).toBe(rail);
    expect(dragTo(rail, 201)).toEqual({ form: "tree", width: 201 });
    expect(dragTo(tree, 900)).toEqual({ form: "tree", width: 420 });
    expect(dragTo(tree, 900, 300)).toEqual({ form: "tree", width: 300 });
    // A drag that passed through the narrowest tree keeps the width it started from.
    expect(dragTo({ form: "tree", width: 184 }, 100, 420, 320)).toEqual({
      form: "rail",
      width: 320,
    });
  });

  it("moves the edge by key", () => {
    expect(keyTo(at(256), "ArrowRight")).toEqual(at(272));
    expect(keyTo(at(256), "ArrowLeft")).toEqual(at(240));
    expect(keyTo(at(190), "ArrowLeft")).toEqual(at(184));
    expect(keyTo(at(184), "ArrowLeft")).toEqual({ form: "rail", width: 184 });
    expect(keyTo({ form: "rail", width: 184 }, "ArrowLeft")).toEqual({ form: "rail", width: 184 });
    expect(keyTo({ form: "rail", width: 300 }, "ArrowRight")).toEqual(at(300));
    expect(keyTo(at(416), "ArrowRight")).toEqual(at(420));
    expect(keyTo(at(300), "Home")).toEqual(at(184));
    expect(keyTo(at(300), "End")).toEqual(at(420));
    expect(keyTo(at(300), "End", 280)).toEqual(at(280));
    expect(keyTo(at(300), "Enter")).toBeUndefined();
  });
});
