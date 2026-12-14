/**
 * @license
 * Copyright 2025 Qwen
 * SPDX-License-Identifier: Apache-2.0
 */

import type { CallToolResult } from '@modelcontextprotocol/sdk/types.js';
import type { NodeReplOutputTag } from './protocol.js';
import { createDebugLogger } from './debug-log.js';
import {
  estimateTextTokenUnits,
  TOKEN_ESTIMATE_UNITS_PER_TOKEN,
} from './tokenizer.js';
import type {
  NodeReplExecOutcome,
  NodeReplImageEvent,
  NodeReplTextEvent,
} from './kernel-manager.js';

export const MAX_MODEL_TEXT_TOKENS = 10_000;
export const MAX_ERROR_CHARS = 16 * 1024;
/** Per-image decoded-byte ceiling. */
export const MAX_MODEL_IMAGE_BYTES = 4 * 1024 * 1024;
/** Aggregate ceilings so one result cannot be tens of MB of JSON on stdout. */
export const MAX_MODEL_IMAGES = 8;
export const MAX_MODEL_IMAGE_TOTAL_BYTES = 8 * 1024 * 1024;
const MAX_MODEL_TEXT_UNITS =
  MAX_MODEL_TEXT_TOKENS * TOKEN_ESTIMATE_UNITS_PER_TOKEN;

const debugLogger = createDebugLogger('NODE_REPL');

const ALLOWED_IMAGE_MIMES = new Set(['image/png', 'image/jpeg', 'image/webp']);

/** MCP content block union we produce (text + image). */
type TextBlock = { type: 'text'; text: string };
type ImageBlock = { type: 'image'; data: string; mimeType: string };
type OutputBlock = TextBlock | ImageBlock;

function sniffMime(bytes: Buffer): string | null {
  if (
    bytes.length >= 8 &&
    bytes[0] === 0x89 &&
    bytes[1] === 0x50 &&
    bytes[2] === 0x4e &&
    bytes[3] === 0x47 &&
    bytes[4] === 0x0d &&
    bytes[5] === 0x0a &&
    bytes[6] === 0x1a &&
    bytes[7] === 0x0a
  ) {
    return 'image/png';
  }
  if (
    bytes.length >= 3 &&
    bytes[0] === 0xff &&
    bytes[1] === 0xd8 &&
    bytes[2] === 0xff
  ) {
    return 'image/jpeg';
  }
  if (
    bytes.length >= 12 &&
    bytes.toString('latin1', 0, 4) === 'RIFF' &&
    bytes.toString('latin1', 8, 12) === 'WEBP'
  ) {
    return 'image/webp';
  }
  return null;
}

function validateImage(
  image: NodeReplImageEvent,
): { ok: true; byteLength: number } | { ok: false; reason: string } {
  if (!ALLOWED_IMAGE_MIMES.has(image.mimeType)) {
    return { ok: false, reason: `unsupported image MIME ${image.mimeType}` };
  }
  if (
    image.data.length === 0 ||
    image.data.length % 4 !== 0 ||
    !/^[A-Za-z0-9+/]*={0,2}$/.test(image.data)
  ) {
    return { ok: false, reason: 'invalid base64 image payload' };
  }
  const bytes = Buffer.from(image.data, 'base64');
  if (bytes.length === 0) return { ok: false, reason: 'empty image payload' };
  if (bytes.length > MAX_MODEL_IMAGE_BYTES) {
    return {
      ok: false,
      reason: `image exceeds ${MAX_MODEL_IMAGE_BYTES} bytes`,
    };
  }
  const sniffed = sniffMime(bytes);
  if (sniffed !== image.mimeType) {
    return {
      ok: false,
      reason: `image bytes are ${sniffed ?? 'unknown'} but declared ${image.mimeType}`,
    };
  }
  return { ok: true, byteLength: bytes.length };
}

