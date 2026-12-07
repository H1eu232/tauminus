// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import {
  type FormEvent,
  type ReactNode,
  useEffect,
  useId,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";

import type {
  GroupView,
  HostView,
  IdentityView,
  ProtocolSpec,
  SnippetView,
  TriggerSetView,
} from "@/ipc/index.ts";

import { ForwardFields } from "@/features/forwards/ForwardFields.tsx";
import { type RuleError, rulesToSave } from "@/features/forwards/rules.ts";

import { hostOf } from "./add-host.ts";
import {
  ENCODINGS,
  type GuardFieldsState,
  type HostFields,
  type InheritedGuard,
  type InheritedPattern,
  type InheritedSet,
  type ProblemField,
  type Problems,
  type SessionFieldsState,
  descendants,
  describeRoute,
  encodingChoice,
  groupPaths,
  guardChoice,
  guardFields,
  changedFields,
  hostDraft,
  hostFields,
  hostFieldsFor,
  inheritedConnection,
  inheritedGroupGuardText,
  inheritedHighlightSets,
  inheritedGuard,
  inheritedGuardText,
  ownsPath,
  merged,
  list,
  mergedEnvProblem,
  ownEnvNames,
  problemsOf,
  savedForwards,
  sessionFields,
  sessionSettingsFor,
  withEdits,
  withGuard,
  withHiddenSaved,
  withSession,
  withTriggers,
} from "./host-edit.ts";
import { useEditorRun } from "./editor-run.ts";
import { type HostsStore, messageOf } from "./hosts-store.ts";

const FIELD = "field";

/**
 * The problems a failed save found, one per field, with the props that tie
 * each field to its message. `failures` counts the failed saves, so each one
 * opens and focuses the first field again even when the messages repeat.
 */
function useProblems() {
  const [problems, setProblems] = useState<Problems>({});
  const [failures, setFailures] = useState(0);
  const base = useId();
  const id = (field: ProblemField) => `${base}-${field}`;
  return {
    problems,
    failures,
    /** Shows `found`; false when there is nothing to show. */
    fail(found: Problems): boolean {
      setProblems(found);
      if (Object.keys(found).length === 0) return false;
      setFailures((count) => count + 1);
      return true;
    },
    clear(field?: ProblemField) {
      setProblems((current) => {
        if (field === undefined) return {};
        if (current[field] === undefined) return current;
        const { [field]: _, ...rest } = current;
        return rest;
      });
    },
    id,
    /** The message `Field` shows under `field`, and its id. */
    error(field: ProblemField) {
      return { error: problems[field], errorId: id(field) };
    },
    /** The ARIA props of `field`'s control. */
    aria(field: ProblemField) {
      return problems[field] === undefined
        ? {}
        : { "aria-invalid": true as const, "aria-describedby": id(field) };
    },
  };
}

