// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useCallback, useEffect, useId, useRef, useState, useSyncExternalStore } from "react";

import type { AppShell } from "@/app/shell.ts";
import { TunnelsPage } from "@/features/forwards/TunnelsPage.tsx";
import { PromptDialog } from "@/features/ssh/PromptDialog.tsx";
import type { AnswerSpec, HostLinkClient, LinkView, PromptKind } from "@/ipc/index.ts";
import { Dialog } from "@/design/Dialog.tsx";
import type { InventoryView, PreflightClient } from "@/ipc/preflight.ts";

import { AddHostDialog } from "./AddHostDialog.tsx";
import { useEditorRun } from "./editor-run.ts";
import { GroupForm, HostForm } from "./HostEditForm.tsx";
import { inheritedConnection } from "./host-edit.ts";
import { hostAxes, observedAt } from "./host-axes.ts";
import { connectionOf, knownText, runtimeFix } from "./host-status.ts";
import { isProd } from "./hosts-store.ts";
import { rescanReason } from "./inventory-store.ts";

import "./host-tools.css";

const compactQuery = "(width < 640px), (height < 560px)";
const isCompact = () => window.matchMedia(compactQuery).matches;
function subscribeCompact(update: () => void) {
  const media = window.matchMedia(compactQuery);
  media.addEventListener("change", update);
  return () => media.removeEventListener("change", update);
}

const noSubscribe = () => () => {};

/** The runtime axis's fix of a saved SSH host's link, if its runtime has one. */
const runtimeFixOf = (link: LinkView | undefined) =>
  link?.kind === "status" ? runtimeFix(link.runtime) : undefined;

function HostEnvironment({
  client,
  host,
}: {
  client: PreflightClient | undefined;
  host: string | null;
}) {
  const [inventory, setInventory] = useState<InventoryView>();
  const [failure, setFailure] = useState<string>();
  useEffect(() => {
    let current = true;
    void client?.get(host).then(
      (view) => {
        if (current) setInventory(view);
      },
      (error: unknown) => {
        if (current) setFailure(error instanceof Error ? error.message : String(error));
      },
    );
    return () => {
      current = false;
    };
  }, [client, host]);
  // Only tells today's times from older ones; the dialog's mount time is enough.
  const [nowMs] = useState(Date.now);
  return (
    <dl>
      {(["shells", "runtimes"] as const).map((group) => (
        <div key={group}>
          <dt>{group === "shells" ? "Shells" : "Runtimes"}</dt>
          <dd>
            {probeText(
              inventory?.probes.find((item) => item.group === group),
              failure,
              nowMs,
            )}
          </dd>
        </div>
      ))}
    </dl>
  );
}

/**
 * A probe's facts with the time they were read. A failed check keeps the facts
 * of the check before, so those say when they were seen and that the newest
 * check failed.
 */
function probeText(
  probe: InventoryView["probes"][number] | undefined,
  failure: string | undefined,
  nowMs: number,
): string {
  if (!probe) return failure ?? "Not checked";
  const facts = probe.data.map((fact) => fact.version || fact.name).join(", ");
  const failed = probe.status === "failed";
  if (facts) {
    const seen =
      probe.observedMs === null ? "" : `, seen at ${observedAt(probe.observedMs, nowMs)}`;
    const note = failed ? `. Latest check failed: ${probe.reason ?? "no reason given"}` : "";
    return `${facts}${seen}${note}`;
  }
  if (failed) return probe.reason ?? "Check failed";
  if (probe.status === "found" || probe.status === "notFound")
    return probe.checkedMs === null
      ? "None found"
      : `None found, checked at ${observedAt(probe.checkedMs, nowMs)}`;
  return probe.reason ?? "Not checked";
}

