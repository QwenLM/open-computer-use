/**
 * @license
 * Copyright 2026 Qwen Team
 * SPDX-License-Identifier: Apache-2.0
 */

import type { Locator, Page } from 'playwright-core';

import { BrowserRuntimeError } from '../core/errors.js';
import { SNAPSHOT_REF_PATTERN } from '../core/primitives.js';
import type { TabState } from './runtime-state.js';

const MASKED_VALUE = '••••••••';
const MASKABLE_INPUT_ROLES = new Set([
  'textbox',
  'searchbox',
  'combobox',
  'spinbutton',
]);
const BLOCK_SCALAR_HEADER = /^[|>](?:[1-9][+-]?|[+-]?[1-9]?)$/;

export async function snapshotTab(tab: TabState): Promise<string> {
  const raw = await tab.page.ariaSnapshot({ mode: 'ai' });
  const redacted = await redactMaskedValues(tab.page, raw);
  const text = truncateLines(redacted, 20_000);
  // Playwright re-issues e1…eN from zero on every new document, so a ref is
  // valid only while the snapshot that emitted it is current. Record what
  // the returned (post-truncation) text actually carries; the session's
  // main-frame navigation observer clears the set.
  tab.snapshotRefs = collectRefs(text);
  return text;
}

export async function snapshotRefLocator(
  tab: TabState,
  ref: string,
): Promise<Locator> {
  if (!SNAPSHOT_REF_PATTERN.test(ref) || tab.snapshotRefs?.has(ref) !== true)
    throw invalidRef(ref);
  const locator = tab.page.locator(`aria-ref=${ref}`);
  if ((await locator.count()) !== 1) throw invalidRef(ref);
  return locator;
}

function invalidRef(ref: string): BrowserRuntimeError {
  return new BrowserRuntimeError(
    'INVALID_LOCATOR',
    `Snapshot ref ${ref} is stale or unknown; take a new domSnapshot`,
  );
}

function collectRefs(text: string): ReadonlySet<string> {
  const refs = new Set<string>();
  for (const match of text.matchAll(/\[ref=([^\s\]]+)\]/g)) {
    const ref = match[1];
    if (ref !== undefined && SNAPSHOT_REF_PATTERN.test(ref)) refs.add(ref);
  }
  return refs;
}

function truncateLines(text: string, maxChars: number): string {
  if (text.length <= maxChars) return text;
  const marker = `[truncated: snapshot exceeded ${maxChars} characters]`;
  const lines: string[] = [];
  let chars = marker.length + 1;
  let truncated = false;
  for (const line of text.split('\n')) {
    // Skip a line that does not fit instead of stopping: one long node must
    // not discard every ref that follows it.
    if (chars + line.length + 1 > maxChars) {
      truncated = true;
      continue;
    }
    lines.push(line);
    chars += line.length + 1;
  }
  if (truncated) lines.push(marker);
  return lines.join('\n');
}

interface ParsedSnapshotLine {
  indent: number;
  prefix: string;
  rawKey: string;
  unquotedKey: string;
  hasColon: boolean;
  value: string;
  role: string;
  ref: string | undefined;
}

async function redactMaskedValues(page: Page, raw: string): Promise<string> {
  const lines = raw.split('\n');
  const parsed = parseSnapshotLines(lines);
  const candidateRefs = collectMaskedCandidateRefs(lines, parsed);
  if (candidateRefs.size === 0) return raw;

  const maskedRefs = await findMaskedRefs(page, candidateRefs);
  if (maskedRefs.size === 0) return raw;

  const out: string[] = [];
  let activeMaskedIndent: number | null = null;
  let skipScalarIndent: number | null = null;

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i]!;
    const indent = leadingSpaces(line);
    if (skipScalarIndent !== null) {
      if (line.trim() === '' || indent > skipScalarIndent) continue;
      skipScalarIndent = null;
    }
    if (
      activeMaskedIndent !== null &&
      line.trim() !== '' &&
      indent <= activeMaskedIndent
    ) {
      activeMaskedIndent = null;
    }

    const node = parsed[i];
    if (
      node !== null &&
      node !== undefined &&
      node.ref !== undefined &&
      maskedRefs.has(node.ref) &&
      node.hasColon
    ) {
      if (node.value.length > 0) {
        out.push(`${node.prefix}${node.rawKey}: ${MASKED_VALUE}`);
        if (BLOCK_SCALAR_HEADER.test(node.value)) {
          skipScalarIndent = node.indent;
        }
      } else {
        out.push(line);
        activeMaskedIndent = node.indent;
      }
      continue;
    }

    if (
      activeMaskedIndent !== null &&
      node !== null &&
      node !== undefined &&
      node.unquotedKey === 'text' &&
      node.hasColon
    ) {
      out.push(`${node.prefix}${node.rawKey}: ${MASKED_VALUE}`);
      if (BLOCK_SCALAR_HEADER.test(node.value)) {
        skipScalarIndent = node.indent;
      }
      continue;
    }

    out.push(line);
  }

  return out.join('\n');
}

function parseSnapshotLines(
  lines: readonly string[],
): (ParsedSnapshotLine | null)[] {
  const result: (ParsedSnapshotLine | null)[] = new Array(lines.length).fill(
    null,
  );
  let inBlockScalarIndent: number | null = null;

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i]!;
    if (inBlockScalarIndent !== null) {
      if (line.trim() === '' || leadingSpaces(line) > inBlockScalarIndent) {
        continue;
      }
      inBlockScalarIndent = null;
    }
    const parsed = parseSnapshotNodeLine(line);
    result[i] = parsed;
    if (parsed !== null && BLOCK_SCALAR_HEADER.test(parsed.value)) {
      inBlockScalarIndent = parsed.indent;
    }
  }
  return result;
}