export function HostForm({
  store,
  host,
  identities,
  snippets,
  highlightSets,
  titleId,
  onDone,
  onCancel,
  onDirtyChange,
  onDeleteFailed,
}: {
  store: HostsStore;
  host: HostView;
  identities: readonly IdentityView[];
  snippets: readonly SnippetView[] | undefined;
  highlightSets: readonly TriggerSetView[] | undefined;
  titleId: string;
  onDone: () => void;
  onCancel?: () => void;
  onDirtyChange?: (dirty: boolean) => void;
  /** A delete of this host failed, with its message; the form shows it too while open. */
  onDeleteFailed?: (message: string) => void;
}) {
  // The host as the draft last met it. Deleting a group saves the host
  // again behind the form; the draft then merges onto the new copy.
  const [base, setBase] = useState(() => hostFields(host));
  const [identity, setIdentity] = useState(base.identity);
  const [triggers, setTriggers] = useState(base.triggers);
  const { view, groupWrites } = useSyncExternalStore(store.subscribe, store.getSnapshot);
  const [label, setLabel] = useState(base.label);
  const [address, setAddress] = useState(base.address);
  const [protocol, setProtocol] = useState<ProtocolSpec>(base.protocol);
  const [user, setUser] = useState(base.user);
  const [portText, setPortText] = useState(base.port);
  const [group, setGroup] = useState(base.group);
  const selectedGroup = view.groups.find((item) => item.id === group);
  // The group form, bound to the group it opened on; null makes a new one.
  const [groupEditor, setGroupEditor] = useState<{ readonly id: string | null }>();
  const groupRun = useEditorRun();
  const inherited = inheritedConnection(view.groups, group, identities);
  const [tags, setTags] = useState(base.tags);
  const [notes, setNotes] = useState(base.notes);
  const [jumps, setJumps] = useState(base.jumps);
  const [direct, setDirect] = useState(base.direct);
  const [identityFiles, setIdentityFiles] = useState(base.identityFiles);
  const [identityAgent, setIdentityAgent] = useState(base.identityAgent);
  const [guard, setGuard] = useState(base.guard);
  const [session, setSession] = useState(base.session);
  const [rules, setRules] = useState(base.rules);
  const [startup, setStartup] = useState(base.startup);
  const [error, setError] = useState<string | undefined>();
  const [forwardError, setForwardError] = useState<RuleError | undefined>();
  const check = useProblems();
  const shown = hostFieldsFor(protocol);
  const [saving, setSaving] = useState(false);
  const [groupDirty, setGroupDirty] = useState(false);
  const current: HostFields = {
    label,
    address,
    protocol,
    user,
    port: portText,
    group,
    tags,
    notes,
    jumps,
    direct,
    identityFiles,
    identityAgent,
    identity,
    guard,
    session,
    rules,
    startup,
    triggers,
  };
  const changed = changedFields(current, base).length > 0;
  useEffect(() => onDirtyChange?.(groupDirty || changed), [changed, groupDirty, onDirtyChange]);
  const guardInherited = inheritedGuard(view.groups, group);

  /** Puts `next` in the form, field by field. */
  const show = (next: HostFields) => {
    setLabel(next.label);
    setAddress(next.address);
    setProtocol(next.protocol);
    setUser(next.user);
    setPortText(next.port);
    setGroup(next.group);
    setTags(next.tags);
    setNotes(next.notes);
    setJumps(next.jumps);
    setDirect(next.direct);
    setIdentityFiles(next.identityFiles);
    setIdentityAgent(next.identityAgent);
    setIdentity(next.identity);
    setGuard(next.guard);
    setSession(next.session);
    setRules(next.rules);
    setStartup(next.startup);
    setTriggers(next.triggers);
  };

  /**
   * The draft merged onto `now`, the host as saved now, field by field and
   * entry by entry (`merged`), the group like any other field. A group the
   * draft chose that is gone since falls back to the host's saved group.
   */
  const onto = (now: HostFields): HostFields => {
    const next = merged(base, current, now);
    return { ...next, group: savedGroupFor(next.group, now.group) };
  };

  /**
   * `chosen` if it is still a group, else `saved`, the group the backend
   * holds the host in, if that is one, else "No group". Never derived from
   * a group that went away: a deleted group's hosts move to its parent on
   * the backend, and the reply says which. O(G).
   */
  const savedGroupFor = (chosen: string, saved: string): string => {
    const { groups } = store.getSnapshot().view;
    if (chosen === "" || groups.some((item) => item.id === chosen)) return chosen;
    return groups.some((item) => item.id === saved) ? saved : "";
  };

  /** The group the backend holds this host in now, "" for none. */
  const storedGroup = (): string => {
    const latest = store.getSnapshot().view.hosts.find((item) => item.id === host.id) ?? host;
    return hostFields(latest).group;
  };

  // The host saved again while the form is open, by a group delete inside
  // it or one still running after its group form closed: the draft moves
  // onto it, so a save never writes back what the host held before.
  const [met, setMet] = useState(host);
  if (host !== met) {
    setMet(host);
    const now = hostFields(host);
    if (changedFields(now, base).length > 0) {
      show(onto(now));
      setBase(now);
    }
  }

  /**
   * Back from the group form, with the group it saved if any. A draft
   * group that is gone takes the group the backend moved the host to.
   */
  const backFromGroup = (savedGroup?: string) => {
    groupRun.next();
    setGroupEditor(undefined);
    setGroupDirty(false);
    if (savedGroup !== undefined) setGroup(savedGroup);
    else setGroup(savedGroupFor(group, storedGroup()));
  };

  // The group the form edits went away, deleted here or elsewhere, or gone
  // in a list read after a failed write: the form closes, never moving on
  // to another group with its state, a delete's confirmation included.
  const editedGroup =
    groupEditor?.id == null ? undefined : view.groups.find((item) => item.id === groupEditor.id);
  if (groupEditor && groupEditor.id !== null && !editedGroup) backFromGroup();

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    // A group save or delete may save this host again: the draft saves only
    // once its reply is shown and the draft has merged onto it.
    if (store.getSnapshot().groupWrites > 0) return;
    // The host as saved now; the draft merges onto it if it changed.
    const latest = store.getSnapshot().view.hosts.find((item) => item.id === host.id) ?? host;
    const now = hostFields(latest);
    const draft = changedFields(now, base).length > 0 ? onto(now) : current;
    if (draft !== current) {
      show(draft);
      setBase(now);
    }
    // Only what the protocol shows is checked; hidden fields go back to their
    // saved values, so every error below names a field on screen.
    const visible = hostFieldsFor(draft.protocol);
    const fields = withHiddenSaved(draft, hostDraft(latest), visible);
    const withOptions = withSession(
      { ...latest.settings, identity: fields.identity || null },
      fields.session,
    );
    const found = problemsOf({
      label: draft.label,
      emptyLabel: "Enter a name for this host",
      address: draft.address,
      tags: draft.tags,
      port: draft.port,
      ...(visible.signIn
        ? {
            user: fields.user,
            jumps: fields.direct ? "" : fields.jumps,
            identityFiles: fields.identityFiles,
            identityAgent: fields.identityAgent,
          }
        : {}),
      guard: draft.guard,
      proxyCommand: latest.settings.route?.kind === "proxyCommand",
    });
    if (typeof withOptions === "string") found.env = withOptions;
    else if (visible.session.env) {
      const env = mergedEnvProblem(
        withOptions.env ?? [],
        inheritedConnection(store.getSnapshot().view.groups, draft.group, identities).env,
      );
      if (env !== undefined) found.env = env;
    }
    if (check.fail(found) || typeof withOptions === "string") return;
    const forwards = visible.forwards
      ? rulesToSave(draft.rules)
      : savedForwards(draft.rules, latest.forwards ?? []);
    if (!Array.isArray(forwards)) {
      setForwardError(forwards);
      return;
    }
    setSaving(true);
    try {
      await store.saveHost({
        id: host.id,
        label: draft.label,
        address: hostOf(draft.address),
        protocol: draft.protocol,
        group: draft.group || null,
        tags: list(draft.tags) ?? [],
        ...(draft.notes !== now.notes ? { notes: draft.notes } : {}),
        settings: withTriggers(
          withGuard(
            withEdits(withOptions, {
              user: fields.user,
              port: draft.port,
              jumps: fields.jumps,
              direct: fields.direct,
              identityFiles: fields.identityFiles,
              identityAgent: fields.identityAgent,
            }),
            draft.guard,
          ),
          highlightSets ? draft.triggers : undefined,
        ),
        forwards,
        // Without the library this window cannot show them; keep them as saved.
        ...(snippets ? { startup: [...fields.startup] } : {}),
      });
      onDone();
    } catch (failure) {
      setError(messageOf(failure));
      setSaving(false);
    }
  };

  if (groupEditor) {
    const started = groupRun.run;
    return (
      <GroupForm
        store={store}
        key={groupEditor.id ?? ""}
        group={editedGroup}
        identities={identities}
        highlightSets={highlightSets}
        titleId={titleId}
        onDirtyChange={setGroupDirty}
        onCancel={() => backFromGroup()}
        onDone={(savedGroup) => {
          // A save or delete that resolves after its group form closed leaves this draft be.
          if (groupRun.current(started)) backFromGroup(savedGroup);
        }}
        // A delete that failed after the form closed, as one whose group a
        // list read after the failure no longer holds, says so here.
        onDeleteFailed={(message) => {
          if (!groupRun.current(started)) setError(message);
        }}
      />
    );
  }

  return (
    <Form
      title={`Edit ${host.label}`}
      titleId={titleId}
      error={error}
      failures={check.failures}
      saving={saving}
      {...(groupWrites > 0 ? { blocked: GROUP_CHANGING } : {})}
      onSubmit={(event) => {
        void submit(event);
      }}
      onCancel={onCancel ?? onDone}
      target={host.id}
      onDelete={() =>
        store.deleteHost(host.id).then(onDone, (failure: unknown) => {
          onDeleteFailed?.(messageOf(failure));
          throw failure;
        })
      }
    >
      <Field label="Name" {...check.error("label")}>
        <input
          value={label}
          onChange={(e) => {
            setLabel(e.target.value);
            check.clear("label");
          }}
          {...check.aria("label")}
          className={FIELD}
        />
      </Field>
      <Field label="Address" {...check.error("address")}>
        <input
          value={address}
          onChange={(e) => {
            setAddress(e.target.value);
            check.clear("address");
          }}
          {...check.aria("address")}
          placeholder="db.example.com or 10.0.0.5"
          spellCheck={false}
          className={`${FIELD} font-mono`}
        />
      </Field>
      <Field label="Protocol">
        <select
          value={protocol}
          onChange={(e) => {
            setProtocol(
              e.target.value === "telnet" ? "telnet" : e.target.value === "mosh" ? "mosh" : "ssh",
            );
            setForwardError(undefined);
            check.clear();
          }}
          className={FIELD}
        >
          <option value="ssh">SSH</option>
          <option value="mosh">Mosh</option>
          <option value="telnet">Telnet</option>
        </select>
      </Field>
      {protocol === "mosh" && (
        <p className="mb-3 text-xs opacity-70">
          Signs in over SSH with this host's settings, then the terminal runs over Mosh, which keeps
          going across sleep and network changes and shows typing at once. Needs Mosh installed here
          and on the host, UDP ports 60000 to 61000 open to it, and a direct route: no jump host or
          proxy. Files and forwards still use SSH. Not available on Windows.
        </p>
      )}
      {protocol === "telnet" && (
        <p className="mb-3 text-xs text-error">
          Telnet sends everything, passwords included, as clear text. It connects on port 23 unless
          this host sets a port; user, jump hosts, keys, the vault identity, agent forwarding,
          environment variables, port forwards, and startup snippets are not used, and a group that
          reaches its network through a jump host or a proxy cannot hold it.
        </p>
      )}
      <div className="grid grid-cols-[1fr_7rem] gap-2">
        {shown.signIn && (
          <Field label="User (blank inherits)" {...check.error("user")}>
            <input
              value={user}
              onChange={(e) => {
                setUser(e.target.value);
                check.clear("user");
              }}
              {...check.aria("user")}
              spellCheck={false}
              className={FIELD}
            />
            {!user.trim() && inherited.user && <small>{inherited.user}</small>}
          </Field>
        )}
        <Field label="Port" {...check.error("port")}>
          <input
            value={portText}
            onChange={(e) => {
              setPortText(e.target.value);
              check.clear("port");
            }}
            inputMode="numeric"
            {...check.aria("port")}
            placeholder={protocol === "telnet" ? "23" : "22"}
            className={FIELD}
          />
          {protocol !== "telnet" && !portText.trim() && inherited.port && (
            <small>{inherited.port}</small>
          )}
        </Field>
      </div>
      <Field label="Group">
        <select value={group} onChange={(e) => setGroup(e.target.value)} className={FIELD}>
          <option value="">No group</option>
          {groupPaths(view.groups).map((g) => (
            <option key={g.id} value={g.id}>
              {g.path}
            </option>
          ))}
        </select>
      </Field>
      <div className="flex gap-2">
        <button type="button" className="btn" onClick={() => setGroupEditor({ id: null })}>
          New group
        </button>
        {selectedGroup && (
          <button
            type="button"
            className="btn"
            onClick={() => setGroupEditor({ id: selectedGroup.id })}
          >
            Edit group
          </button>
        )}
      </div>

      <Field label="Tags (comma-separated)" {...check.error("tags")}>
        <input
          value={tags}
          onChange={(e) => {
            setTags(e.target.value);
            check.clear("tags");
          }}
          {...check.aria("tags")}
          spellCheck={false}
          className={FIELD}
        />
      </Field>
      <Field label="Notes">
        <textarea
          value={notes}
          onChange={(event) => setNotes(event.target.value)}
          rows={3}
          className={FIELD}
        />
      </Field>
      {shown.signIn && (
        <>
          <Field label="Jump hosts (like ssh -J; blank inherits)" {...check.error("jumps")}>
            <input
              disabled={direct}
              value={jumps}
              onChange={(e) => {
                setJumps(e.target.value);
                check.clear("jumps");
              }}
              {...check.aria("jumps")}
              placeholder="user@bastion:22"
              spellCheck={false}
              className={`${FIELD} font-mono`}
            />
            {!ownsPath({ jumps, direct, route: host.settings.route }) && inherited.jumps && (
              <small>{inherited.jumps}</small>
            )}
          </Field>
          <label className="mb-3 flex items-center gap-2">
            <input
              type="checkbox"
              checked={direct}
              onChange={(e) => {
                setDirect(e.target.checked);
                check.clear("jumps");
              }}
            />
            <span>Connect directly, without the group's jump hosts</span>
          </label>
          {host.settings.route && host.settings.route.kind !== "direct" && (
            <p className="mb-3 text-xs opacity-70">
              Connects through {describeRoute(host.settings.route)}. It came from ~/.ssh/config and
              is kept as it is.
            </p>
          )}
          <Field
            label="Key files (blank uses ssh-agent and ~/.ssh/id_*)"
            {...check.error("identityFiles")}
          >
            <input
              value={identityFiles}
              onChange={(e) => {
                setIdentityFiles(e.target.value);
                check.clear("identityFiles");
              }}
              {...check.aria("identityFiles")}
              placeholder="~/.ssh/id_work"
              spellCheck={false}
              className={`${FIELD} font-mono`}
            />
            {!identityFiles.trim() &&
              host.settings.identityFiles?.length !== 0 &&
              inherited.identityFiles && <small>{inherited.identityFiles}</small>}
          </Field>
          <Field
            label="Agent socket (IdentityAgent; blank inherits, else the default agent; none turns it off)"
            {...check.error("identityAgent")}
          >
            <input
              value={identityAgent}
              onChange={(e) => {
                setIdentityAgent(e.target.value);
                check.clear("identityAgent");
              }}
              {...check.aria("identityAgent")}
              placeholder="~/Library/Containers/com.maxgoedjen.Secretive.SecretAgent/Data/socket.ssh"
              spellCheck={false}
              className={`${FIELD} font-mono`}
            />
            {!identityAgent.trim() && inherited.identityAgent && (
              <small>{inherited.identityAgent}</small>
            )}
          </Field>
          <IdentityField
            value={identity}
            onChange={setIdentity}
            identities={identities}
            inherited={inherited.identity}
          />
        </>
      )}
      <SessionFields
        value={session}
        onChange={(next) => {
          setSession(next);
          check.clear("env");
        }}
        inherited={inherited}
        protocol={protocol}
        check={check}
      />
      <GuardFields
        value={guard}
        onChange={(next) => {
          setGuard(next);
          check.clear("deny");
          check.clear("allow");
        }}
        inherited={inheritedGuardText(guardInherited, tags)}
        patterns={guardInherited}
        check={check}
      />
      {highlightSets && (
        <HighlightFields
          value={triggers}
          sets={highlightSets}
          onChange={setTriggers}
          inherited={inheritedHighlightSets(view.groups, group, triggers)}
        />
      )}
      {/* Forwards run over SSH, which never reaches a Telnet host; its rules stay saved. */}
      {shown.forwards && (
        <ForwardFields
          rows={rules}
          onChange={(next) => {
            setRules(next);
            setForwardError(undefined);
          }}
          error={forwardError}
        />
      )}
      {snippets && shown.startup && (
        <StartupFields value={startup} snippets={snippets} onChange={setStartup} />
      )}
    </Form>
  );
}

