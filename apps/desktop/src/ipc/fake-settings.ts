// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Settings in memory for tests and the `e2e` build. It follows the backend's
// rules: a host overrides only a setting with the host flag, a write in Host
// scope leaves the App value alone, a reset touches one group in one scope,
// and the old webview keys import once. Given a storage it keeps its state
// under `tauminus.e2e.settings`, so a page reload in a browser test finds
// the values again, as the backend's files would.

import type { LegacyEntryInput, LegacyReportView, SettingView } from "./bindings.ts";
import { SessionCommandError } from "./sessions.ts";
import { LEGACY_KEYS, type SettingValue, type SettingsClient, toSpec } from "./settings.ts";

type Kind = SettingView["kind"];

/** What the fake needs to know about a setting. */
export interface FakeDefinition {
  readonly id: string;
  readonly group: string;
  readonly kind: Kind;
  readonly default: SettingValue;
  readonly apply: SettingView["apply"];
  readonly host: boolean;
  readonly device: boolean;
}

const MAX_SAFE = Number.MAX_SAFE_INTEGER;

/** The settings of the backend's registry. */
export const BUILTIN_DEFINITIONS: readonly FakeDefinition[] = [
  {
    id: "appearance.theme",
    group: "appearance",
    kind: { type: "choice", options: ["system", "light", "dark"] },
    default: "system",
    apply: "now",
    host: false,
    device: false,
  },
  {
    id: "appearance.uiFont",
    group: "appearance",
    kind: {
      type: "choice",
      options: ["Geist", "IBM Plex Sans", "Segoe UI", "system-ui", "Atkinson Hyperlegible"],
    },
    default: "Geist",
    apply: "now",
    host: false,
    device: true,
  },
  {
    id: "appearance.uiSize",
    group: "appearance",
    kind: { type: "choice", options: ["small", "default", "large"] },
    default: "default",
    apply: "now",
    host: false,
    device: false,
  },
  {
    id: "appearance.density",
    group: "appearance",
    kind: { type: "choice", options: ["compact", "default", "comfortable"] },
    default: "default",
    apply: "now",
    host: false,
    device: false,
  },
  {
    id: "appearance.motion",
    group: "appearance",
    kind: { type: "choice", options: ["system", "reduce", "full"] },
    default: "system",
    apply: "now",
    host: false,
    device: false,
  },
  {
    id: "appearance.avatars",
    group: "appearance",
    kind: { type: "bool" },
    default: true,
    apply: "now",
    host: false,
    device: false,
  },
  {
    id: "workspace.onLaunch",
    group: "workspace",
    kind: { type: "choice", options: ["restore", "terminal"] },
    default: "restore",
    apply: "restart",
    host: false,
    device: true,
  },
  {
    id: "workspace.railLabels",
    group: "workspace",
    kind: { type: "bool" },
    default: true,
    apply: "now",
    host: false,
    device: false,
  },
  {
    id: "workspace.agentsRegion",
    group: "workspace",
    kind: { type: "bool" },
    default: true,
    apply: "now",
    host: false,
    device: false,
  },
  {
    id: "workspace.closeButton",
    group: "workspace",
    kind: { type: "choice", options: ["quit", "tray"] },
    default: "quit",
    apply: "now",
    host: false,
    device: true,
  },
  {
    id: "workspace.minimizeButton",
    group: "workspace",
    kind: { type: "choice", options: ["taskbar", "tray"] },
    default: "taskbar",
    apply: "now",
    host: false,
    device: true,
  },
  {
    id: "input.keymap",
    group: "input",
    kind: { type: "text", max: 16384 },
    default: "{}",
    apply: "now",
    host: false,
    device: true,
  },
  {
    id: "files.concurrent",
    group: "files",
    kind: { type: "int", min: 1, max: 8 },
    default: 3,
    apply: "now",
    host: false,
    device: true,
  },
  {
    id: "files.historyKeep",
    group: "files",
    kind: { type: "int", min: 0, max: 200 },
    default: 200,
    apply: "now",
    host: false,
    device: true,
  },
  {
    id: "layout.sidebarOpen",
    group: "layout",
    kind: { type: "bool" },
    default: true,
    apply: "now",
    host: false,
    device: true,
  },
  {
    id: "start.hintShown",
    group: "start",
    kind: { type: "bool" },
    default: false,
    apply: "now",
    host: false,
    device: true,
  },
  {
    id: "updates.auto",
    group: "updates",
    kind: { type: "bool" },
    default: true,
    apply: "restart",
    host: false,
    device: true,
  },
  {
    id: "updates.lastCheck",
    group: "updates",
    kind: { type: "int", min: 0, max: MAX_SAFE },
    default: 0,
    apply: "now",
    host: false,
    device: true,
  },
  {
    id: "vault.idleMinutes",
    group: "vault",
    kind: { type: "int", min: 1, max: 1440 },
    default: 15,
    apply: "now",
    host: false,
    device: true,
  },
];

