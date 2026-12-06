// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/** Each value is passed as a literal argument, including spaces and empty strings. */
export function parseAgentArguments(text: string): string[] | undefined {
  if (text === "") return [];
  let value: unknown;
  try {
    value = JSON.parse(text);
  } catch {
    return undefined;
  }
  if (!Array.isArray(value) || value.length > 64) return undefined;
  const args: string[] = [];
  let bytes = 0;
  const encoder = new TextEncoder();
  for (const item of value) {
    if (typeof item !== "string" || item.includes("\0") || /[\uD800-\uDFFF]/u.test(item))
      return undefined;
    bytes += encoder.encode(item).length;
    if (bytes > 8192) return undefined;
    args.push(item);
  }
  return args;
}