export function GroupForm({
  store,
  group,
  identities,
  highlightSets,
  titleId,
  onDone,
  onCancel,
  onDirtyChange,
  onDeleteFailed,
}: {
  store: HostsStore;
  group: GroupView | undefined;
  identities: readonly IdentityView[];
  highlightSets: readonly TriggerSetView[] | undefined;
  titleId: string;
  /** After a save, with the group's id, or after a delete. */
  onDone: (saved?: string) => void;
  /** Leaves without saving; `onDone` when absent. */
  onCancel?: () => void;
  onDirtyChange?: (dirty: boolean) => void;
  /** A delete failed, with its message; the form shows it too while open. */
  onDeleteFailed?: (message: string) => void;
}) {
  const [identity, setIdentity] = useState(group?.settings.identity ?? "");
  const [triggers, setTriggers] = useState<readonly string[]>(() => group?.settings.triggers ?? []);
  const { view } = store.getSnapshot();
  const [name, setName] = useState(group?.name ?? "");
  const [parent, setParent] = useState(group?.parent ?? "");
  const [user, setUser] = useState(group?.settings.user ?? "");
  const [portText, setPortText] = useState(group?.settings.port?.toString() ?? "");
  const [jumps, setJumps] = useState(group?.settings.jumps?.join(", ") ?? "");
  const [guard, setGuard] = useState(() => guardFields(group?.settings.guard));
  const [session, setSession] = useState(() => sessionFields(group?.settings));
  const [error, setError] = useState<string | undefined>();
  const check = useProblems();
  const [saving, setSaving] = useState(false);
  const draft = JSON.stringify([
    name,
    parent,
    user,
    portText,
    jumps,
    identity,
    guard,
    session,
    triggers,
  ]);
  const [initialDraft] = useState(draft);
  useEffect(() => onDirtyChange?.(draft !== initialDraft), [draft, initialDraft, onDirtyChange]);
  const excluded = group ? descendants(view.groups, group.id) : new Set<string>();
  const parentGuard = inheritedGuard(view.groups, parent);
  const fromParent = inheritedConnection(view.groups, parent, identities);

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    const withOptions = withSession({ ...group?.settings, identity: identity || null }, session);
    const found = problemsOf({
      label: name,
      emptyLabel: "Enter a name for this group",
      port: portText,
      user,
      jumps,
      guard,
      proxyCommand: group?.settings.route?.kind === "proxyCommand",
    });
    if (typeof withOptions === "string") found.env = withOptions;
    if (check.fail(found) || typeof withOptions === "string") return;
    setSaving(true);
    try {
      const id = group?.id ?? crypto.randomUUID();
      await store.saveGroup({
        id,
        name,
        parent: parent || null,
        settings: withTriggers(
          withGuard(withEdits(withOptions, { user, port: portText, jumps }), guard),
          highlightSets ? triggers : undefined,
        ),
      });
      onDone(id);
    } catch (failure) {
      setError(messageOf(failure));
      setSaving(false);
    }
  };

  return (
    <Form
      title={group ? `Edit group ${group.name}` : "New group"}
      titleId={titleId}
      error={error}
      failures={check.failures}
      saving={saving}
      onSubmit={(event) => {
        void submit(event);
      }}
      onCancel={onCancel ?? (() => onDone())}
      target={group?.id}
      onDelete={
        group
          ? () =>
              store.deleteGroup(group.id).then(
                () => onDone(),
                (failure: unknown) => {
                  onDeleteFailed?.(messageOf(failure));
                  throw failure;
                },
              )
          : undefined
      }
      deleteNote="Its hosts and groups move up a level and keep their settings."
    >
      <Field label="Name" {...check.error("label")}>
        <input
          value={name}
          onChange={(e) => {
            setName(e.target.value);
            check.clear("label");
          }}
          {...check.aria("label")}
          className={FIELD}
        />
      </Field>
      <Field label="Inside">
        <select value={parent} onChange={(e) => setParent(e.target.value)} className={FIELD}>
          <option value="">Top level</option>
          {groupPaths(view.groups)
            .filter((g) => !excluded.has(g.id))
            .map((g) => (
              <option key={g.id} value={g.id}>
                {g.path}
              </option>
            ))}
        </select>
      </Field>
      <p className="mb-2 text-xs opacity-60">
        Hosts in this group use these unless they set their own.
      </p>
      <div className="grid grid-cols-[1fr_7rem] gap-2">
        <Field label="User" {...check.error("user")}>
          <input
            value={user}
            onChange={(e) => {
              setUser(e.target.value);
              check.clear("user");
            }}
            {...check.aria("user")}
            spellCheck={false}
            className={FIELD}
          />
          {!user.trim() && fromParent.user && <small>{fromParent.user}</small>}
        </Field>
        <Field label="Port" {...check.error("port")}>
          <input
            value={portText}
            onChange={(e) => {
              setPortText(e.target.value);
              check.clear("port");
            }}
            inputMode="numeric"
            {...check.aria("port")}
            className={FIELD}
          />
          {!portText.trim() && fromParent.port && <small>{fromParent.port}</small>}
        </Field>
      </div>
      <Field label="Jump hosts (like ssh -J)" {...check.error("jumps")}>
        <input
          value={jumps}
          onChange={(e) => {
            setJumps(e.target.value);
            check.clear("jumps");
          }}
          {...check.aria("jumps")}
          spellCheck={false}
          className={`${FIELD} font-mono`}
        />
        {!ownsPath({ jumps, direct: false, route: group?.settings.route }) && fromParent.jumps && (
          <small>{fromParent.jumps}</small>
        )}
      </Field>
      <IdentityField
        value={identity}
        onChange={setIdentity}
        identities={identities}
        inherited={fromParent.identity}
      />
      <SessionFields
        value={session}
        onChange={(next) => {
          setSession(next);
          check.clear("env");
        }}
        inherited={fromParent}
        check={check}
      />
      <GuardFields
        value={guard}
        onChange={(next) => {
          setGuard(next);
          check.clear("deny");
          check.clear("allow");
        }}
        inherited={inheritedGroupGuardText(parentGuard)}
        patterns={parentGuard}
        check={check}
      />
      {highlightSets && (
        <HighlightFields
          value={triggers}
          sets={highlightSets}
          onChange={setTriggers}
          inherited={inheritedHighlightSets(view.groups, parent, triggers)}
        />
      )}
    </Form>
  );
}