function renderText(event: NodeReplTextEvent): string {
  if (event.kind === 'console') {
    const level = event.level ?? 'log';
    const text =
      level === 'log' || level === 'info'
        ? event.text
        : `[${level}] ${event.text}`;
    return text.endsWith('\n') ? text : `${text}\n`;
  }
  if (event.kind === 'stdout' || event.kind === 'stderr') {
    const text = `[${event.kind}] ${event.text}`;
    return text.endsWith('\n') ? text : `${text}\n`;
  }
  return event.text;
}

function capChars(text: string, limit: number): string {
  if (text.length <= limit) return text;
  let end = limit;
  // Never split a surrogate pair.
  const code = text.charCodeAt(end - 1);
  if (end > 0 && code >= 0xd800 && code <= 0xdbff) end--;
  return `${text.slice(0, end)}…`;
}

function takeTextWithinTokenUnits(
  text: string,
  maxUnits: number,
  fromEnd = false,
): { text: string; units: number; complete: boolean } {
  if (maxUnits <= 0 || text.length === 0) {
    return { text: '', units: 0, complete: text.length === 0 };
  }
  const totalUnits = estimateTextTokenUnits(text);
  if (totalUnits <= maxUnits) {
    return { text, units: totalUnits, complete: true };
  }

  let low = 0;
  let high = text.length;
  while (low < high) {
    const middle = Math.ceil((low + high) / 2);
    if (
      estimateTextTokenUnits(
        fromEnd ? text.slice(text.length - middle) : text.slice(0, middle),
      ) <= maxUnits
    ) {
      low = middle;
    } else {
      high = middle - 1;
    }
  }
  let end = fromEnd ? text.length - low : low;
  if (
    low > 0 &&
    low < text.length &&
    text.charCodeAt(end - 1) >= 0xd800 &&
    text.charCodeAt(end - 1) <= 0xdbff &&
    text.charCodeAt(end) >= 0xdc00 &&
    text.charCodeAt(end) <= 0xdfff
  ) {
    end += fromEnd ? 1 : -1;
  }
  const prefix = fromEnd ? text.slice(end) : text.slice(0, end);
  return {
    text: prefix,
    units: estimateTextTokenUnits(prefix),
    complete: false,
  };
}

function capTextToTokenUnits(
  text: string,
  maxUnits: number,
): { text: string; truncated: boolean } {
  const taken = takeTextWithinTokenUnits(text, maxUnits);
  if (taken.complete) return { text: taken.text, truncated: false };
  const ellipsis = '…';
  const ellipsisUnits = estimateTextTokenUnits(ellipsis);
  if (maxUnits < ellipsisUnits) return { text: taken.text, truncated: true };
  const withRoom = takeTextWithinTokenUnits(text, maxUnits - ellipsisUnits);
  return { text: `${withRoom.text}${ellipsis}`, truncated: true };
}

/** Append text to the trailing text block, coalescing consecutive text. */
function pushText(blocks: OutputBlock[], text: string): void {
  if (text.length === 0) return;
  const previous = blocks.at(-1);
  if (previous && previous.type === 'text') {
    previous.text += text;
  } else {
    blocks.push({ type: 'text', text });
  }
}

/**
 * Converts a kernel execution outcome into an MCP CallToolResult:
 * text + image content blocks, with a ~10k-token text budget including image
 * metadata, and base64/MIME image validation. Status is folded
 * into `isError` plus a leading status text block
 * (MCP has no first-class error-type or display/model split).
 */
