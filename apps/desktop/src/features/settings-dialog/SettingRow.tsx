// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useId, useState } from "react";

import { Button, Select, Switch, TextInput } from "@/design/index.ts";
import type { SelectOption } from "@/design/index.ts";
import { type SettingValue, type SettingView, settingFromSpec } from "@/ipc/index.ts";

import { FONT_FALLBACK } from "./appearance.ts";
import type { Entry } from "./catalog.ts";

const EFFECT: Record<SettingView["apply"], string> = {
  now: "Applies now",
  apply: "Applies after Apply",
  newSessions: "Applies in new sessions",
  reconnect: "Applies after reconnecting",
  restart: "Applies after restarting Tauminus",
};

/** Where the shown value comes from, in words (spec 22.2-R3). */
export function sourceNote(view: SettingView, hostName: string | undefined): string {
  if (hostName !== undefined) {
    if (view.source === "host") return `Overridden for ${hostName}`;
    return view.source === "default" ? "Inherited from App (default)" : "Inherited from App";
  }
  if (view.source === "default") return "Default";
  return view.source === "device" ? "Set on this device" : "Set in App";
}

export interface RowProps {
  entry: Entry;
  /** `undefined` when the store has no such setting. */
  view: SettingView | undefined;
  /** The scope's host, when the scope is Host. */
  host: { id: string; name: string } | undefined;
  /** The value typed and not applied yet. */
  pending: SettingValue | undefined;
  error: string | undefined;
  fontAvailable: (family: string) => boolean;
  onChange: (value: SettingValue) => void;
  onOverride: () => void;
  onUseApp: () => void;
}

/** One setting: label, description, control, and what it says about its value. */
export function SettingRow({
  entry,
  view,
  host,
  pending,
  error,
  fontAvailable,
  onChange,
  onOverride,
  onUseApp,
}: RowProps) {
  const controlId = useId();
  const noteId = useId();
  if (!view) {
    return (
      <div className="tm-set-row">
        <div className="tm-set-text">
          <span className="tm-set-label">{entry.label}</span>
          <p className="tm-set-desc">{entry.description}</p>
          <p className="tm-set-meta">This build does not have this setting.</p>
        </div>
      </div>
    );
  }
  const current = settingFromSpec(view.value);
  const shown = pending ?? current;
  const inherited = host !== undefined && view.source !== "host";
  const lockReason = inherited ? "Inherited from App. Choose Override to change it." : undefined;
  const missing =
    entry.font && typeof shown === "string" && !fontAvailable(shown) ? shown : undefined;
  const control = (() => {
    const kind = view.kind;
    if (kind.type === "bool") {
      return (
        <Switch
          id={controlId}
          checked={shown === true}
          disabled={inherited}
          {...(lockReason ? { reason: lockReason } : {})}
          onChange={onChange}
        />
      );
    }
    if (kind.type === "choice") {
      const options: SelectOption[] = kind.options.map((value) => {
        const reason = entry.unavailableOptions?.[value];
        const base = entry.optionLabels?.[value] ?? value;
        const label = entry.font && !fontAvailable(value) ? `${base} (not installed)` : base;
        return { value, label, ...(reason ? { disabled: true, reason } : {}) };
      });
      return (
        <Select
          id={controlId}
          value={String(shown)}
          options={options}
          disabled={inherited}
          {...(lockReason ? { reason: lockReason } : {})}
          aria-describedby={noteId}
          onChange={onChange}
        />
      );
    }
    return (
      <TextControl
        id={controlId}
        describedBy={noteId}
        kind={kind}
        value={shown}
        unit={entry.unit}
        validateText={entry.validateText}
        disabled={inherited}
        onChange={onChange}
      />
    );
  })();
  return (
    <div className="tm-set-row" data-inherited={inherited || undefined}>
      <div className="tm-set-text">
        <label htmlFor={controlId} className="tm-set-label">
          {entry.label}
        </label>
        <p className="tm-set-desc">{entry.description}</p>
        <p id={noteId} className="tm-set-meta">
          <span>{sourceNote(view, host?.name)}</span>
          <span>{view.device ? "This device only" : "Synced"}</span>
          <span>{EFFECT[view.apply]}</span>
          {pending !== undefined ? <span className="tm-set-pending">Not applied yet</span> : null}
          {missing ? (
            <span className="tm-set-warn">
              Not installed on this device. Showing {entry.fontFallback ?? FONT_FALLBACK}.
            </span>
          ) : null}
        </p>
        {error ? (
          <p className="tm-set-error" role="alert">
            {error}
          </p>
        ) : null}
      </div>
      <div className="tm-set-ctl">
        {control}
        {host ? (
          inherited ? (
            <Button size="sm" onClick={onOverride}>
              Override for {host.name}
            </Button>
          ) : (
            <Button size="sm" onClick={onUseApp}>
              Use app value
            </Button>
          )
        ) : null}
      </div>
    </div>
  );
}

function TextControl({
  id,
  describedBy,
  kind,
  validateText,
  value,
  unit,
  disabled,
  onChange,
}: {
  id: string;
  describedBy: string;
  validateText: Entry["validateText"];
  kind: Extract<SettingView["kind"], { type: "int" | "text" }>;
  value: SettingValue;
  unit: string | undefined;
  disabled: boolean;
  onChange: (value: SettingValue) => void;
}) {
  // The text typed while it is not a valid value. Otherwise the value shows.
  const [draft, setDraft] = useState<string>();
  const errorId = `${id}-error`;
  const validate = (text: string) => problem(kind, text) ?? validateText?.(text);
  const invalid = draft === undefined ? undefined : validate(draft);
  return (
    <span className="tm-set-num">
      <TextInput
        id={id}
        value={draft ?? String(value)}
        disabled={disabled}
        inputMode={kind.type === "int" ? "numeric" : undefined}
        aria-describedby={invalid ? `${describedBy} ${errorId}` : describedBy}
        aria-invalid={invalid ? true : undefined}
        onBlur={() => setDraft(undefined)}
        onChange={(e) => {
          const text = e.currentTarget.value;
          if (validate(text)) {
            setDraft(text);
            return;
          }
          setDraft(undefined);
          onChange(kind.type === "int" ? Number(text) : text);
        }}
      />
      {unit ? <span>{unit}</span> : null}
      {invalid ? (
        <span id={errorId} className="tm-set-error" role="alert">
          {invalid}
        </span>
      ) : null}
    </span>
  );
}

/** Why `text` is not a value of the setting, or `undefined` when it is one. */
function problem(
  kind: Extract<SettingView["kind"], { type: "int" | "text" }>,
  text: string,
): string | undefined {
  if (kind.type === "text") {
    return new TextEncoder().encode(text).length > kind.max
      ? `Use at most ${kind.max} bytes.`
      : undefined;
  }
  const n = Number(text);
  const ok =
    /^\s*[+-]?\d+\s*$/u.test(text) && Number.isSafeInteger(n) && n >= kind.min && n <= kind.max;
  return ok ? undefined : `Enter a whole number from ${kind.min} to ${kind.max}.`;
}