/**
 * The vault identity to sign in with. While the vault is locked the list is
 * empty, and a chosen identity shows by its id so saving keeps it.
 */
function IdentityField({
  value,
  onChange,
  identities,
  inherited,
}: {
  value: string;
  onChange: (next: string) => void;
  identities: readonly IdentityView[];
  inherited?: string | undefined;
}) {
  const known = identities.some((i) => i.id === value);
  return (
    <Field label="Identity from the vault">
      <select value={value} onChange={(e) => onChange(e.target.value)} className={FIELD}>
        <option value="">{inherited ?? "None (inherit)"}</option>
        {value && !known && <option value={value}>{`${value} (vault locked)`}</option>}
        {identities.map((identity) => (
          <option key={identity.id} value={identity.id}>
            {identity.user ? `${identity.name} (${identity.user})` : identity.name}
          </option>
        ))}
      </select>
    </Field>
  );
}

function SessionFields({
  value,
  onChange,
  inherited,
  protocol,
  check,
}: {
  value: SessionFieldsState;
  onChange: (next: SessionFieldsState) => void;
  /** What the groups above set, as `inheritedConnection` resolves it. */
  inherited?: Pick<
    ReturnType<typeof inheritedConnection>,
    "forwarding" | "history" | "encoding" | "env"
  >;
  /** The host's protocol; a group leaves it out. */
  protocol?: ProtocolSpec;
  /** The form's problems; the environment field's shows under it. */
  check: Pick<ReturnType<typeof useProblems>, "problems" | "id">;
}) {
  const shown = sessionSettingsFor(protocol);
  const envError = check.problems.env;
  const envErrorId = check.id("env");
  const forwarding = inherited?.forwarding;
  const history = inherited?.history;
  const encoding = inherited?.encoding;
  const inheritedEnv = inherited?.env ?? [];
  const own = ownEnvNames(value.env);
  const envListId = useId();
  const forwards =
    shown.forwardAgent &&
    (value.forwardAgent === "on" || (value.forwardAgent === "inherit" && forwarding?.enabled));
  const set = (patch: Partial<SessionFieldsState>) => onChange({ ...value, ...patch });
  return (
    <details className="disclosure mb-3">
      <summary className="cursor-pointer select-none">Session</summary>
      <div className="mt-2">
        {shown.forwardAgent && (
          <Field label="Forward the SSH agent (ssh -A)">
            <select
              value={value.forwardAgent}
              onChange={(e) => set({ forwardAgent: guardChoice(e.target.value) })}
              className={FIELD}
            >
              <option value="inherit">
                {forwarding
                  ? `Inherited from ${forwarding.group}: ${forwarding.enabled ? "On" : "Off"}`
                  : "Inherit (off by default)"}
              </option>
              <option value="on">On</option>
              <option value="off">Off</option>
            </select>
          </Field>
        )}
        {forwards && (
          <p className="mb-3 text-xs text-error">
            {value.forwardAgent === "inherit" ? "A group forwards the agent. " : ""}
            Anyone with root on the server can use your agent&apos;s keys while you are connected.
          </p>
        )}
        <Field label="Record commands in the history">
          <select
            value={value.history}
            onChange={(e) => set({ history: guardChoice(e.target.value) })}
            className={FIELD}
          >
            <option value="inherit">
              {history
                ? `Inherited from ${history.group}: ${history.enabled ? "On" : "Off"}`
                : "Inherit (on by default)"}
            </option>
            <option value="on">On</option>
            <option value="off">Off</option>
          </select>
        </Field>
        {shown.encoding && (
          <Field label="Character set">
            <select
              value={value.encoding}
              onChange={(e) => set({ encoding: encodingChoice(e.target.value) })}
              className={FIELD}
            >
              <option value="inherit">
                {encoding
                  ? `Inherited from ${encoding.group}: ${
                      ENCODINGS.find(([spec]) => spec === encoding.encoding)?.[1] ??
                      encoding.encoding
                    }`
                  : "Inherit (UTF-8 by default)"}
              </option>
              {ENCODINGS.map(([spec, name]) => (
                <option key={spec} value={spec}>
                  {name}
                </option>
              ))}
            </select>
          </Field>
        )}
        {protocol === "mosh" && (
          <p className="mb-2 text-xs opacity-60">
            A Mosh terminal is always UTF-8 and takes no environment variables or agent forwarding.
          </p>
        )}
        {shown.env && (
          <>
            <Field label="Environment variables (one per line, as LANG=C.UTF-8)">
              <textarea
                value={value.env}
                onChange={(e) => set({ env: e.target.value })}
                rows={2}
                placeholder="LC_ALL=C.UTF-8"
                spellCheck={false}
                aria-invalid={envError === undefined ? undefined : true}
                aria-describedby={
                  [
                    envError === undefined ? "" : envErrorId,
                    inheritedEnv.length > 0 ? envListId : "",
                  ]
                    .filter(Boolean)
                    .join(" ") || undefined
                }
                className={`${FIELD} font-mono`}
              />
            </Field>
            {envError !== undefined && (
              <p id={envErrorId} role="alert" className="mb-2 text-error">
                {envError}
              </p>
            )}
            {inheritedEnv.length > 0 && (
              <ul
                id={envListId}
                aria-label="Inherited environment variables"
                className="mb-2 text-xs"
              >
                {inheritedEnv.map((variable) => (
                  <li
                    key={variable.name}
                    className={own.has(variable.name) ? "opacity-60" : undefined}
                  >
                    {`Inherited from ${variable.group}: `}
                    <span className="font-mono">{`${variable.name}=${variable.value}`}</span>
                    {own.has(variable.name) ? ". Overridden here" : ""}
                  </li>
                ))}
              </ul>
            )}
            <p className="text-xs opacity-60">
              The server keeps only the names its AcceptEnv allows. Values are saved in the host
              list as plain text: keep secrets out of them.
            </p>
          </>
        )}
      </div>
    </details>
  );
}

