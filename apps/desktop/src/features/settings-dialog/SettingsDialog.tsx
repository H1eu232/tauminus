// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { Button, Dialog, Select, TextInput } from "@/design/index.ts";
import {
  type InstallClient,
  type PreflightClient,
  type SettingValue,
  type SettingView,
  type SettingsClient,
  settingFromSpec,
  settingToSpec,
} from "@/ipc/index.ts";

import {
  applyAppearance,
  fontInstalled,
  osPrefersReducedMotion,
  readAppearance,
} from "./appearance.ts";
import { changedCount } from "@/features/keymap/editing.ts";
import type { HostDependenciesClient } from "@/ipc/index.ts";
import type { QuitImpact } from "@/features/lifecycle/quit-impact.ts";
import { HostDependenciesSection } from "@/features/updates/HostDependenciesSection.tsx";
import { AppUpdateSection } from "@/features/updates/AppUpdateSection.tsx";
import type { UpdatesStore } from "@/features/updates/updates-store.ts";
import { ConnectionActions } from "./ConnectionActions.tsx";
import { AgentInventory } from "./AgentInventory.tsx";
import { EnvironmentPanel } from "./EnvironmentPanel.tsx";
import { CATALOG, catalogForTray, type Entry, GROUPS, type GroupId } from "./catalog.ts";
import { readKeymap } from "./readers.ts";
import { groupLabel, searchEntries, SUGGESTIONS } from "./search.ts";
import { SettingRow } from "./SettingRow.tsx";
import { type ShortcutsSetup, ShortcutsPage } from "./ShortcutsPage.tsx";
import { isStale, runSettled } from "./write.ts";
import "./settings-dialog.css";

export interface HostChoice {
  id: string;
  name: string;
  /** Whether a shell check applies: SSH hosts only. */
  ssh?: boolean;
  online?: boolean;
  endpoint?: string;
}

export interface SettingsDialogProps {
  client: SettingsClient;
  /** The hosts the Scope picker offers. */
  hosts: readonly HostChoice[];
  /** Where to open: a group, and a host for Host scope. */
  group?: GroupId | undefined;
  host?: string | undefined;
  onClose: () => void;
  /** Called with the scope's list after a change reached the store. */
  onChange?: (views: readonly SettingView[], host: string | undefined) => void;
  /** The settings the dialog shows. */
  catalog?: readonly Entry[];
  /** Whether a font family renders on this device. */
  fontAvailable?: (family: string) => boolean;
  /** The element that carries the theme class and the appearance attributes. */
  root?: HTMLElement;
  /** What the Keyboard shortcuts group needs; without it the group is empty. */
  shortcuts?: ShortcutsSetup | undefined;
  /** Reads and changes the per-host inventory; without it the Terminal group has no shell choice. */
  preflight?: PreflightClient | undefined;
  /** Inventory and explicit checks for the selected host. */
  dependencies?: HostDependenciesClient | undefined;
  installs?: InstallClient | undefined;
  /** Open in Host tools, for the host in Host scope; without it the button says why it waits. */
  onOpenHostTools?: ((host: string) => void) | undefined;
  /** Tells the person what a saved choice did, as a toast. */
  notify?: ((text: string) => void) | undefined;
  /** Whether the OS provides a system tray. False on Linux without a tray host. */
  trayAvailable?: boolean;
  /** Two-step application updater shown in the Updates & dependencies group. */
  updates?: UpdatesStore | undefined;
  /** Live impact on this device and remote hosts when restarting into an update. */
  restartImpact?: QuitImpact | undefined;
  /** Starts refreshing live forwards and transfers while the restart impact list is visible. */
  onWatchRestartImpact?: (() => () => void) | undefined;
}

interface Pend {
  host: string | undefined;
  id: string;
  value: SettingValue;
}

/** The setting that holds the keyboard shortcuts. */
const KEYMAP = "input.keymap";
/** How often a keymap save reads, plans and writes again after another save landed first. */
const KEYMAP_ATTEMPTS = 3;