function ReconnectHost({
  client,
  host,
  disabled,
  report,
}: {
  client: HostLinkClient | undefined;
  host: string;
  disabled: boolean;
  report: (message: string) => void;
}) {
  const attempt = useRef<AbortController | undefined>(undefined);
  const [busy, setBusy] = useState(false);
  const [question, setQuestion] = useState<{
    prompt: PromptKind;
    answer: (value: AnswerSpec) => void;
  }>();
  useEffect(() => () => attempt.current?.abort(), []);
  const reconnect = async () => {
    if (!client || busy) return;
    attempt.current?.abort();
    setQuestion(undefined);
    const current = new AbortController();
    attempt.current = current;
    setBusy(true);
    try {
      await client.reconnect(
        host,
        (prompt, withdrawn) =>
          new Promise<AnswerSpec>((resolve) => {
            const signal = withdrawn
              ? AbortSignal.any([withdrawn, current.signal])
              : current.signal;
            if (signal.aborted) {
              resolve({ kind: "cancel" });
              return;
            }
            const cancel = () => answer({ kind: "cancel" });
            const answer = (value: AnswerSpec) => {
              signal.removeEventListener("abort", cancel);
              if (!current.signal.aborted) setQuestion(undefined);
              resolve(value);
            };
            signal.addEventListener("abort", cancel, { once: true });
            setQuestion({ prompt, answer });
          }),
      );
    } catch (failure) {
      if (!current.signal.aborted)
        report(failure instanceof Error ? failure.message : String(failure));
    } finally {
      // Reconnect acknowledges dispatch; authentication can ask later. Keep its
      // signal until this view leaves or the user starts a different attempt.
      if (!current.signal.aborted) setBusy(false);
    }
  };
  return (
    <>
      <button
        type="button"
        className="btn"
        disabled={!client || disabled || busy}
        onClick={() => void reconnect()}
      >
        Reconnect
      </button>
      {question && <PromptDialog prompt={question.prompt} onAnswer={question.answer} />}
    </>
  );
}

const sections = ["Hosts", "SFTP", "Keys & vaults", "Tunnels", "Terminal tools"] as const;
type Section = (typeof sections)[number];
const commands = {
  "Keys & vaults": ["vault.open"],
  "Terminal tools": [
    "snippets.open",
    "history.open",
    "recordings.open",
    "triggers.open",
    "captures.open",
  ],
} as const;