/**
 * The prod guard's settings. Patterns are command globs, one per line, matched
 * against the command as it would run, after quotes and `sudo` are removed.
 */
function GuardFields({
  value,
  onChange,
  inherited,
  patterns,
  check,
}: {
  value: GuardFieldsState;
  onChange: (next: GuardFieldsState) => void;
  /** What "inherit" turns the guard to, and why. */
  inherited: string;
  /** The groups' patterns, which apply with this level's own. */
  patterns: InheritedGuard;
  /** The form's problems; each pattern list's shows under it. */
  check: Pick<ReturnType<typeof useProblems>, "error" | "aria">;
}) {
  const set = (patch: Partial<GuardFieldsState>) => onChange({ ...value, ...patch });
  return (
    <details className="disclosure mb-3" open={value.enabled === "on"}>
      <summary className="cursor-pointer select-none">Prod guard</summary>
      <div className="mt-2">
        <Field label="Check commands before they run">
          <select
            value={value.enabled}
            onChange={(e) => set({ enabled: guardChoice(e.target.value) })}
            className={FIELD}
          >
            <option value="inherit">{inherited}</option>
            <option value="on">On</option>
            <option value="off">Off</option>
          </select>
        </Field>
        <Field
          label="Always ask before (one pattern per line, * matches anything)"
          {...check.error("deny")}
        >
          <textarea
            value={value.deny}
            {...check.aria("deny")}
            onChange={(e) => set({ deny: e.target.value })}
            rows={2}
            placeholder="systemctl stop *"
            spellCheck={false}
            className={`${FIELD} font-mono`}
          />
        </Field>
        <InheritedPatterns label="Groups also ask before" patterns={patterns.deny} />
        <Field label="Never ask before" {...check.error("allow")}>
          <textarea
            value={value.allow}
            {...check.aria("allow")}
            onChange={(e) => set({ allow: e.target.value })}
            rows={2}
            placeholder="rm -rf /tmp/build/*"
            spellCheck={false}
            className={`${FIELD} font-mono`}
          />
        </Field>
        <InheritedPatterns label="Groups also never ask before" patterns={patterns.allow} />
        <p className="text-xs opacity-60">
          Patterns from the host and all its groups apply. A deny pattern always asks, even when an
          allow pattern matches.
        </p>
      </div>
    </details>
  );
}