const pendKey = (host: string | undefined, id: string) => `${host ?? ""}\u0000${id}`;

/** The value of `id` in `list`, or `undefined`. */
function stored(list: readonly SettingView[], id: string): SettingValue | undefined {
  const view = list.find((v) => v.id === id);
  return view ? settingFromSpec(view.value) : undefined;
}

/** Runs `job` after every job queued before it on `chain`, whether those worked or not. */
function queued<T>(chain: { current: Promise<unknown> }, job: () => Promise<T>): Promise<T> {
  const next = chain.current.then(job, job);
  chain.current = next.catch(() => undefined);
  return next;
}

/** The list with the unconfirmed instant edits laid over it, so a late answer never undoes one. */
function lay(
  edits: ReadonlyMap<string, { value: SettingValue }>,
  list: SettingView[],
  host: string | undefined,
): SettingView[] {
  return list.map((v) => {
    const edit = edits.get(pendKey(host, v.id));
    return edit ? shown(v, edit.value, host) : v;
  });
}

/** Whether a reset of group `g` left the scope as asked: defaults in App, no override in a host. */
function resetApplied(list: readonly SettingView[], g: string, host: string | undefined): boolean {
  return list
    .filter((v) => v.group === g && (host === undefined || v.host))
    .every((v) => (host === undefined ? v.source === "default" : v.source !== "host"));
}

/** `view` showing `value` as an edit of its scope would leave it. */
function shown(view: SettingView, value: SettingValue, host: string | undefined): SettingView {
  const source: SettingView["source"] =
    host !== undefined ? "host" : view.device ? "device" : "app";
  return Object.assign({}, view, { value: settingToSpec(value), source });
}

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/**
 * The one Settings dialog (spec 22). A Scope picker (App, or one host), a
 * search over every setting, the twelve groups in a fixed order, and a footer
 * that collects the changes that need Apply. A setting that takes effect now
 * is written when it changes; every other one waits in the footer.
 */
