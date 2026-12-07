// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useId, useState } from "react";
import type { ForwardSpec, ProjectView } from "@/ipc/index.ts";
import { newRow, ruleRow, rulesToSave, isKind, opensToNetwork } from "./rules.ts";
import { validPort } from "./tunnels.ts";

export function TunnelForm({
  rule,
  projects,
  owner,
  save,
  cancel,
  onDirty,
}: {
  rule: ForwardSpec | undefined;
  projects: readonly ProjectView[];
  owner: string;
  save: (rule: ForwardSpec) => Promise<void>;
  cancel: () => void;
  onDirty: () => void;
}) {
  const [row, setRow] = useState(() => (rule ? ruleRow(rule) : newRow("local")));
  const [target, setTarget] = useState(() =>
    rule?.toHost
      ? (rule.toHost.includes(":") ? "[" + rule.toHost + "]" : rule.toHost) + ":" + rule.toPort
      : "",
  );
  const [project, setProject] = useState(rule?.project ?? "");
  const [errors, setErrors] = useState<Record<string, string>>({});
  const [busy, setBusy] = useState(false);
  const prefix = useId();
  const problem = (key: string) =>
    errors[key] && (
      <small id={prefix + key} role="alert">
        {errors[key]}
      </small>
    );
  const aria = (key: string) =>
    errors[key] ? { "aria-invalid": true as const, "aria-describedby": prefix + key } : {};
  async function submit() {
    if (busy) return;
    const problems: Record<string, string> = {};
    const parsed = /^(?:\[([^\]]+)\]|([^:\s]+)):(\d{1,5})$/.exec(target.trim());
    const parsedRow = {
      ...row,
      toHost: parsed?.[1] ?? parsed?.[2] ?? "",
      toPort: parsed?.[3] ?? "",
    };
    if (!row.label.trim()) problems["label"] = "Name the tunnel";
    if (!validPort(row.port) && !(rule?.port === 0 && row.port === "0"))
      problems["port"] = "Port must be 1 to 65535";
    if (row.kind !== "dynamic" && (!parsed || !validPort(parsedRow.toPort)))
      problems["target"] = "Use host:port";
    const checked = rulesToSave([parsedRow]);
    if (!Array.isArray(checked)) {
      const key =
        checked.field === "toHost" || checked.field === "toPort" ? "target" : checked.field;
      problems[key] ??= key === "target" ? "Use host:port" : checked.message;
    }
    setErrors(problems);
    if (Object.keys(problems).length || !Array.isArray(checked) || !checked[0]) return;
    setBusy(true);
    try {
      await save({ ...checked[0], project: project || null });
    } catch (error) {
      setErrors({ save: error instanceof Error ? error.message : String(error) });
    } finally {
      setBusy(false);
    }
  }
  return (
    <form
      onChange={onDirty}
      aria-label={rule ? "Edit tunnel" : "New tunnel"}
      className="tm-tunnel-form"
      onSubmit={(e) => {
        e.preventDefault();
        void submit();
      }}
    >
      <h3>{rule ? "Edit tunnel" : "New tunnel"}</h3>
      <p>{owner}</p>
      <label>
        Name
        <input
          className="field"
          disabled={busy}
          value={row.label}
          {...aria("label")}
          onChange={(e) => setRow({ ...row, label: e.target.value })}
        />
        {problem("label")}
      </label>
      <label>
        Type
        <select
          className="field"
          disabled={busy}
          value={row.kind}
          onChange={(e) => {
            if (isKind(e.target.value)) setRow({ ...row, kind: e.target.value });
          }}
        >
          <option value="local">Local</option>
          <option value="remote">Remote</option>
          <option value="dynamic">Dynamic</option>
        </select>
      </label>
      <label>
        Bind address
        <input
          className="field"
          disabled={busy}
          value={row.bind}
          {...aria("bind")}
          onChange={(e) => setRow({ ...row, bind: e.target.value })}
        />
        {problem("bind")}
      </label>
      <label>
        Listen port
        <input
          className="field"
          disabled={busy}
          inputMode="numeric"
          value={row.port}
          {...aria("port")}
          onChange={(e) => setRow({ ...row, port: e.target.value })}
        />
        {problem("port")}
      </label>
      {row.kind !== "dynamic" && (
        <label>
          Target
          <input
            className="field"
            disabled={busy}
            value={target}
            {...aria("target")}
            placeholder="localhost:3000"
            onChange={(e) => setTarget(e.target.value)}
          />
          {problem("target")}
        </label>
      )}
      <label>
        Project
        <select
          className="field"
          disabled={busy}
          value={project}
          onChange={(e) => setProject(e.target.value)}
        >
          <option value="">No project</option>
          {project && !projects.some((item) => item.id === project) && (
            <option value={project} disabled>
              Project unavailable
            </option>
          )}
          {projects.map((p) => (
            <option key={p.id} value={p.id}>
              {p.name}
            </option>
          ))}
        </select>
      </label>
      <label>
        <input
          type="checkbox"
          disabled={busy}
          checked={row.autoStart}
          onChange={(e) => setRow({ ...row, autoStart: e.target.checked })}
        />{" "}
        Start on connect
      </label>
      {opensToNetwork(row.bind) && <p>Other machines on the network can use this tunnel.</p>}
      {problem("save")}
      <div className="flex gap-2">
        <button className="btn" type="button" disabled={busy} onClick={cancel}>
          Cancel
        </button>
        <button className="btn btn-primary" disabled={busy}>
          {busy ? "Saving tunnel…" : "Save"}
        </button>
      </div>
    </form>
  );
}
