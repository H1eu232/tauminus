// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useSyncExternalStore } from "react";

import type { AutomaticInput } from "./auto-input.ts";

export function AutoInputReport({ store }: { store: AutomaticInput }) {
  const reports = useSyncExternalStore(store.subscribe, store.getSnapshot);
  if (!reports.length) return null;
  return (
    <section
      aria-label="Automatic input report"
      className="max-h-32 overflow-auto border-b px-3 py-1 text-sm"
    >
      {reports.map((report) => (
        <div key={report.id} className="flex flex-wrap items-center gap-2">
          <output>
            {report.target} {"\u00b7"} {report.action} {report.outcome}
            {report.count > 1 && " (" + report.count + ")"}
            {report.reason && " \u00b7 " + report.reason}
          </output>
          {report.confirmable && (
            <button className="btn" onClick={() => void store.confirm(report.id)}>
              Confirm and send
            </button>
          )}
          <button
            className="btn"
            aria-label={`Dismiss report for ${report.target}`}
            onClick={() => store.dismiss(report.id)}
          >
            Dismiss
          </button>
        </div>
      ))}
    </section>
  );
}