export function convertOutcomeToMcpResult(
  outcome: NodeReplExecOutcome,
  reportDroppedTags?: (tags: NodeReplOutputTag[]) => void,
  saveOutput?: (parts: string[]) => string | undefined,
): CallToolResult {
  const blocks: OutputBlock[] = [];
  const droppedImagesNotice =
    outcome.imagesDropped > 0
      ? `[${outcome.imagesDropped} image(s) dropped by the raw sanity limit]\n`
      : '';

  let errorText: string | undefined;
  let statusNotice = '';
  if (outcome.status !== 'ok') {
    const error = outcome.error ?? {
      name: 'Error',
      message: `node_repl execution ${outcome.status}`,
    };
    errorText = `${capChars(error.name, 1024)}: ${capChars(error.message, MAX_ERROR_CHARS)}`;
    if (error.code || error.details) {
      errorText = capChars(errorText, 4096);
      if (error.code) errorText += `\nCode: ${capChars(error.code, 256)}`;
      if (error.details)
        errorText += `\nDetails: ${capChars(error.details, 4096)}`;
    }
    if (outcome.status === 'error' && error.stack) {
      errorText += `\n${capChars(error.stack, 2048)}`;
    }
    // Preserve the 5-way status that MCP's boolean isError would otherwise lose.
    statusNotice = `[node_repl ${outcome.status}] ${errorText}\n`;
  }

  const advisory = outcome.advisory;
  const advisoryItems =
    advisory?.items.map(
      (item) =>
        capTextToTokenUnits(item, 300 * TOKEN_ESTIMATE_UNITS_PER_TOKEN).text,
    ) ?? [];
  const advisoryRest =
    advisory && advisory.count > advisoryItems.length
      ? `; and ${advisory.count - advisoryItems.length} more`
      : '';
  const advisoryNotice = advisory
    ? `Sent but not confirmed: ${advisoryItems.join('; ')}${advisoryRest}. Observe before retrying.\n`
    : '';
  const droppedTags = new Map<string, NodeReplOutputTag>();
  const dropTag = (tag?: NodeReplOutputTag) => {
    if (tag) droppedTags.set(tag.app, tag);
  };

  // Select the newest images first. Only retained metadata uses the text budget.
  const selectedImages = new Map<number, ImageBlock | string>();
  let imageCount = 0;
  let imageBytes = 0;
  let imagesOverBudget = 0;
  for (let index = outcome.events.length - 1; index >= 0; index--) {
    const event = outcome.events[index];
    if (event.type !== 'image') continue;
    const verdict = validateImage(event);
    if (!verdict.ok) {
      selectedImages.set(index, `[image rejected: ${verdict.reason}]`);
      dropTag(event.tag);
    } else if (
      imageCount >= MAX_MODEL_IMAGES ||
      imageBytes + verdict.byteLength > MAX_MODEL_IMAGE_TOTAL_BYTES
    ) {
      imagesOverBudget++;
      dropTag(event.tag);
    } else {
      imageCount++;
      imageBytes += verdict.byteLength;
      selectedImages.set(index, {
        type: 'image',
        data: event.data,
        mimeType: event.mimeType,
      });
    }
  }
  const footer = [
    outcome.rawTextTruncated
      ? '[node_repl: output truncated at the raw text limit]\n'
      : '',
    droppedImagesNotice,
    imagesOverBudget
      ? `[${imagesOverBudget} earlier image(s) omitted: image budget exceeded]\n`
      : '',
  ].join('');
  const textBudget =
    MAX_MODEL_TEXT_UNITS - estimateTextTokenUnits(footer ? `\n${footer}` : '');

  // Measure exactly the text that will be emitted, including separators. Image
  // payloads never enter the text stream, even when their metadata is split.
  type Entry = {
    text: string;
    units: number;
    tag?: NodeReplOutputTag;
    image?: ImageBlock;
  };
  function renderBody(summarize: boolean) {
    const entries: Entry[] = [];
    const observations = new Set<string>();
    let units = 0;
    let advisoryCount = 0;
    let previousStructured = false;
    function append(text: string, tag?: NodeReplOutputTag, image?: ImageBlock) {
      const size = estimateTextTokenUnits(text);
      units += size;
      entries.push({ text, units: size, tag, image });
    }
    for (const [index, event] of outcome.events.entries()) {
      let text: string;
      let structured = false;
      if (event.type === 'image') {
        const selected = selectedImages.get(index);
        if (!selected) continue;
        if (typeof selected !== 'string') {
          append(
            event.metadata === undefined
              ? ''
              : `[image metadata] ${event.metadata}\n`,
            event.tag,
            selected,
          );
          previousStructured = false;
          continue;
        }
        text = selected;
      } else {
        if (summarize && event.advisory) continue;
        advisoryCount += event.advisory?.count ?? 0;
        text = renderText(event);
        if (!text) continue;
        structured = Boolean(event.tag || event.advisory);
        if (event.kind === 'write' && !event.advisory && text.length >= 120) {
          if (event.tag) observations.add(text);
          else if (observations.has(text)) continue;
        }
      }
      const previous = entries.at(-1);
      if (
        previous &&
        !previous.image &&
        (previousStructured || structured) &&
        !previous.text.endsWith('\n') &&
        !text.startsWith('\n')
      )
        append('\n');
      append(text, event.tag);
      previousStructured = structured;
    }
    return { entries, units, advisoryCount };
  }

  const statusUnits = estimateTextTokenUnits(statusNotice);
  let body = renderBody(false);
  const summarize =
    advisory &&
    (body.advisoryCount !== advisory.count ||
      outcome.rawTextTruncated ||
      body.units + statusUnits > textBudget);
  if (summarize) body = renderBody(true);
  const summary = summarize ? advisoryNotice : '';
  const available = textBudget - estimateTextTokenUnits(summary);
  const truncateBody = body.units > 0 && body.units + statusUnits > available;
  let middle = '';
  if (truncateBody) {
    const file = saveOutput?.(body.entries.map((entry) => entry.text));
    const marker = '\n[node_repl: middle output omitted at the inline text limit';
    middle = `${marker}]\n`;
    if (file) {
      const withPath = `${marker}; captured text saved to: ${JSON.stringify(file)}]\n`;
      if (estimateTextTokenUnits(withPath) <= available / 2) middle = withPath;
    }
  }
  const remaining = available - estimateTextTokenUnits(middle);
  const status = capTextToTokenUnits(
    statusNotice,
    statusUnits > remaining
      ? remaining - estimateTextTokenUnits('\n')
      : remaining,
  );
  const header = status.truncated ? `${status.text}\n` : status.text;
  pushText(blocks, header + summary);

  // A single omitted interval keeps the opening context and favors the newest
  // text. Walk entries in order so an image never moves or appears twice.
  const bodyBudget = remaining - estimateTextTokenUnits(header);
  const headEnd = truncateBody
    ? Math.floor(bodyBudget * (imageCount ? 0.25 : 0.35))
    : body.units;
  const tailStart = body.units - (bodyBudget - headEnd);
  let offset = 0;
  for (const { text, units, tag, image } of body.entries) {
    const end = offset + units;
    const emitText = (value: string) => {
      if (image && value) blocks.push({ type: 'text', text: value });
      else pushText(blocks, value);
    };
    if (units > 0 && offset < tailStart && end > headEnd) {
      dropTag(tag);
      if (offset < headEnd)
        emitText(takeTextWithinTokenUnits(text, headEnd - offset).text);
      if (middle) {
        pushText(blocks, middle);
        middle = '';
      }
      if (end > tailStart)
        emitText(takeTextWithinTokenUnits(text, end - tailStart, true).text);
    } else {
      emitText(text);
    }
    if (image) blocks.push(image);
    offset = end;
  }
  reportDroppedTags?.([...droppedTags.values()]);
  if (truncateBody || status.truncated || outcome.rawTextTruncated) {
    debugLogger.debug(
      `[node-repl] text truncated (generation=${outcome.stats.generation}, pid=${outcome.stats.pid ?? 'none'}, rawTextTruncated=${outcome.rawTextTruncated})`,
    );
  }
  if (footer) {
    const previous = blocks.at(-1);
    if (previous?.type === 'text' && !previous.text.endsWith('\n'))
      pushText(blocks, '\n');
    pushText(blocks, footer);
  }

  const content: OutputBlock[] =
    blocks.length > 0
      ? blocks
      : [
          {
            type: 'text',
            text: '[node_repl ok — no output; use nodeRepl.write(value) to return a value]',
          },
        ];
  const result: CallToolResult = {
    content: content as CallToolResult['content'],
  };
  if (outcome.status !== 'ok') {
    result.isError = true;
  }
  return result;
}