export function SettingsDialog({
  client,
  hosts,
  group: initialGroup,
  host: initialHost,
  onClose,
  onChange,
  catalog: baseCatalog = CATALOG,
  fontAvailable = fontInstalled,
  root,
  shortcuts,
  preflight,
  installs,
  dependencies,
  onOpenHostTools,
  notify,
  trayAvailable = true,
  updates,
  restartImpact,
  onWatchRestartImpact,
}: SettingsDialogProps) {
  const catalog = useMemo(
    () => catalogForTray(baseCatalog, trayAvailable),
    [baseCatalog, trayAvailable],
  );
  const [group, setGroup] = useState<GroupId>(initialGroup ?? "appearance");
  const [hostId, setHostId] = useState<string | undefined>(initialHost);
  const [query, setQuery] = useState("");
  const [loaded, setLoaded] = useState<{ host: string | undefined; list: SettingView[] }>();
  const [failed, setFailed] = useState<{ host: string | undefined; why: string }>();
  const [pending, setPending] = useState<Record<string, Pend>>({});
  const [errors, setErrors] = useState<Record<string, string>>({});
  const [status, setStatus] = useState("");
  const [askingFor, setAskingFor] = useState<string>();
  const [applying, setApplying] = useState(false);
  /** The dialog's one way out: asks about unsaved changes before it leaves for another surface. */
  const leave = useRef<((then: () => void) => void) | null>(null);
  // The list on screen is the one read for the scope on screen; a late answer for another scope is ignored.
  const views = loaded && loaded.host === hostId ? loaded.list : undefined;
  const loadError = failed && failed.host === hostId ? failed.why : undefined;
  const askKey = `${hostId ?? ""}\u0000${group}`;
  const asking = askingFor === askKey;
  const setAsking = (on: boolean) => setAskingFor(on ? askKey : undefined);

  // Opening Settings again while it is open moves to the group and host asked for.
  const [seen, setSeen] = useState({ group: initialGroup, host: initialHost });
  if (seen.group !== initialGroup || seen.host !== initialHost) {
    setSeen({ group: initialGroup, host: initialHost });
    if (initialGroup) {
      setGroup(initialGroup);
      setQuery("");
    }
    if (initialHost) setHostId(initialHost);
  }

  // A host that is not saved (any more) cannot be a scope: fall back to App and say so.
  const [gone, setGone] = useState<string>();
  if (hostId !== undefined && !hosts.some((h) => h.id === hostId)) {
    setGone(hostId);
    setHostId(undefined);
    setPending((p) => Object.fromEntries(Object.entries(p).filter(([, v]) => v.host !== hostId)));
  }

  // What handlers need to read without waiting for a render: the list on
  // screen, the instant edits not yet confirmed, the write queue and the
  // number of the newest read.
  const live = useRef<{ host: string | undefined; list: SettingView[] } | undefined>(undefined);
  const inflight = useRef(new Map<string, { value: SettingValue; host: string | undefined }>());
  const chain = useRef<Promise<unknown>>(Promise.resolve());
  const newest = useRef<object | undefined>(undefined);
  /** Per scope, how many answers from the store were taken in. A read that started before one is stale. */
  const revisions = useRef(new Map<string, number>());
  /** The drafts an Apply is writing right now, by key: the value each will leave in the store. */
  const saving = useRef(new Map<string, SettingValue>());
  const [attempt, setAttempt] = useState(0);

  const setList = (next: { host: string | undefined; list: SettingView[] }) => {
    live.current = next;
    setLoaded(next);
  };

  const withInflight = (list: SettingView[], forHost: string | undefined) =>
    lay(inflight.current, list, forHost);

  const showAppearance = useCallback(
    (list: readonly SettingView[]) =>
      applyAppearance(
        root ?? document.documentElement,
        readAppearance(list),
        osPrefersReducedMotion(),
      ),
    [root],
  );

  /** Takes a list the store answered with. A scope that is not on screen only reports it. */
  const accept = (list: SettingView[], forHost: string | undefined) => {
    const scopeKey = forHost ?? "";
    revisions.current.set(scopeKey, (revisions.current.get(scopeKey) ?? 0) + 1);
    if (live.current?.host === forHost) {
      const next = withInflight(list, forHost);
      setList({ host: forHost, list: next });
      if (forHost === undefined) showAppearance(next);
    }
    onChange?.(list, forHost);
  };

  /** Runs `job` after every job queued before it, whether those worked or not. */
  const enqueue = <T,>(job: () => Promise<T>): Promise<T> => queued(chain, job);

  /** One write or reset through the queue, settled when the store answers Busy, then taken in. */
  const send = (forHost: string | undefined, op: () => Promise<SettingView[]>) =>
    enqueue(async () => {
      const list = await runSettled(client, forHost, op);
      accept(list, forHost);
      return list;
    });

  // A read of a scope, again after Try again. Only the newest read counts, so
  // a late answer, a retry left behind or a read of the scope the person left
  // is dropped.
  useEffect(() => {
    const mine = { host: hostId, attempt };
    newest.current = mine;
    const show = (list: SettingView[]) => {
      setFailed(undefined);
      const next = lay(inflight.current, list, hostId);
      live.current = { host: hostId, list: next };
      setLoaded({ host: hostId, list: next });
    };
    const startedAt = revisions.current.get(hostId ?? "") ?? 0;
    client.list(hostId).then(
      (list) => {
        if (newest.current !== mine) return;
        if ((revisions.current.get(hostId ?? "") ?? 0) === startedAt) {
          show(list);
          return;
        }
        // A write was taken in since this read began, so the list may be older than the store.
        // Read again behind the writes still queued, which cannot overlap it.
        queued(chain, () => client.list(hostId)).then(
          (fresh) => {
            if (newest.current === mine) show(fresh);
          },
          (error: unknown) => {
            if (newest.current === mine) setFailed({ host: hostId, why: message(error) });
          },
        );
      },
      (error: unknown) => {
        if (newest.current === mine) setFailed({ host: hostId, why: message(error) });
      },
    );
    return () => {
      newest.current = undefined;
    };
  }, [client, hostId, attempt, inflight, live, newest, revisions, chain]);

  const host = hostId === undefined ? undefined : hosts.find((h) => h.id === hostId);
  const hostScope = host && hostId !== undefined ? { id: hostId, name: host.name } : undefined;
  const byId = useMemo(() => new Map((views ?? []).map((v) => [v.id, v])), [views]);

  /** Whether the entry can take a value in this scope. */
  const scopable = (entry: Entry): boolean => {
    if (hostId === undefined) return true;
    return byId.get(entry.id)?.host === true;
  };

  const fail = (key: string, error: unknown) =>
    setErrors((e) => ({ ...e, [key]: `Not saved. ${message(error)}` }));
  const clearError = (key: string) =>
    setErrors((e) => {
      const { [key]: _gone, ...rest } = e;
      return rest;
    });
  const dropPending = (key: string) =>
    setPending((p) => {
      const { [key]: _gone, ...rest } = p;
      return rest;
    });

  const write = (id: string, value: SettingValue, forHost: string | undefined) =>
    forHost === undefined ? client.set(id, value) : client.override(forHost, id, value);

  const change = (entry: Entry, value: SettingValue) => {
    const view = byId.get(entry.id);
    if (!view) return;
    const key = pendKey(hostId, entry.id);
    clearError(key);
    setStatus("");
    if (view.apply !== "now") {
      // Compared with what the store will hold: while an Apply writes a value, going back
      // to the old one is a new change, not a return to nothing.
      const baseline = saving.current.has(key)
        ? saving.current.get(key)
        : settingFromSpec(view.value);
      if (value === baseline) dropPending(key);
      else setPending((p) => ({ ...p, [key]: { host: hostId, id: entry.id, value } }));
      return;
    }
    // Instant: preview at once. The write waits its turn; when it fails only
    // this setting goes back, never the others changed meanwhile.
    const forHost = hostId;
    const edit = { value, host: forHost };
    inflight.current.set(key, edit);
    const cur = live.current;
    if (cur && cur.host === forHost) {
      const next = withInflight(cur.list, forHost);
      setList({ host: forHost, list: next });
      if (forHost === undefined) showAppearance(next);
    }
    const settle = () => {
      if (inflight.current.get(key) === edit) inflight.current.delete(key);
    };
    send(forHost, () => write(entry.id, value, forHost)).then(
      (list) => {
        settle();
        if (stored(list, entry.id) === value) return;
        // Busy, and the store did not take it in the end.
        const back = withInflight(list, forHost);
        if (live.current?.host === forHost) setList({ host: forHost, list: back });
        if (forHost === undefined) showAppearance(back);
        fail(key, new Error("the store was busy and did not take the change"));
      },
      (error: unknown) => {
        settle();
        fail(key, error);
        // Ask what the store holds for this scope; fall back to the value before the edit.
        enqueue(() => client.list(forHost)).then(
          (list) => accept(list, forHost),
          () => {
            const here = live.current;
            if (!here || here.host !== forHost) return;
            const back = withInflight(
              here.list.map((v) => (v.id === view.id ? view : v)),
              forHost,
            );
            setList({ host: forHost, list: back });
            if (forHost === undefined) showAppearance(back);
          },
        );
      },
    );
  };

  const override = (entry: Entry) => {
    const view = byId.get(entry.id);
    if (!view || hostId === undefined) return;
    const key = pendKey(hostId, entry.id);
    clearError(key);
    const forHost = hostId;
    send(forHost, () => client.override(forHost, entry.id, settingFromSpec(view.value))).then(
      (list) => {
        if (list.find((v) => v.id === entry.id)?.source !== "host") {
          fail(key, new Error("the store was busy and did not take the change"));
        }
      },
      (error: unknown) => fail(key, error),
    );
  };

  const clearHostOverride = (entry: Entry) => {
    if (hostId === undefined) return;
    const key = pendKey(hostId, entry.id);
    clearError(key);
    dropPending(key);
    const forHost = hostId;
    send(forHost, () => client.clearOverride(forHost, entry.id)).then(
      (list) => {
        if (list.find((v) => v.id === entry.id)?.source === "host") {
          fail(key, new Error("the store was busy and did not take the change"));
        }
      },
      (error: unknown) => fail(key, error),
    );
  };

  const entriesOf = (g: GroupId) => catalog.filter((e) => e.group === g);
  const keymapText = views && hostId === undefined ? readKeymap(views) : undefined;
  /** Changed shortcuts count in App scope only: they have no host overrides. */
  const changedIn = (g: GroupId): number =>
    g === "shortcuts" ? shortcutsChanged() : catalogChanged(g);
  const shortcutsChanged = () =>
    shortcuts && views && hostId === undefined ? changedCount(keymapText, shortcuts.platform) : 0;
  const catalogChanged = (g: GroupId): number =>
    entriesOf(g).filter((e) => {
      const v = byId.get(e.id);
      return (
        v !== undefined && (hostId === undefined ? v.source !== "default" : v.source === "host")
      );
    }).length;

  const pendingList = Object.values(pending);
  const dirty = pendingList.length > 0;
  const needs = [
    ...new Set(
      pendingList.flatMap((p) => {
        const e = catalog.find((c) => c.id === p.id);
        const view = e && p.host === hostId ? byId.get(e.id) : undefined;
        if (!view) return [];
        if (view.apply === "restart") return ["Applies after restarting Tauminus"];
        if (view.apply === "reconnect") return ["Applies after reconnecting"];
        if (view.apply === "newSessions") return ["Applies in new sessions"];
        return [];
      }),
    ),
  ];

  const applyAll = async () => {
    setApplying(true);
    setStatus("");
    // The batch is the drafts as they are now. A draft staged while it runs is
    // not part of it and stays; so does one whose save failed.
    const batch = Object.entries(pending);
    for (const [key, p] of batch) saving.current.set(key, p.value);
    const notes = new Set<string>();
    const results = await Promise.all(
      batch.map(async ([key, p]) => {
        try {
          const list = await send(p.host, () => write(p.id, p.value, p.host));
          if (stored(list, p.id) !== p.value) {
            throw new Error("the store was busy and did not take the change");
          }
          const view = list.find((v) => v.id === p.id);
          if (view?.apply === "restart") notes.add("restart Tauminus");
          if (view?.apply === "reconnect") notes.add("reconnect");
          if (view?.apply === "newSessions") notes.add("open a new session");
          return { key, p, ok: true };
        } catch (error) {
          fail(key, error);
          return { key, p, ok: false };
        }
      }),
    );
    for (const [key] of batch) saving.current.delete(key);
    const saved = results.filter((r) => r.ok);
    setPending((now) => {
      const next = { ...now };
      for (const { key, p } of saved) {
        // Only the draft object the batch consumed: a newer one, even with the same value, stays.
        if (next[key] === p) delete next[key];
      }
      return next;
    });
    setApplying(false);
    const left = results.length - saved.length;
    const after = notes.size > 0 ? ` Takes effect after you ${[...notes].join(" and ")}.` : "";
    setStatus(
      left > 0
        ? `Applied ${saved.length} of ${results.length} settings. ${left} could not be saved.`
        : `Applied ${saved.length} ${saved.length === 1 ? "setting" : "settings"}.${after}`,
    );
  };

  /**
   * Saves the keyboard shortcuts through the write queue. `next` gets the
   * text the store holds when the write runs, and the write is a
   * compare-and-set on that text, so a change saved meanwhile by any writer
   * is kept: when one lands between the read and the write, `next` runs again
   * on the new text, up to `KEYMAP_ATTEMPTS` times. Rejects when the store did
   * not take it, or when `next` throws on the new text.
   */
  const updateKeymap = async (next: (text: string | undefined) => string | undefined) => {
    let wrote: string | undefined;
    const save = async (left: number): Promise<SettingView[]> => {
      const now = await client.list();
      const read = now.find((v) => v.id === KEYMAP);
      if (!read) throw new Error("the store has no keyboard shortcuts setting");
      wrote = next(readKeymap(now));
      try {
        return await client.setIf(KEYMAP, settingFromSpec(read.value), wrote);
      } catch (error) {
        if (!isStale(error)) throw error;
        if (left <= 1) {
          throw new Error("The shortcuts kept changing while this was saved. Try again.", {
            cause: error,
          });
        }
        return save(left - 1);
      }
    };
    const list = await send(undefined, () => save(KEYMAP_ATTEMPTS));
    const view = list.find((v) => v.id === KEYMAP);
    const took = wrote === undefined ? view?.source === "default" : stored(list, KEYMAP) === wrote;
    if (!took) throw new Error("the store was busy and did not take the change");
  };

  const resetGroup = (g: GroupId) => {
    const forHost = hostId;
    setAsking(false);
    // The drafts this reset is meant to clear are the ones there when it was asked for.
    const meant = Object.entries(pending).filter(
      ([, v]) => v.host === forHost && catalog.some((e) => e.id === v.id && e.group === g),
    );
    send(forHost, () => client.resetGroup(g, forHost)).then(
      (list) => {
        if (!resetApplied(list, g, forHost)) {
          // The store answered Busy and did not take it: report what it holds, keep the drafts.
          setStatus(`Could not reset ${groupLabel(g)}. The store was busy and did not apply it.`);
          return;
        }
        setPending((now) => {
          const next = { ...now };
          // Only the draft that existed at the click; one made or re-made since stays.
          for (const [key, v] of meant) if (next[key] === v) delete next[key];
          return next;
        });
        setStatus(
          forHost === undefined
            ? `${groupLabel(g)} reset to defaults. Host overrides kept.`
            : `${groupLabel(g)} on ${host?.name ?? "this host"} uses the App values again.`,
        );
      },
      (error: unknown) => setStatus(`Could not reset ${groupLabel(g)}. ${message(error)}`),
    );
  };

  const searching = query.trim() !== "";
  const matches = useMemo(() => searchEntries(catalog, query), [catalog, query]);
  const shownMatches = matches.filter(scopable);
  const hiddenMatches = matches.length - shownMatches.length;

  const row = (entry: Entry) => {
    const key = pendKey(hostId, entry.id);
    return (
      <SettingRow
        key={entry.id}
        entry={entry}
        view={byId.get(entry.id)}
        host={hostScope}
        pending={pending[key]?.value}
        error={errors[key]}
        fontAvailable={fontAvailable}
        onChange={(v) => change(entry, v)}
        onOverride={() => override(entry)}
        onUseApp={() => clearHostOverride(entry)}
      />
    );
  };

  const goto = (g: GroupId) => {
    setGroup(g);
    setQuery("");
  };

  const switchToApp = (
    <Button size="sm" onClick={() => setHostId(undefined)}>
      Switch to App
    </Button>
  );

  const page = () => {
    if (loadError) {
      return (
        <div className="tm-set-note" role="alert">
          <p>Could not read the settings. {loadError}</p>
          <Button
            size="sm"
            onClick={() => {
              setFailed(undefined);
              setAttempt((n) => n + 1);
            }}
          >
            Try again
          </Button>
        </div>
      );
    }
    if (!views) return <output className="tm-set-note">Loading settings</output>;
    if (!searching && group === "shortcuts" && shortcuts) {
      if (hostId !== undefined) {
        return (
          <div className="tm-set-page">
            <div className="tm-set-head">
              <div>
                <h2>{groupLabel(group)}</h2>
              </div>
            </div>
            <div className="tm-set-note">
              <p>Keyboard shortcuts are app-wide. Switch to App scope to change them.</p>
              {switchToApp}
            </div>
          </div>
        );
      }
      return (
        <ShortcutsPage
          platform={shortcuts.platform}
          labelOf={shortcuts.labelOf}
          text={keymapText}
          update={updateKeymap}
        />
      );
    }
    if (searching) {
      if (matches.length === 0) {
        return (
          <p className="tm-set-empty">
            No setting matches “{query.trim()}”. Try {SUGGESTIONS.map((s) => `“${s}”`).join(", ")}.
          </p>
        );
      }
      const groups = [...new Set(shownMatches.map((e) => e.group))];
      return (
        <div className="tm-set-results">
          {groups.map((g) => (
            <section key={g} aria-label={groupLabel(g)}>
              <h3 className="tm-set-gh">
                <button type="button" className="tm-set-link" onClick={() => goto(g)}>
                  {groupLabel(g)}
                </button>
              </h3>
              <div className="tm-set-rows">
                {shownMatches.filter((e) => e.group === g).map(row)}
              </div>
            </section>
          ))}
          {hiddenMatches > 0 ? (
            <div className="tm-set-note">
              <p>
                {hiddenMatches} {hiddenMatches === 1 ? "match is" : "matches are"} app-wide and
                hidden in Host scope.
              </p>
              {switchToApp}
            </div>
          ) : null}
        </div>
      );
    }
    const meta = GROUPS.find((g) => g.id === group);
    const all = entriesOf(group);
    const listed = all.filter(scopable);
    const n = changedIn(group);
    const what =
      hostId === undefined
        ? `Reset ${groupLabel(group)} to defaults`
        : `Remove ${n} ${host?.name ?? "host"} ${n === 1 ? "override" : "overrides"} in ${groupLabel(group)}`;
    return (
      <div className="tm-set-page">
        <div className="tm-set-head">
          <div>
            <h2>{groupLabel(group)}</h2>
            <p>
              {hostScope
                ? `Host scope for ${hostScope.name}. Rows marked Inherited use the App value.`
                : "App scope. Hosts inherit these values unless they override them."}
            </p>
          </div>
          {all.length > 0 && listed.length > 0 ? (
            asking ? (
              <fieldset className="tm-set-confirm" aria-label="Confirm reset">
                <span>{what}?</span>
                <Button size="sm" data-autofocus onClick={() => setAsking(false)}>
                  Cancel
                </Button>
                <Button size="sm" variant="danger" onClick={() => resetGroup(group)}>
                  Reset
                </Button>
              </fieldset>
            ) : (
              <Button
                size="sm"
                disabled={n === 0}
                {...(n === 0 ? { reason: "Nothing changed in this group" } : {})}
                onClick={() => setAsking(true)}
              >
                {hostId === undefined ? "Reset group" : "Reset overrides"}
              </Button>
            )
          ) : null}
        </div>
        {group === "agents" && (
          <>
            <p className="tm-set-note">Tauminus starts an agent only from New tab.</p>
            {preflight && (
              <AgentInventory
                key={hostId ?? "local"}
                client={preflight}
                host={hostId ?? null}
                online={host?.ssh !== false && host?.online !== false}
              />
            )}
          </>
        )}
        {group === "terminal" && preflight ? (
          hostScope && host?.ssh === false ? (
            <p className="tm-set-note">
              Shell checks cover This computer and SSH hosts. {hostScope.name} is not an SSH host.
            </p>
          ) : (
            <EnvironmentPanel
              client={preflight}
              installs={installs}
              host={hostScope ? hostScope.id : null}
              label={hostScope ? hostScope.name : "This computer"}
              notify={notify}
            />
          )
        ) : null}
        {group === "updates" && updates ? (
          <AppUpdateSection
            store={updates}
            impact={restartImpact}
            onWatchImpact={onWatchRestartImpact}
            notify={notify}
          />
        ) : null}
        {group === "updates" && dependencies ? (
          <HostDependenciesSection
            key={hostId ?? ""}
            client={dependencies}
            installs={installs}
            hosts={hosts}
            scope={hostId}
          />
        ) : null}
        {all.length === 0 &&
        group !== "agents" &&
        !(group === "terminal" && preflight) &&
        !(group === "updates" && (updates || dependencies)) ? (
          <p className="tm-set-note">
            {meta?.fills
              ? `${groupLabel(group)} settings arrive with milestone ${meta.fills}.`
              : "Nothing to set here yet."}
          </p>
        ) : all.length === 0 ? null : listed.length === 0 ? (
          <div className="tm-set-note">
            <p>{groupLabel(group)} settings are app-wide. Switch to App scope to change them.</p>
            {switchToApp}
          </div>
        ) : (
          <div className="tm-set-rows">{listed.map(row)}</div>
        )}
        {group === "connections" ? (
          hostScope ? (
            <ConnectionActions
              host={hostScope.id}
              label={hostScope.name}
              preflight={preflight}
              checkReason={
                host?.ssh === false
                  ? `${hostScope.name} is not an SSH host, so there is nothing to check.`
                  : undefined
              }
              onOpenHostTools={
                onOpenHostTools ? (id) => leave.current?.(() => onOpenHostTools(id)) : undefined
              }
            />
          ) : (
            <p className="tm-set-note">
              Choose a host in Scope to override these for one host, run its preflight again or open
              it in Host tools.
            </p>
          )
        ) : null}
      </div>
    );
  };

  return (
    <Dialog
      size="lg"
      title="Settings"
      className="tm-settings"
      dirty={dirty}
      leaveRef={leave}
      onClose={onClose}
      footer={
        dirty || status ? (
          <>
            <output className="tm-set-foot">
              {status ? <span className="tm-set-status">{status}</span> : null}
              {dirty ? (
                <span>
                  {`${pendingList.length} ${pendingList.length === 1 ? "change" : "changes"} not applied${needs.length > 0 ? `. ${needs.join(", ")}` : ""}`}
                </span>
              ) : null}
            </output>
            {dirty ? (
              <>
                <Button
                  disabled={applying}
                  onClick={() => {
                    // The messages belong to the drafts; they go with them.
                    setErrors((e) => {
                      const rest = { ...e };
                      for (const key of Object.keys(pending)) delete rest[key];
                      return rest;
                    });
                    setStatus("");
                    setPending({});
                  }}
                >
                  Discard
                </Button>
                <Button variant="primary" busy={applying} onClick={() => void applyAll()}>
                  Apply
                </Button>
              </>
            ) : null}
          </>
        ) : undefined
      }
    >
      <div className="tm-set">
        <div className="tm-set-top">
          <div className="tm-set-scope">
            <span>Scope</span>
            <Select
              aria-label="Settings scope"
              value={hostId ?? ""}
              onChange={(v) => {
                setGone(undefined);
                setHostId(v === "" ? undefined : v);
              }}
              options={[
                { value: "", label: "App: this computer and synced devices" },
                ...hosts.map((h) => ({ value: h.id, label: `Host: ${h.name}` })),
              ]}
            />
          </div>
          <TextInput
            type="search"
            className="tm-set-search"
            aria-label="Search all settings"
            placeholder="Search settings"
            data-autofocus
            value={query}
            onChange={(e) => setQuery(e.currentTarget.value)}
          />
        </div>
        <nav className="tm-set-nav" aria-label="Settings groups">
          {GROUPS.map((g) => {
            const n = views ? changedIn(g.id) : 0;
            const here = !searching && group === g.id;
            return (
              <button
                key={g.id}
                type="button"
                aria-current={here ? "page" : undefined}
                data-on={here || undefined}
                onClick={() => goto(g.id)}
              >
                <span className="tm-set-trunc">{g.label}</span>
                {n > 0 ? (
                  <span
                    className="tm-set-count"
                    aria-label={`${n} ${hostId === undefined ? "changed" : n === 1 ? "override" : "overrides"}`}
                  >
                    {n}
                  </span>
                ) : null}
              </button>
            );
          })}
        </nav>
        <div className="tm-set-main">
          {searching && views ? (
            <output className="tm-sr">
              {shownMatches.length}{" "}
              {shownMatches.length === 1 ? "setting matches" : "settings match"}
            </output>
          ) : null}
          {gone ? (
            <output className="tm-set-note">
              The host you asked for is no longer saved. Showing App settings.
            </output>
          ) : null}
          {page()}
        </div>
      </div>
    </Dialog>
  );
}