export function HostToolsDialog({
  shell,
  initialHost,
  initialEdit = false,
  initialGroup,
  initialSection = "Hosts",
  onClose,
}: {
  shell: AppShell;
  initialHost: string | null;
  initialEdit?: boolean;
  initialSection?: "Hosts" | "Tunnels" | undefined;
  /** Opens the group form: a group's id, or `null` for a new group. */
  initialGroup?: string | null | undefined;
  onClose: () => void;
}) {
  const { view, status, error, pendingDeletes } = useSyncExternalStore(
    shell.hosts.subscribe,
    shell.hosts.getSnapshot,
  );
  const { projects } = useSyncExternalStore(shell.projects.subscribe, shell.projects.getSnapshot);
  const { hostLinks, lastLive } = useSyncExternalStore(shell.subscribe, shell.getState);
  const [target, setTarget] = useState(initialHost ?? "");
  const selected = useRef(target);
  const [dirty, setDirty] = useState(false);
  const [tunnelEditing, setTunnelEditing] = useState(false);
  const [savingTunnel, setSavingTunnel] = useState(false);
  const leave = useRef<((then: () => void) => void) | null>(null);
  const [editing, setEditing] = useState<"add" | "edit" | "group" | undefined>(
    initialGroup !== undefined
      ? "group"
      : initialEdit && !pendingDeletes.has(target)
        ? "edit"
        : undefined,
  );
  // The group the group form edits; null makes a new one.
  const [groupId] = useState(initialGroup ?? null);
  const titleId = useId();
  const vault = useSyncExternalStore(shell.vault.subscribe, shell.vault.getSnapshot);
  const snippets = useSyncExternalStore(shell.snippets?.subscribe ?? noSubscribe, () =>
    shell.snippets?.getSnapshot(),
  );
  const triggers = useSyncExternalStore(shell.triggers?.subscribe ?? noSubscribe, () =>
    shell.triggers?.getSnapshot(),
  );
  const [onlyFavourites, setOnlyFavourites] = useState(false);
  // Only tells today's times from older ones; the dialog's mount time is enough.
  const [openedMs] = useState(Date.now);
  const [savingFavourite, setSavingFavourite] = useState<string>();
  const compact = useSyncExternalStore(subscribeCompact, isCompact);
  const [level, setLevel] = useState<"sections" | "page">("page");
  const [confirmDelete, setConfirmDelete] = useState(false);
  const deleting = pendingDeletes.has(target);
  const [tag, setTag] = useState("");
  const [section, setSection] = useState<Section>(initialSection);
  const [message, setMessage] = useState("");
  const host = view.hosts.find((item) => item.id === target);
  const group = groupId === null ? undefined : view.groups.find((item) => item.id === groupId);
  if (editing === "group" && groupId !== null && !group) {
    // Deleted, here or on another device: back to the sections.
    setEditing(undefined);
    setDirty(false);
  }
  // The host form edits the target it opened on, and the target changes only
  // through changeTarget, which closes it. When that host leaves the list,
  // deleted, or gone in a list read after a failed delete, the form closes
  // and the picker works again. A list still loading holds no host yet.
  if (editing === "edit" && !host && status === "ready") {
    setEditing(undefined);
    setDirty(false);
  }
  const targetPending = target === savingFavourite || deleting;
  const identity = host?.settings.identity
    ? (vault.identities.find((item) => item.id === host.settings.identity)?.name ??
      "Saved identity")
    : inheritedConnection(view.groups, host?.group ?? "", vault.identities).identity;
  const missing = Boolean(target) && !host;
  const listed = shell.hosts
    .orderedHosts()
    .filter((item) => (!tag || item.tags.includes(tag)) && (!onlyFavourites || item.favourite));
  const tags = [...new Set(view.hosts.flatMap((item) => item.tags))].toSorted();
  const link = host ? hostLinks.get(host.id) : undefined;
  const hostDisabled = connectionOf(link)?.kind === "disabled";
  const hostInventory = useSyncExternalStore(shell.inventory?.subscribe ?? noSubscribe, () =>
    host ? shell.inventory?.state(host.id) : undefined,
  );
  // Only Telnet and Mosh read their panes, and only those opened over the
  // host's protocol now; SSH reads its link.
  const panes = host && host.protocol !== "ssh" ? { id: host.id, over: host.protocol } : undefined;
  const panesId = panes?.id;
  const panesOver = panes?.over;
  const watchSessions = useCallback(
    (listener: () => void) =>
      panesId === undefined || panesOver === undefined
        ? () => {}
        : shell.watchHostSessions(panesId, panesOver, listener),
    [shell, panesId, panesOver],
  );
  const sessions = useSyncExternalStore(watchSessions, () =>
    panesId === undefined || panesOver === undefined
      ? undefined
      : shell.hostSessions(panesId, panesOver),
  );
  const scanning = hostInventory?.scanning ?? false;
  const scanReason =
    shell.inventory && host?.protocol === "ssh"
      ? rescanReason(link, scanning)
      : "Available for saved SSH hosts";
  const axes = missing
    ? undefined
    : hostAxes({
        protocol: host?.protocol ?? null,
        link,
        lastLive: host ? lastLive.get(host.id) : undefined,
        inventory: hostInventory,
        sessions,
        nowMs: openedMs,
      });
  const connection = axes?.connection ?? "Saved host unavailable";
  const nav = useRef<HTMLElement>(null);
  const page = useRef<HTMLElement>(null);
  const editor = useEditorRun();
  const startEditing = (kind: "add" | "edit") => {
    editor.next();
    setEditing(kind);
  };
  const finishEditing = () => {
    editor.next();
    setEditing(undefined);
    setDirty(false);
  };
  /** Closes the editor run `started` opened, if it is still on screen. */
  const finishRun = (started: number) => () => {
    if (editor.current(started)) finishEditing();
  };
  const changeTarget = (id: string) => {
    selected.current = id;
    setTarget(id);
    setConfirmDelete(false);
    finishEditing();
    setMessage("");
  };
  const openTerminal = async () => {
    const result = host ? shell.connectHost(host) : await shell.newLocalTerminal();
    if (result.ok) onClose();
    else setMessage(result.reason);
  };
  const browse = () => {
    if (host) {
      onClose();
      shell.openFiles(host);
    }
  };
  const toggleFavourite = async () => {
    if (!host || savingFavourite) return;
    setSavingFavourite(host.id);
    try {
      await shell.hosts.setFavourite(host.id, !host.favourite);
      if (selected.current === host.id && onlyFavourites && host.favourite) changeTarget("");
    } catch (failure) {
      if (selected.current === host.id)
        setMessage(failure instanceof Error ? failure.message : String(failure));
    } finally {
      setSavingFavourite(undefined);
    }
  };

  const deleteTarget = async () => {
    if (!host || deleting) return;
    try {
      await shell.hosts.deleteHost(host.id);
      if (selected.current === host.id) changeTarget("");
    } catch (failure) {
      if (selected.current === host.id)
        setMessage(failure instanceof Error ? failure.message : String(failure));
    }
  };

  if (editing === "add") {
    return (
      <AddHostDialog
        shell={shell}
        identities={vault.identities}
        inHostTools
        onClose={finishEditing}
        onSaved={(id) => {
          setTag("");
          setOnlyFavourites(false);
          changeTarget(id);
        }}
      />
    );
  }
  return (
    <Dialog
      size="lg"
      title="Host tools"
      className="tm-host-tools"
      dirty={dirty && !savingTunnel}
      dismissBlocked={savingTunnel ? "Saving tunnel…" : undefined}
      leaveRef={leave}
      onClose={onClose}
    >
      <div className="tm-host-tools-target flex flex-wrap items-end gap-3 border-b border-line p-3">
        <label>
          Filter by tag
          <select
            className="field"
            disabled={Boolean(editing) || tunnelEditing || Boolean(savingFavourite)}
            value={tag}
            onChange={(event) => {
              const value = event.target.value;
              setTag(value);
              if (host && value && !host.tags.includes(value)) changeTarget("");
            }}
          >
            <option value="">All tags</option>
            {tags.map((item) => (
              <option key={item}>{item}</option>
            ))}
          </select>
        </label>
        <label>
          Target host
          <select
            className="field"
            disabled={Boolean(editing) || tunnelEditing}
            value={target}
            onChange={(event) => changeTarget(event.target.value)}
          >
            <option value="">This computer</option>
            {missing && (
              <option value={target} disabled>
                Saved host unavailable
              </option>
            )}
            {host && !listed.some((item) => item.id === target) && (
              <option value={target}>
                {host.label}
                {isProd(host) ? " (production)" : ""}
              </option>
            )}
            {listed.map((item) => (
              <option key={item.id} value={item.id}>
                {item.label}
                {isProd(item) ? " (production)" : ""}
              </option>
            ))}
          </select>
        </label>
        <label>
          <input
            type="checkbox"
            checked={onlyFavourites}
            disabled={Boolean(editing) || tunnelEditing || Boolean(savingFavourite)}
            onChange={(event) => {
              setOnlyFavourites(event.target.checked);
              if (event.target.checked && host && !host.favourite) changeTarget("");
            }}
          />{" "}
          Favourites only
        </label>
        {host && !editing && (
          <button
            className="btn"
            type="button"
            aria-pressed={host.favourite}
            disabled={Boolean(savingFavourite)}
            onClick={() => void toggleFavourite()}
          >
            Favourite
          </button>
        )}
        {host && isProd(host) && (
          <span className="rounded border border-warn px-2 text-warn">Production</span>
        )}
        <output>
          {section === "Tunnels" &&
            host &&
            (host.protocol === "ssh" ? "Supervised SSH link · " : "Terminal connection · ")}
          {connection}
        </output>
      </div>
      {editing === "group" && (groupId === null || group) ? (
        <GroupForm
          store={shell.hosts}
          group={group}
          identities={vault.identities}
          highlightSets={triggers?.loaded ? triggers.sets : undefined}
          titleId={titleId}
          onDone={finishRun(editor.run)}
          onDirtyChange={setDirty}
          onCancel={() => leave.current?.(finishEditing)}
          // A list read after a failed delete can drop the group and close
          // the form; the failure then shows on the page it returns to.
          onDeleteFailed={setMessage}
        />
      ) : editing === "edit" && host ? (
        <HostForm
          store={shell.hosts}
          host={host}
          identities={vault.identities}
          snippets={snippets?.loaded ? snippets.snippets : undefined}
          highlightSets={triggers?.loaded ? triggers.sets : undefined}
          titleId={titleId}
          onDone={finishRun(editor.run)}
          onDirtyChange={setDirty}
          onCancel={() => leave.current?.(finishEditing)}
          // A list read after a failed delete can drop the host and close
          // the form; the failure then shows on the Hosts page, unless
          // another host is chosen since.
          onDeleteFailed={(failure) => {
            if (selected.current === host.id) setMessage(failure);
          }}
        />
      ) : (
        <div className="tm-host-tools-layout" data-level={level}>
          <nav
            ref={nav}
            aria-label="Host tools sections"
            className="flex flex-wrap gap-1 sm:flex-col"
          >
            {sections.map((item) => (
              <button
                type="button"
                className="btn"
                aria-current={section === item ? "page" : undefined}
                disabled={tunnelEditing && section !== item}
                key={item}
                onClick={() => {
                  setSection(item);
                  setLevel("page");
                  if (compact) {
                    requestAnimationFrame(() => page.current?.focus());
                  }
                  setConfirmDelete(false);
                  setMessage("");
                }}
              >
                {item}
              </button>
            ))}
          </nav>
          {(!compact || level === "page") && (
            <section
              ref={page}
              tabIndex={-1}
              className="min-w-0 flex-1 space-y-3"
              aria-label={section}
            >
              <button
                className="btn tm-host-tools-back"
                disabled={savingTunnel}
                onClick={() => {
                  leave.current?.(() => {
                    setLevel("sections");
                    requestAnimationFrame(() =>
                      nav.current?.querySelector<HTMLElement>('[aria-current="page"]')?.focus(),
                    );
                  });
                }}
                type="button"
              >
                Back to sections
              </button>
              {section === "Hosts" && (
                <>
                  <button
                    className="btn"
                    type="button"
                    disabled={targetPending}
                    onClick={() => startEditing("add")}
                  >
                    Add host
                  </button>
                  {host && (
                    <button
                      className="btn"
                      type="button"
                      disabled={targetPending}
                      onClick={() => startEditing("edit")}
                    >
                      Edit host
                    </button>
                  )}
                  <h3>{host?.label ?? (missing ? "Saved host unavailable" : "This computer")}</h3>
                  {axes && (
                    <dl aria-label="Status">
                      <dt>Connection</dt>
                      <dd>{axes.connection}</dd>
                      <dt>Runtime</dt>
                      <dd>{axes.runtime}</dd>
                      <dt>Freshness</dt>
                      <dd>{axes.freshness}</dd>
                      {link?.kind === "status" && (
                        <>
                          <dt>Survives logout</dt>
                          <dd>{knownText(link.survivesLogout)}</dd>
                          <dt>Survives reboot</dt>
                          <dd>{knownText(link.survivesReboot)}</dd>
                        </>
                      )}
                      {axes.state !== undefined && (
                        <>
                          <dt>Host state</dt>
                          <dd>{axes.state}</dd>
                        </>
                      )}
                    </dl>
                  )}
                  {host && (
                    <dl>
                      <dt>Address</dt>
                      <dd>{host.address}</dd>
                      <dt>Protocol</dt>
                      <dd>{host.protocol.toUpperCase()}</dd>
                      {host.notes && (
                        <>
                          <dt>Notes</dt>
                          <dd className="whitespace-pre-wrap break-words">{host.notes}</dd>
                        </>
                      )}
                      {host.protocol !== "telnet" && (
                        <>
                          <dt>Identity</dt>
                          <dd>{identity ?? "Host defaults"}</dd>
                        </>
                      )}
                    </dl>
                  )}
                  {host &&
                    (host.protocol === "ssh" ? (
                      <ReconnectHost
                        key={host.id}
                        client={shell.hostLinks}
                        host={host.id}
                        disabled={hostDisabled}
                        report={setMessage}
                      />
                    ) : (
                      // Telnet and Mosh keep no host link: each failed pane
                      // opens again through its own protocol, and live panes
                      // stay as they are.
                      <button
                        type="button"
                        className="btn"
                        disabled={!sessions?.retryable}
                        title={
                          sessions?.retryable
                            ? undefined
                            : "No terminal of this host failed or lost its connection"
                        }
                        onClick={() => {
                          if (!panesOver || shell.retryFailedPanes(host.id, panesOver) === 0)
                            setMessage("No terminal of this host could be opened again.");
                        }}
                      >
                        Reconnect
                      </button>
                    ))}
                  {host && runtimeFixOf(link) && (
                    // The runtime axis's fix (spec 2.4-R3): Updates and
                    // dependencies installs and updates tmux and Herdr Core.
                    <button
                      type="button"
                      className="btn"
                      onClick={() => {
                        onClose();
                        shell.settings.open({ group: "updates", host: host.id });
                      }}
                    >
                      {runtimeFixOf(link)?.label}
                    </button>
                  )}
                  {host &&
                    (confirmDelete ? (
                      <div>
                        <p>Delete {host.label} from saved hosts?</p>
                        <button
                          className="btn"
                          type="button"
                          onClick={() => setConfirmDelete(false)}
                        >
                          Cancel
                        </button>
                        <button
                          className="btn btn-danger"
                          type="button"
                          disabled={deleting}
                          onClick={() => void deleteTarget()}
                        >
                          Confirm delete
                        </button>
                      </div>
                    ) : (
                      <button
                        className="btn"
                        type="button"
                        disabled={deleting}
                        onClick={() => setConfirmDelete(true)}
                      >
                        Delete host
                      </button>
                    ))}
                  {!missing && (
                    <>
                      <HostEnvironment
                        key={target}
                        client={shell.preflight}
                        host={host?.id ?? null}
                      />
                      <h4>Projects</h4>
                      <ul>
                        {projects
                          .filter((p) => p.host === (host?.id ?? null))
                          .map((p) => (
                            <li key={p.id}>{p.name}</li>
                          ))}
                      </ul>
                      <button
                        className="btn"
                        type="button"
                        disabled={hostDisabled}
                        onClick={() => void openTerminal()}
                      >
                        Open terminal
                      </button>
                      {host && (
                        <button
                          type="button"
                          className="btn"
                          disabled={scanReason !== undefined}
                          title={scanReason}
                          onClick={() => void shell.inventory?.scan(host.id, { label: host.label })}
                        >
                          Rescan sessions
                        </button>
                      )}
                    </>
                  )}
                </>
              )}
              {(section === "SFTP" || (section === "Hosts" && host)) && (
                <button
                  type="button"
                  className="btn"
                  disabled={!host || host.protocol === "telnet" || !shell.files}
                  onClick={browse}
                >
                  Browse files
                </button>
              )}
              {section === "Tunnels" &&
                (shell.forwards ? (
                  <TunnelsPage
                    key={target}
                    shell={shell}
                    store={shell.forwards}
                    host={host}
                    allHosts={!target}
                    onEditing={setTunnelEditing}
                    onSaving={setSavingTunnel}
                    links={hostLinks}
                    nowMs={openedMs}
                    onDirty={setDirty}
                    leave={(done) => leave.current?.(done)}
                    hosts={view.hosts}
                    projects={projects}
                  />
                ) : (
                  <p>Port forwarding is unavailable.</p>
                ))}
              {section !== "Hosts" &&
                section !== "Tunnels" &&
                section !== "SFTP" &&
                commands[section].map((id) => {
                  const command = shell.commands.get(id);
                  if (!command) return null;
                  const reason = shell.commands.unavailableReason(id);
                  return (
                    <button
                      key={id}
                      type="button"
                      className="btn"
                      title={reason}
                      disabled={reason !== undefined}
                      onClick={() => {
                        onClose();
                        shell.commands.run(id);
                      }}
                    >
                      {command.label}
                    </button>
                  );
                })}
              <output aria-live="polite">{message || (status === "failed" ? error : "")}</output>
            </section>
          )}
        </div>
      )}
    </Dialog>
  );
}
