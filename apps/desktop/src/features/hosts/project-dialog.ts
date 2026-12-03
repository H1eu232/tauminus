// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The rules of the project dialog that need no React: the name a folder
// gives a project, the family a typed path is written in, and the words the
// path field shows for each verdict of the backend's check.

import type { FamilyView, PathCheckView, PathReason } from "@/ipc/index.ts";

/** The longest project name, in characters, as the backend's MAX_LABEL. */
export const MAX_NAME = 128;

/** How long typing pauses before the path is checked, in ms. */
export const CHECK_DELAY_MS = 300;

/**
 * The name the backend gives a folder when the user gives none: its last
 * name after `.` and `..` are resolved, or the root's text at a root, cut to
 * 128 characters. O(path length).
 */
export function projectNameFrom(path: string, family: FamilyView): string {
  const text = path.trim();
  if (!text) return "";
  const parts = text.split(family === "windows" ? /[\\/]/u : /\//u);
  const unc = family === "windows" && /^[\\/]{2}[^\\/]/u.test(text);
  const fixed = unc ? 4 : family === "windows" && /^[A-Za-z]:$/u.test(parts[0] ?? "") ? 1 : 0;
  const root = parts.slice(0, fixed);
  const kept: string[] = [];
  for (const part of parts.slice(fixed)) {
    if (part === "" || part === ".") continue;
    if (part === "..") kept.pop();
    else kept.push(part);
  }
  const last = kept.at(-1);
  if (last !== undefined) return Array.from(last).slice(0, MAX_NAME).join("");
  if (unc) return `\\\\${root.slice(2).join("\\")}`;
  if (fixed === 1) return `${root[0]?.toUpperCase() ?? ""}\\`;
  return family === "windows" ? "\\" : "/";
}

/**
 * The family a typed path is written in when the host's is not known yet:
 * a drive letter or a share is Windows, anything else POSIX.
 */
export function familyOfText(path: string): FamilyView {
  return /^(?:[A-Za-z]:[\\/]?|[\\/]{2}[^\\/])/u.test(path.trim()) ? "windows" : "posix";
}

/**
 * The folder that holds a path the host wrote (separators kept, no trailing
 * one), or `null` at a root. Lexical, as the backend's `HostPath::parent`.
 */
export function parentOf(path: string, family: FamilyView): string | null {
  if (family === "posix") {
    if (path === "/" || !path.startsWith("/")) return null;
    const at = path.lastIndexOf("/");
    return at === 0 ? "/" : path.slice(0, at);
  }
  const at = Math.max(path.lastIndexOf("\\"), path.lastIndexOf("/"));
  if (at < 0) return null;
  const head = path.slice(0, at);
  if (/^[A-Za-z]:$/u.test(head)) return path.length > at + 1 ? `${head}\\` : null;
  // A share's root is `\\server\share`: nothing above it can be opened.
  if (/^[\\/]{2}[^\\/]+$/u.test(head)) return null;
  return head;
}

/** An example of a full path, in the host's own form. */
export function examplePath(family: FamilyView): string {
  return family === "windows" ? "C:\\work\\app" : "/srv/app";
}

function invalidWords(reason: PathReason, message: string, family: FamilyView): string {
  switch (reason) {
    case "empty":
      return "Enter a folder path";
    case "notAbsolute":
      return `Use a full path such as ${examplePath(family)}`;
    default:
      return message;
  }
}

/** What the path field shows for a verdict: an error, or the hint of a good folder. */
export type FieldWords =
  | { readonly kind: "ok"; readonly hint: string }
  | { readonly kind: "error"; readonly error: string }
  | { readonly kind: "taken"; readonly error: string; readonly project: string };

/** The words of a verdict for a folder of `host` (its label), in `family`. */
export function checkWords(view: PathCheckView, host: string, family: FamilyView): FieldWords {
  switch (view.kind) {
    case "ok":
      return { kind: "ok", hint: `Folder found on ${host} and readable` };
    case "invalid":
      return { kind: "error", error: invalidWords(view.reason, view.message, family) };
    case "taken":
      return {
        kind: "taken",
        error: `${view.project.name} already uses this folder on ${host}`,
        project: view.project.id,
      };
    case "problem":
      if (view.problem.kind === "unreachable") {
        return {
          kind: "error",
          error: `Cannot check the folder: ${host} is not connected (${view.problem.message})`,
        };
      }
      if (view.problem.kind === "timedOut") {
        return {
          kind: "error",
          error: `Cannot check the folder: ${host} did not answer in time. Edit the path to try again`,
        };
      }
      return { kind: "error", error: view.problem.message };
    default:
      return { kind: "error", error: "The folder could not be checked" };
  }
}

/**
 * Whether a character changes how the text around it reads without showing
 * itself: C0 and C1 controls, bidi marks, embeddings, overrides and
 * isolates, line and paragraph separators, and zero-width characters.
 */
function hidden(code: number): boolean {
  return (
    code <= 0x1f ||
    (code >= 0x7f && code <= 0x9f) ||
    code === 0x61c ||
    (code >= 0x200b && code <= 0x200f) ||
    (code >= 0x2028 && code <= 0x202e) ||
    (code >= 0x2060 && code <= 0x2069) ||
    code === 0xfeff ||
    (code >= 0xfff9 && code <= 0xfffb)
  );
}

/**
 * A name the host wrote, as the dialog shows it: each hidden character
 * becomes visible text such as `\u{202E}`, so a name cannot reverse,
 * hide or break the text around it. Other text is kept. O(length).
 */
export function displayName(text: string): string {
  let out = "";
  let changed = false;
  for (const char of text) {
    const code = char.codePointAt(0) ?? 0;
    if (hidden(code)) {
      out += `\\u{${code.toString(16).toUpperCase().padStart(4, "0")}}`;
      changed = true;
    } else {
      out += char;
    }
  }
  return changed ? out : text;
}

/** The note under the folder list for links a listing left unfollowed. */
export function skippedLinksWords(count: number): string | null {
  if (count <= 0) return null;
  const links = count === 1 ? "1 link was" : `${count.toLocaleString("en-US")} links were`;
  return `${links} not followed. Type the path to use one.`;
}