const STORAGE_KEY = "tauminus.e2e.settings";

interface State {
  app: Record<string, SettingValue>;
  /** Overrides by host, then setting id. */
  hosts: Record<string, Record<string, SettingValue>>;
  /** The text of each imported legacy key. */
  imported: Record<string, string>;
}

function fits(kind: Kind, value: SettingValue): boolean {
  if (kind.type === "bool") return typeof value === "boolean";
  if (kind.type === "int") {
    return (
      typeof value === "number" && Number.isInteger(value) && value >= kind.min && value <= kind.max
    );
  }
  if (typeof value !== "string") return false;
  if (kind.type === "choice") return kind.options.includes(value);
  return new TextEncoder().encode(value).length <= kind.max;
}

/** Reads a legacy key's text as the old code did; `undefined` when it does not fit. */
function parseLegacy(def: FakeDefinition, raw: string): SettingValue | undefined {
  let value: SettingValue;
  switch (def.kind.type) {
    case "bool":
      if (raw !== "1" && raw !== "0") return undefined;
      value = raw === "1";
      break;
    case "int":
      value = /^\s*\d+\s*$/u.test(raw) ? Number(raw) : Number.NaN;
      break;
    default:
      value = raw;
  }
  return fits(def.kind, value) ? value : undefined;
}

function load(storage: Storage | undefined): State {
  try {
    const raw = storage?.getItem(STORAGE_KEY);
    const saved: Partial<State> | null = raw ? JSON.parse(raw) : null;
    return { app: saved?.app ?? {}, hosts: saved?.hosts ?? {}, imported: saved?.imported ?? {} };
  } catch {
    // An unreadable copy starts empty; this is a test fake.
    return { app: {}, hosts: {}, imported: {} };
  }
}

/** A promise for the outcome of `work`, rejected when it throws. */
function run<T>(work: () => T): Promise<T> {
  try {
    return Promise.resolve(work());
  } catch (error) {
    return Promise.reject(error instanceof Error ? error : new Error(String(error)));
  }
}