/** Patterns a level gets from its groups: shown, not edited here. */
function InheritedPatterns({
  label,
  patterns,
}: {
  label: string;
  patterns: readonly InheritedPattern[];
}) {
  const id = useId();
  if (patterns.length === 0) return null;
  return (
    <div className="mb-3 text-xs">
      <p id={id} className="opacity-70">
        {label}
      </p>
      <ul aria-labelledby={id}>
        {patterns.map((item) => (
          <li key={`${item.group}\n${item.pattern}`}>
            <code>{item.pattern}</code> <span className="opacity-70">from {item.group}</span>
          </li>
        ))}
      </ul>
    </div>
  );
}

function Field({
  label,
  error,
  errorId,
  children,
}: {
  label: string;
  /** Why the last save refused the field; it shows under the control. */
  error?: string | undefined;
  errorId?: string;
  children: ReactNode;
}) {
  return (
    <label className="mb-3 block">
      <span className="mb-1.5 block text-[13px] font-medium text-muted">{label}</span>
      {children}
      {error !== undefined && (
        <span id={errorId} role="alert" className="block text-error">
          {error}
        </span>
      )}
    </label>
  );
}

/** Why a host draft cannot save while a group save or delete runs. */
export const GROUP_CHANGING = "Group change in progress";

function Form({
  title,
  titleId,
  error,
  failures = 0,
  saving,
  blocked,
  onSubmit,
  onCancel,
  onDelete,
  target,
  deleteNote,
  children,
}: {
  title: string;
  titleId: string;
  error: string | undefined;
  /**
   * Failed saves so far. Each one opens the sections around the first field
   * marked invalid and focuses it.
   */
  failures?: number;
  saving: boolean;
  /** Why Save is off for now, shown beside it; the fields stay editable. */
  blocked?: string;
  onSubmit: (event: FormEvent) => void;
  onCancel: () => void;
  onDelete: (() => Promise<void>) | undefined;
  /** What Delete removes; a confirmation holds only for the target it was given on. */
  target?: string | undefined;
  deleteNote?: string;
  children: ReactNode;
}) {
  // Deleting takes a second click, so a slip of the mouse loses nothing.
  // Both the confirmation and a delete's error name their target: another
  // target starts again from Delete.
  const [confirming, setConfirming] = useState<{ readonly target: string | undefined }>();
  const [deleteError, setDeleteError] = useState<{
    readonly target: string | undefined;
    readonly message: string;
  }>();
  const armed = confirming !== undefined && confirming.target === target;
  const shown =
    (deleteError && deleteError.target === target ? deleteError.message : undefined) ?? error;
  const formRef = useRef<HTMLFormElement>(null);
  const blockedId = useId();
  useEffect(() => {
    if (failures === 0) return;
    const field = formRef.current?.querySelector<HTMLElement>('[aria-invalid="true"]');
    if (!field) return;
    for (let section = field.closest("details"); section;) {
      section.open = true;
      section = section.parentElement?.closest("details") ?? null;
    }
    field.focus();
  }, [failures]);
  return (
    <form ref={formRef} onSubmit={onSubmit} className="p-4">
      <h2 id={titleId} className="mb-3 font-semibold">
        {title}
      </h2>
      {children}
      {shown && (
        <p role="alert" className="mb-3 text-error">
          {shown}
        </p>
      )}
      <div className="modal-footer flex items-center gap-2">
        {onDelete && (
          <button
            type="button"
            onClick={() => {
              if (!armed) {
                setConfirming({ target });
                return;
              }
              const deleting = target;
              onDelete().catch((failure: unknown) =>
                setDeleteError({ target: deleting, message: messageOf(failure) }),
              );
            }}
            title={deleteNote}
            className="btn btn-danger"
          >
            {armed ? "Confirm delete" : "Delete"}
          </button>
        )}
        <span className="flex-1" />
        {blocked && (
          <span id={blockedId} aria-live="polite" className="text-muted">
            {blocked}
          </span>
        )}
        <button type="button" onClick={onCancel} className="btn">
          Cancel
        </button>
        <button
          type="submit"
          disabled={saving || blocked !== undefined}
          {...(blocked ? { "aria-describedby": blockedId } : {})}
          className="btn btn-primary"
        >
          Save
        </button>
      </div>
    </form>
  );
}

