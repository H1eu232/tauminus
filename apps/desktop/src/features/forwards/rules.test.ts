// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { ForwardSpec } from "@/ipc/index.ts";

import { describeRule, newRow, opensToNetwork, ruleRow, rulesToSave } from "./rules.ts";

const local: ForwardSpec = {
  id: "pg",
  label: "postgres",
  kind: "local",
  bind: "loopback",
  port: 15432,
  toHost: "db.internal",
  toPort: 5432,
  autoStart: true,
};

describe("rulesToSave", () => {
  it("round-trips a saved rule through its row", () => {
    expect(rulesToSave([ruleRow(local)])).toEqual([local]);
  });

  it("drops the destination of a dynamic rule", () => {
    const row = { ...newRow("dynamic"), label: "socks", toHost: "left over", toPort: "1" };
    expect(rulesToSave([row])).toEqual([
      {
        id: null,
        label: "socks",
        kind: "dynamic",
        bind: "loopback",
        port: 1080,
        toHost: null,
        toPort: null,
        autoStart: false,
      },
    ]);
  });

  it("names the rule and the field that has a problem", () => {
    const good = ruleRow(local);
    expect(rulesToSave([good, { ...good, label: " " }])).toEqual({
      index: 1,
      field: "label",
      message: "Give rule 2 a name",
    });
    expect(rulesToSave([{ ...good, port: "70000" }])).toMatchObject({
      index: 0,
      field: "port",
      message: expect.stringMatching(/^postgres: the listening port/u),
    });
    expect(rulesToSave([{ ...good, port: "-1" }])).toMatchObject({ field: "port" });
    expect(rulesToSave([good, { ...good, bind: " " }])).toMatchObject({ index: 1, field: "bind" });
    expect(rulesToSave([{ ...good, toPort: "0" }])).toMatchObject({
      field: "toPort",
      message: expect.stringMatching(/destination port/u),
    });
    expect(rulesToSave([{ ...good, toHost: "" }])).toMatchObject({
      field: "toHost",
      message: expect.stringMatching(/destination host/u),
    });
    expect(Array.isArray(rulesToSave([{ ...good, port: "0" }]))).toBe(true);
  });

  it("refuses a rule as the backend's parse_rule does, at its field", () => {
    const socks = { ...newRow("dynamic"), label: "proxy" };
    const at = (bind: string) => rulesToSave([socks, { ...socks, bind }]);
    // BindAddress::parse: an IP address or one of its words, never a host name.
    for (const bind of [
      "loopback",
      " localhost ",
      "any",
      "192.168.1.5",
      "::1",
      "::ffff:127.0.0.1",
    ]) {
      expect(Array.isArray(at(bind))).toBe(true);
    }
    for (const bind of [
      "server.example",
      "db.internal",
      "LOCALHOST",
      "01.2.3.4",
      "[::1]",
      "fe80::1%eth0",
    ]) {
      expect(at(bind)).toMatchObject({ index: 1, field: "bind" });
    }
    expect(at("server.example")).toMatchObject({
      message: "proxy: listen on an IP address, as 192.168.1.5, not a host name",
    });
    // Label::parse: at most 128 characters and no control character.
    expect(Array.isArray(rulesToSave([{ ...socks, label: "é".repeat(128) }]))).toBe(true);
    expect(rulesToSave([{ ...socks, label: "a".repeat(129) }])).toMatchObject({ field: "label" });
    expect(rulesToSave([{ ...socks, label: "a\u0007b" }])).toMatchObject({ field: "label" });
    // HostName::parse for the destination.
    const good = ruleRow(local);
    for (const toHost of ["db.internal", "10.0.0.5", "::1", "db_1.lan."]) {
      expect(Array.isArray(rulesToSave([{ ...good, toHost }]))).toBe(true);
    }
    for (const toHost of ["db internal", "-db.lan", "a..b", ":::", "[::1]", "x".repeat(254)]) {
      expect(rulesToSave([good, { ...good, toHost }])).toMatchObject({
        index: 1,
        field: "toHost",
      });
    }
  });

  it("returns a new problem on every call", () => {
    const rows = [{ ...ruleRow(local), label: "" }];
    expect(rulesToSave(rows)).not.toBe(rulesToSave(rows));
  });
});

describe("opensToNetwork", () => {
  it("tells loopback apart from everything else", () => {
    const here = ["loopback", "localhost", "127.0.0.1", "127.5.0.9", "::1", "::ffff:127.0.0.1"];
    expect(here.filter(opensToNetwork)).toEqual([]);
    const open = ["any", "0.0.0.0", "::", "192.168.1.5", "128.0.0.1", "::ffff:10.0.0.1"];
    expect(open.filter(opensToNetwork)).toEqual(open);
  });
});

describe("describeRule", () => {
  it("reads like the ssh flag it stands for", () => {
    expect(describeRule(local)).toBe("localhost:15432 → db.internal:5432 (from the server)");
    expect(describeRule({ ...local, kind: "remote", bind: "any", port: 0 }, 40001)).toBe(
      "*:40001 → db.internal:5432 (from here)",
    );
    expect(describeRule({ ...local, kind: "remote", port: 0 })).toBe(
      "server's localhost:auto → db.internal:5432 (from here)",
    );
    expect(describeRule({ ...local, kind: "dynamic", bind: "::1", port: 1080 })).toBe(
      "SOCKS proxy on [::1]:1080",
    );
  });
});