export function fakeSettings(
  storage?: Storage,
  definitions: readonly FakeDefinition[] = BUILTIN_DEFINITIONS,
): SettingsClient {
  const state = load(storage);
  const byId = new Map(definitions.map((d) => [d.id, d]));
  const save = () => {
    try {
      storage?.setItem(STORAGE_KEY, JSON.stringify(state));
    } catch {
      // Not persisting is acceptable in a test fake.
    }
  };
  const definition = (id: string): FakeDefinition => {
    const def = byId.get(id);
    if (!def) throw new Error(`no setting ${id}`);
    return def;
  };
  const checked = (def: FakeDefinition, value: SettingValue) => {
    if (!fits(def.kind, value)) throw new Error(`${def.id} does not accept ${String(value)}`);
  };
  /** The App value of `def` as `list` shows it: the saved value, else the default. */
  const appValue = (def: FakeDefinition): SettingValue => {
    const app = state.app[def.id];
    return app !== undefined && fits(def.kind, app) ? app : def.default;
  };
  const view = (host: string | undefined): SettingView[] =>
    definitions.map((def) => {
      const own = def.host && host !== undefined ? state.hosts[host]?.[def.id] : undefined;
      const app = state.app[def.id];
      const [value, source] =
        own !== undefined
          ? ([own, "host"] as const)
          : app !== undefined
            ? ([app, def.device ? "device" : "app"] as const)
            : ([def.default, "default"] as const);
      return {
        id: def.id,
        group: def.group,
        kind: def.kind,
        apply: def.apply,
        host: def.host,
        device: def.device,
        default: toSpec(def.default),
        value: toSpec(value),
        source,
      };
    });
  return {
    list: (host) => run(() => view(host)),
    set: (id, value) =>
      run(() => {
        checked(definition(id), value);
        state.app[id] = value;
        save();
        return view(undefined);
      }),
    setIf: (id, expected, value) =>
      run(() => {
        const def = definition(id);
        if (value !== undefined) checked(def, value);
        // The comparison and the write run in one step, as under the backend's writer lock.
        if (appValue(def) !== expected) {
          throw new SessionCommandError({
            code: "stale",
            message: `${id} changed since it was read; nothing was saved`,
          });
        }
        if (value === undefined) delete state.app[id];
        else state.app[id] = value;
        save();
        return view(undefined);
      }),
    reset: (id) =>
      run(() => {
        definition(id);
        delete state.app[id];
        save();
        return view(undefined);
      }),
    override: (host, id, value) =>
      run(() => {
        const def = definition(id);
        if (!def.host) throw new Error(`${id} is not overridable per host`);
        checked(def, value);
        (state.hosts[host] ??= {})[id] = value;
        save();
        return view(host);
      }),
    clearOverride: (host, id) =>
      run(() => {
        if (!definition(id).host) throw new Error(`${id} is not overridable per host`);
        const record = state.hosts[host];
        if (record) {
          delete record[id];
          if (Object.keys(record).length === 0) delete state.hosts[host];
        }
        save();
        return view(host);
      }),
    resetGroup: (group, host) =>
      run(() => {
        const members = definitions.filter((d) => d.group === group);
        if (members.length === 0) throw new Error(`no group ${group}`);
        for (const def of members) {
          if (host === undefined) delete state.app[def.id];
          else if (def.host) delete state.hosts[host]?.[def.id];
        }
        if (
          host !== undefined &&
          state.hosts[host] &&
          Object.keys(state.hosts[host]).length === 0
        ) {
          delete state.hosts[host];
        }
        save();
        return view(host);
      }),
    // Every change here finishes before it answers, so nothing is ever pending.
    settled: () => run(() => ({ pending: false, settings: view(undefined) })),
    importLegacy: (entries: LegacyEntryInput[]): Promise<LegacyReportView> =>
      run(() => {
        const report: LegacyReportView = { delete: [], kept: [] };
        const seen = new Set<string>();
        if (entries.length > Object.keys(LEGACY_KEYS).length) {
          throw new Error("legacy entries is over its limit");
        }
        for (const { key, value } of entries) {
          // Only the legacy keys count; the others are ignored, not reported.
          if (!(key in LEGACY_KEYS) || seen.has(key)) continue;
          seen.add(key);
          const done = state.imported[key];
          if (done !== undefined) {
            if (done === value) report.delete.push(key);
            else {
              report.kept.push({
                key,
                why: "changed after it was imported; the saved value was left as it is",
              });
            }
            continue;
          }
          const id = LEGACY_KEYS[key];
          const def = id === undefined ? undefined : byId.get(id);
          const parsed = def ? parseLegacy(def, value) : undefined;
          if (!def || parsed === undefined) {
            report.kept.push({ key, why: `${key} holds a value this version cannot read` });
            continue;
          }
          const held = state.app[def.id];
          if (held !== undefined && held !== parsed) {
            report.kept.push({ key, why: `${def.id} already holds a different value` });
            continue;
          }
          state.app[def.id] = parsed;
          state.imported[key] = value;
          report.delete.push(key);
        }
        save();
        report.delete.sort();
        return report;
      }),
  };
}