/** Most highlight sets one host or group names, as the backend allows. */
const MAX_SETS = 8;

const NONE_INHERITED: readonly InheritedSet[] = [];

/**
 * The highlight sets a host or group names, in precedence order. They add
 * up with its groups', its own first.
 */
export function HighlightFields({
  value,
  sets,
  onChange,
  inherited = NONE_INHERITED,
}: {
  value: readonly string[];
  sets: readonly TriggerSetView[];
  onChange: (value: readonly string[]) => void;
  /** The groups' sets that apply after these, as `inheritedHighlightSets` lists them. */
  inherited?: readonly InheritedSet[];
}) {
  const selectId = useId();
  const inheritedId = useId();
  const byId = new Map(sets.map((s) => [s.id, s]));
  const left = sets.filter((s) => !value.includes(s.id));
  return (
    <details className="disclosure mb-3" open={value.length > 0 || inherited.length > 0}>
      <summary className="cursor-pointer select-none">Highlight sets</summary>
      <div className="mt-2 flex flex-col gap-1">
        {value.length === 0 && (
          <p className="opacity-60">
            Colour what output matches. Sets named here add to those of the groups above.
          </p>
        )}
        <ol aria-label="Highlight sets" className="flex flex-col gap-1">
          {value.map((id, i) => {
            const name = byId.get(id)?.name ?? `${id} (deleted)`;
            return (
              <li key={id} className="flex items-center gap-2">
                <span className="w-5 text-right opacity-60">{i + 1}.</span>
                <span className="min-w-0 flex-1 truncate">{name}</span>
                <button
                  type="button"
                  className="btn btn-ghost btn-xs"
                  aria-label={`Put ${name} first`}
                  disabled={i === 0}
                  onClick={() => onChange([id, ...value.filter((other) => other !== id)])}
                >
                  ↑
                </button>
                <button
                  type="button"
                  className="btn btn-ghost btn-xs"
                  aria-label={`Remove highlight set ${name}`}
                  onClick={() => onChange(value.filter((other) => other !== id))}
                >
                  ×
                </button>
              </li>
            );
          })}
        </ol>
        {left.length > 0 && value.length < MAX_SETS && (
          <label htmlFor={selectId} className="flex items-center gap-2">
            Add
            <select
              id={selectId}
              aria-label="Add a highlight set"
              value=""
              onChange={(e) => {
                if (e.target.value) onChange([...value, e.target.value]);
              }}
              className={FIELD}
            >
              <option value="">Choose a set</option>
              {left.map((s) => (
                <option key={s.id} value={s.id}>
                  {s.name}
                </option>
              ))}
            </select>
          </label>
        )}
        {inherited.length > 0 && (
          <>
            <p id={inheritedId} className="mt-1 text-xs opacity-70">
              Then from the groups
            </p>
            <ul aria-labelledby={inheritedId} className="flex flex-col gap-1 text-xs">
              {inherited.map((set) => (
                <li key={set.id}>
                  {`${byId.get(set.id)?.name ?? `${set.id} (deleted)`} (from ${set.group})`}
                </li>
              ))}
            </ul>
          </>
        )}
      </div>
    </details>
  );
}