function collectMaskedCandidateRefs(
  lines: readonly string[],
  parsed: readonly (ParsedSnapshotLine | null)[],
): Set<string> {
  const candidates = new Set<string>();
  for (let i = 0; i < parsed.length; i++) {
    const node = parsed[i];
    if (
      node === null ||
      node === undefined ||
      node.ref === undefined ||
      !node.hasColon ||
      !MASKABLE_INPUT_ROLES.has(node.role)
    ) {
      continue;
    }
    if (node.value.length > 0) {
      candidates.add(node.ref);
      continue;
    }
    // Block node (e.g. an input with /placeholder prop and a child `- text:`):
    // only inspect when a child text line actually carries a value.
    for (let j = i + 1; j < parsed.length; j++) {
      const child = parsed[j];
      if (child === null || child === undefined) {
        const rawChild = lines[j]!;
        if (rawChild.trim() !== '' && leadingSpaces(rawChild) <= node.indent) {
          break;
        }
        continue;
      }
      if (child.indent <= node.indent) break;
      if (child.unquotedKey === 'text' && child.hasColon) {
        candidates.add(node.ref);
        break;
      }
    }
  }
  return candidates;
}

async function findMaskedRefs(
  page: Page,
  candidateRefs: ReadonlySet<string>,
): Promise<ReadonlySet<string>> {
  const entries = await Promise.all(
    [...candidateRefs].map(
      async (ref): Promise<readonly [string, boolean]> => [
        ref,
        await isMaskedElement(page, ref),
      ],
    ),
  );
  const masked = new Set<string>();
  for (const [ref, isMasked] of entries) {
    if (isMasked) masked.add(ref);
  }
  return masked;
}

async function isMaskedElement(page: Page, ref: string): Promise<boolean> {
  const locator = page.locator(`aria-ref=${ref}`);
  if (typeof locator.evaluateAll !== 'function') return false;
  try {
    return await locator.evaluateAll((elements) =>
      elements.some((el) => {
        if (
          el.tagName.toUpperCase() === 'INPUT' &&
          ((el as { type?: string }).type?.toLowerCase() === 'password' ||
            el.getAttribute('type')?.toLowerCase() === 'password')
        ) {
          return true;
        }
        const style = el.ownerDocument?.defaultView?.getComputedStyle(el);
        const security =
          style?.getPropertyValue('-webkit-text-security')?.trim() ||
          style?.getPropertyValue('text-security')?.trim();
        return Boolean(security && security !== 'none');
      }),
    );
  } catch {
    // Fail closed so transient frame/context churn cannot expose a password.
    return true;
  }
}

function parseSnapshotNodeLine(line: string): ParsedSnapshotLine | null {
  const match = /^(\s*-\s+)(.*)$/.exec(line);
  if (match === null) return null;
  const prefix = match[1]!;
  const rest = match[2]!;
  const indent = leadingSpaces(line);

  let rawKey: string;
  let unquotedKey: string;
  let hasColon = false;
  let value = '';

  if (rest.startsWith("'")) {
    let end = -1;
    for (let i = 1; i < rest.length; i++) {
      if (rest[i] === "'") {
        if (rest[i + 1] === "'") {
          i++;
        } else {
          end = i;
          break;
        }
      }
    }
    if (end === -1) return null;
    rawKey = rest.slice(0, end + 1);
    unquotedKey = rest.slice(1, end).replace(/''/g, "'");
    const after = rest.slice(end + 1);
    if (after === ':') {
      hasColon = true;
    } else if (after.startsWith(': ')) {
      hasColon = true;
      value = after.slice(2);
    } else if (after !== '') {
      return null;
    }
  } else {
    let colonIndex = -1;
    let inDoubleQuote = false;
    for (let i = 0; i < rest.length; i++) {
      const ch = rest[i];
      if (inDoubleQuote) {
        if (ch === '\\') {
          i++;
        } else if (ch === '"') {
          inDoubleQuote = false;
        }
        continue;
      }
      if (ch === '"') {
        inDoubleQuote = true;
      } else if (ch === ':' && (i === rest.length - 1 || rest[i + 1] === ' ')) {
        colonIndex = i;
        break;
      }
    }
    if (colonIndex === -1) {
      rawKey = rest;
      unquotedKey = rest;
    } else {
      rawKey = rest.slice(0, colonIndex);
      unquotedKey = rawKey;
      hasColon = true;
      value = colonIndex + 1 === rest.length ? '' : rest.slice(colonIndex + 2);
    }
  }

  const { role, ref } = extractRoleAndRef(unquotedKey);
  return { indent, prefix, rawKey, unquotedKey, hasColon, value, role, ref };
}

function extractRoleAndRef(unquotedKey: string): {
  role: string;
  ref: string | undefined;
} {
  let i = 0;
  while (i < unquotedKey.length && !/\s/.test(unquotedKey[i]!)) i++;
  const role = unquotedKey.slice(0, i);

  while (i < unquotedKey.length && unquotedKey[i] === ' ') i++;
  if (unquotedKey[i] === '"') {
    i++;
    while (i < unquotedKey.length) {
      if (unquotedKey[i] === '\\') {
        i += 2;
      } else if (unquotedKey[i] === '"') {
        i++;
        break;
      } else {
        i++;
      }
    }
  }

  const attrs = unquotedKey.slice(i);
  const refMatch = /\[ref=([^\s\]]+)\]/.exec(attrs);
  const candidate = refMatch?.[1];
  const ref =
    candidate !== undefined && SNAPSHOT_REF_PATTERN.test(candidate)
      ? candidate
      : undefined;
  return { role, ref };
}

function leadingSpaces(line: string): number {
  let count = 0;
  while (count < line.length && line[count] === ' ') count++;
  return count;
}
