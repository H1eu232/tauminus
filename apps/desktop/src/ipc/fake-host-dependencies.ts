// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { HostDependenciesClient, HostDependencyView } from "./host-dependencies.ts";

export const fakeDependencyIds = [
  "tmux",
  "herdr",
  "claude",
  "codex",
  "opencode",
  "gemini",
] as const;

function initial(id: string): HostDependencyView {
  return {
    id,
    status: "unknown",
    version: null,
    availableVersion: null,
    source: null,
    permission: null,
    compatibility: null,
    reason: null,
    instructions: "Check the original installation instructions on this host.",
    checkedMs: null,
    action: null,
  };
}

export class FakeHostDependencies implements HostDependenciesClient {
  readonly saved = new Map<string | null, HostDependencyView[]>();
  get(host: string | null) {
    return Promise.resolve({ rows: this.saved.get(host) ?? fakeDependencyIds.map(initial) });
  }
  async check(host: string | null): ReturnType<HostDependenciesClient["check"]> {
    const { rows } = await this.get(host);
    const next = rows.map((row) =>
      Object.assign(
        {},
        row,
        { checkedMs: Date.now() },
        row.id === "tmux" && row.version === null
          ? {
              status: "updateAvailable" as const,
              version: "3.3a",
              availableVersion: "3.4",
              source: "apt-get",
              permission: "Root or passwordless sudo",
              compatibility: "Meets tmux 3.2 minimum.",
              action: "update" as const,
            }
          : {},
      ),
    );
    this.saved.set(host, next);
    return { rows: next };
  }
  verified(host: string | null, version: string) {
    this.saved.set(
      host,
      (this.saved.get(host) ?? fakeDependencyIds.map(initial)).map((row) =>
        row.id === "tmux"
          ? Object.assign({}, row, {
              version,
              availableVersion: version,
              checkedMs: Date.now(),
              status: "upToDate" as const,
              action: null,
            })
          : row,
      ),
    );
  }
}

export const fakeHostDependencies = new FakeHostDependencies();