/** Most startup snippets a host runs, as the backend allows. */
const MAX_STARTUP = 8;

/** The snippets typed into each new shell on the host, in order. */
export function StartupFields({
  value,
  snippets,
  onChange,
}: {
  value: readonly string[];
  snippets: readonly SnippetView[];
  onChange: (value: readonly string[]) => void;
}) {
  const selectId = useId();
  const byId = new Map(snippets.map((s) => [s.id, s]));
  const left = snippets.filter((s) => !value.includes(s.id));
  return (
    <fieldset className="flex flex-col gap-1 rounded border border-current/15 p-2">
      <legend className="px-1">Startup snippets</legend>
      {value.length === 0 && (
        <p className="opacity-60">Each new shell on this host can start by running snippets.</p>
      )}
      <ol aria-label="Startup snippets" className="flex flex-col gap-1">
        {value.map((id, i) => {
          const name = byId.get(id)?.name ?? `${id} (deleted)`;
          return (
            <li key={id} className="flex items-center gap-2">
              <span className="w-5 text-right opacity-60">{i + 1}.</span>
              <span className="min-w-0 flex-1 truncate">{name}</span>
              <button
                type="button"
                className="btn btn-ghost btn-xs"
                aria-label={`Run ${name} earlier`}
                disabled={i === 0}
                onClick={() => {
                  const next = [...value];
                  [next[i - 1], next[i]] = [id, value[i - 1] ?? id];
                  onChange(next);
                }}
              >
                ↑
              </button>
              <button
                type="button"
                className="btn btn-ghost btn-xs"
                aria-label={`Remove ${name}`}
                onClick={() => onChange(value.filter((other) => other !== id))}
              >
                ×
              </button>
            </li>
          );
        })}
      </ol>
      {left.length > 0 && value.length < MAX_STARTUP && (
        <label htmlFor={selectId} className="flex items-center gap-2">
          Add
          <select
            id={selectId}
            value=""
            onChange={(e) => {
              if (e.target.value) onChange([...value, e.target.value]);
            }}
            className={FIELD}
          >
            <option value="">Choose a snippet</option>
            {left.map((s) => (
              <option key={s.id} value={s.id}>
                {s.folder ? `${s.folder} / ${s.name}` : s.name}
              </option>
            ))}
          </select>
        </label>
      )}
    </fieldset>
  );
}
