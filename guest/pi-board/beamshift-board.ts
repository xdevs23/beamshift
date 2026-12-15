// SPDX-License-Identifier: AGPL-3.0-only

import * as fs from "node:fs";
import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import { Box, Text } from "@earendil-works/pi-tui";

const DEFAULT_EVENTS_DIR = "/run/beamshift-board-events";
const EVENTS_DIR_ENV_VAR = "BEAMSHIFT_BOARD_EVENTS_DIR";
const HEAD_FILE_NAME = "head.json";
const EVENTS_FILE_NAME = "events.ndjson";
const CUSTOM_TYPE = "beamshift-board";
const CURSOR_ENTRY_TYPE = "beamshift-board-cursor";
const MAX_NOTIFICATION_CHARS = 8000;

interface BoardBatch {
  readonly nextCursor: number;
  readonly eventCount: number;
  readonly text: string;
}

interface BoardMessageDetails {
  readonly cursor: number;
  readonly count: number;
}

interface CursorEntryData {
  readonly cursor: number;
}

interface EventsPaths {
  readonly dir: string;
  readonly headPath: string;
  readonly eventsPath: string;
}

function resolveEventsPaths(): EventsPaths {
  const envDir = process.env[EVENTS_DIR_ENV_VAR];
  const dir =
    typeof envDir === "string" && envDir.trim().length > 0
      ? envDir.trim().replace(/\/+$/u, "")
      : DEFAULT_EVENTS_DIR;
  return {
    dir,
    headPath: `${dir}/${HEAD_FILE_NAME}`,
    eventsPath: `${dir}/${EVENTS_FILE_NAME}`,
  };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function readOptionalFileSync(path: string): string | undefined {
  try {
    return fs.readFileSync(path, "utf8");
  } catch {
    return undefined;
  }
}

function parseJsonSafe(raw: string): unknown {
  try {
    return JSON.parse(raw);
  } catch {
    return undefined;
  }
}

function parseHeadCursor(raw: string): number | undefined {
  const parsed = parseJsonSafe(raw);
  if (!isRecord(parsed)) {
    return undefined;
  }
  const cursor = parsed.cursor;
  return typeof cursor === "number" && Number.isFinite(cursor) ? cursor : undefined;
}

function parseBatchLine(line: string): BoardBatch | undefined {
  const trimmed = line.trim();
  if (trimmed.length === 0) {
    return undefined;
  }
  const parsed = parseJsonSafe(trimmed);
  if (!isRecord(parsed)) {
    return undefined;
  }
  const nextCursor = parsed.next_cursor;
  const events = parsed.events;
  const markdown = parsed.formatted_markdown;
  const summary = parsed.summary;
  if (
    typeof nextCursor !== "number" ||
    !Number.isFinite(nextCursor) ||
    !Array.isArray(events) ||
    events.length === 0
  ) {
    return undefined;
  }
  const mdText = typeof markdown === "string" ? markdown.trim() : "";
  const summaryText = typeof summary === "string" ? summary.trim() : "";
  const text = mdText.length > 0 ? mdText : summaryText;
  if (text.length === 0) {
    return undefined;
  }
  return {
    nextCursor,
    eventCount: events.length,
    text,
  };
}

function readHeadCursorFast(paths: EventsPaths): number | undefined {
  const headText = readOptionalFileSync(paths.headPath);
  if (headText === undefined) {
    return undefined;
  }
  return parseHeadCursor(headText);
}

function readHeadCursor(paths: EventsPaths): number {
  const fast = readHeadCursorFast(paths);
  if (fast !== undefined) {
    return fast;
  }
  const eventsText = readOptionalFileSync(paths.eventsPath);
  if (eventsText === undefined) {
    return 0;
  }
  let maxCursor = 0;
  for (const line of eventsText.split("\n")) {
    const batch = parseBatchLine(line);
    if (batch !== undefined && batch.nextCursor > maxCursor) {
      maxCursor = batch.nextCursor;
    }
  }
  return maxCursor;
}

function readUnseenBatches(
  paths: EventsPaths,
  afterCursor: number,
): { readonly batches: readonly BoardBatch[]; readonly resetCursor: number | undefined } {
  const headCursor = readHeadCursorFast(paths);
  if (headCursor !== undefined) {
    if (headCursor < afterCursor) {
      return { batches: [], resetCursor: headCursor };
    }
    if (headCursor <= afterCursor) {
      return { batches: [], resetCursor: undefined };
    }
  }

  const raw = readOptionalFileSync(paths.eventsPath);
  if (raw === undefined) {
    return { batches: [], resetCursor: undefined };
  }
  const batches: BoardBatch[] = [];
  for (const line of raw.split("\n")) {
    const batch = parseBatchLine(line);
    if (batch !== undefined && batch.nextCursor > afterCursor) {
      batches.push(batch);
    }
  }
  return { batches, resetCursor: undefined };
}

function formatNotification(
  batches: readonly BoardBatch[],
  seenCursor: number,
): string {
  const keptReversed: string[] = [];
  let totalChars = 0;
  for (let i = batches.length - 1; i >= 0; i -= 1) {
    const batch = batches[i];
    if (batch === undefined) {
      continue;
    }
    const separator = keptReversed.length === 0 ? 0 : 2;
    if (
      keptReversed.length > 0 &&
      totalChars + separator + batch.text.length > MAX_NOTIFICATION_CHARS
    ) {
      break;
    }
    if (keptReversed.length === 0 && batch.text.length > MAX_NOTIFICATION_CHARS) {
      keptReversed.push(`${batch.text.slice(0, MAX_NOTIFICATION_CHARS - 3)}...`);
      totalChars = MAX_NOTIFICATION_CHARS;
      break;
    }
    keptReversed.push(batch.text);
    totalChars += separator + batch.text.length;
  }

  const omitted = batches.length - keptReversed.length;
  keptReversed.reverse();
  const body = keptReversed.join("\n\n");
  if (omitted <= 0) {
    return body;
  }
  return `_${omitted} earlier board update batch(es) omitted to fit notification limit. Call board_get_changes(after_cursor: ${seenCursor}) for full history._\n\n${body}`;
}

function extractMessageText(content: unknown): string {
  if (typeof content === "string") {
    return content;
  }
  if (!Array.isArray(content)) {
    return "";
  }
  const parts: string[] = [];
  for (const block of content) {
    if (isRecord(block) && block.type === "text" && typeof block.text === "string") {
      parts.push(block.text);
    }
  }
  return parts.join("\n");
}

function parseDetails(value: unknown): BoardMessageDetails | undefined {
  if (!isRecord(value)) {
    return undefined;
  }
  const cursor = value.cursor;
  const count = value.count;
  if (
    typeof cursor === "number" &&
    Number.isFinite(cursor) &&
    typeof count === "number" &&
    Number.isFinite(count)
  ) {
    return { cursor, count };
  }
  return undefined;
}

function readRestoredCursor(ctx: ExtensionContext): number | undefined {
  try {
    const entries = ctx.sessionManager.getEntries();
    for (let i = entries.length - 1; i >= 0; i -= 1) {
      const entry: unknown = entries[i];
      if (!isRecord(entry)) {
        continue;
      }
      if (
        entry.type === "custom" &&
        entry.customType === CURSOR_ENTRY_TYPE &&
        isRecord(entry.data) &&
        typeof entry.data.cursor === "number" &&
        Number.isFinite(entry.data.cursor)
      ) {
        return entry.data.cursor;
      }
      if (
        entry.type === "custom_message" &&
        entry.customType === CUSTOM_TYPE &&
        isRecord(entry.details) &&
        typeof entry.details.cursor === "number" &&
        Number.isFinite(entry.details.cursor)
      ) {
        return entry.details.cursor;
      }
    }
  } catch {
    return undefined;
  }
  return undefined;
}

export default function (pi: ExtensionAPI): void {
  const cursorsBySession = new Map<string, number>();
  let activeSessionId: string | undefined;
  let stoppedByUser = false;
  let watcher: fs.FSWatcher | undefined;

  function stopWatching(): void {
    if (watcher !== undefined) {
      try {
        watcher.close();
      } catch {
        watcher = undefined;
      }
      watcher = undefined;
    }
  }

  function persistCursor(sessionId: string, cursor: number): void {
    cursorsBySession.set(sessionId, cursor);
    try {
      pi.appendEntry<CursorEntryData>(CURSOR_ENTRY_TYPE, { cursor });
    } catch {
      return;
    }
  }

  function deliverUnseen(): void {
    if (activeSessionId === undefined || stoppedByUser) {
      return;
    }
    const paths = resolveEventsPaths();
    const seenCursor = cursorsBySession.get(activeSessionId) ?? 0;
    const { batches, resetCursor } = readUnseenBatches(paths, seenCursor);
    if (resetCursor !== undefined) {
      persistCursor(activeSessionId, resetCursor);
      return;
    }
    if (batches.length === 0) {
      return;
    }
    let maxCursor = seenCursor;
    let totalEvents = 0;
    for (const batch of batches) {
      if (batch.nextCursor > maxCursor) {
        maxCursor = batch.nextCursor;
      }
      totalEvents += batch.eventCount;
    }
    persistCursor(activeSessionId, maxCursor);
    const content = formatNotification(batches, seenCursor);
    if (content.length === 0) {
      return;
    }
    pi.sendMessage<BoardMessageDetails>(
      {
        customType: CUSTOM_TYPE,
        content,
        display: true,
        details: { cursor: maxCursor, count: totalEvents },
      },
      { triggerTurn: true, deliverAs: "followUp" },
    );
  }

  function ensureFsWatcher(): void {
    if (watcher !== undefined) {
      return;
    }
    const paths = resolveEventsPaths();
    try {
      if (!fs.existsSync(paths.dir)) {
        return;
      }
      watcher = fs.watch(paths.dir, () => {
        try {
          deliverUnseen();
        } catch {
          return;
        }
      });
      watcher.on("error", () => {
        stopWatching();
      });
    } catch {
      watcher = undefined;
    }
  }

  pi.registerMessageRenderer<BoardMessageDetails>(
    CUSTOM_TYPE,
    (message, { outputPad }, theme) => {
      const details = parseDetails(message.details);
      const header =
        details !== undefined
          ? theme.fg("accent", `[Board update · #${details.cursor}]`)
          : theme.fg("accent", "[Board update]");
      const body = extractMessageText(message.content);
      const box = new Box(outputPad, 1, (text) => theme.bg("customMessageBg", text));
      box.addChild(new Text(`${header}\n${body}`, 0, 0));
      return box;
    },
  );

  pi.on("session_start", (_event, ctx) => {
    stopWatching();
    stoppedByUser = false;
    const sessionId = ctx.sessionManager.getSessionId();
    activeSessionId = sessionId;
    const paths = resolveEventsPaths();
    const headCursor = readHeadCursor(paths);
    const existing = cursorsBySession.get(sessionId) ?? readRestoredCursor(ctx);
    if (existing === undefined) {
      persistCursor(sessionId, headCursor);
    } else if (headCursor < existing) {
      persistCursor(sessionId, headCursor);
    } else {
      cursorsBySession.set(sessionId, existing);
    }
    ensureFsWatcher();
    deliverUnseen();
  });

  pi.on("input", (event) => {
    if (event.source !== "extension") {
      stoppedByUser = false;
    }
    return { action: "continue" };
  });

  pi.on("before_agent_start", () => {
    ensureFsWatcher();
  });

  pi.on("turn_end", (event) => {
    if (event.outcome === "aborted") {
      stoppedByUser = true;
    }
  });

  pi.on("agent_settled", (event) => {
    if (event.aborted) {
      stoppedByUser = true;
      return;
    }
    ensureFsWatcher();
    if (!stoppedByUser) {
      deliverUnseen();
    }
  });

  pi.on("session_shutdown", () => {
    stopWatching();
  });
}
