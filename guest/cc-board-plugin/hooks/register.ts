// SPDX-License-Identifier: AGPL-3.0-only

import type { EngineInterface, PromptOrigin, Register, Timer } from "claude-code";

const DEFAULT_EVENTS_DIR = "/run/beamshift-board-events";
const HEAD_FILE_NAME = "head.json";
const EVENTS_FILE_NAME = "events.ndjson";
const POLL_INTERVAL_MS = 1500;
const DRAWN_ROW_LENGTH = 2000;
const MAX_NOTIFICATION_CHARS = 8000;
const DRAWN_ROW_PIECE = new RegExp(`[\\s\\S]{1,${DRAWN_ROW_LENGTH}}`, "gu");

interface BoardBatch {
  readonly nextCursor: number;
  readonly eventCount: number;
  readonly text: string;
}

interface UnseenRead {
  readonly batches: readonly BoardBatch[];
  readonly nextCursor: number;
}

interface EventsPaths {
  readonly headPath: string;
  readonly eventsPath: string;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isTypedByUser(origin: PromptOrigin): boolean {
  return origin.kind === "composer" || origin.kind === "bridge";
}

function parseJsonSafe(raw: string): unknown {
  try {
    return JSON.parse(raw);
  } catch (error: unknown) {
    if (error instanceof SyntaxError) {
      return undefined;
    }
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

async function resolveEventsPaths($: EngineInterface): Promise<EventsPaths> {
  let dir = DEFAULT_EVENTS_DIR;
  try {
    const envDir = await $.env.get("BEAMSHIFT_BOARD_EVENTS_DIR");
    if (typeof envDir === "string" && envDir.trim().length > 0) {
      dir = envDir.trim().replace(/\/+$/u, "");
    }
  } catch {
    dir = DEFAULT_EVENTS_DIR;
  }
  return {
    headPath: `${dir}/${HEAD_FILE_NAME}`,
    eventsPath: `${dir}/${EVENTS_FILE_NAME}`,
  };
}

async function readOptionalFile(
  $: EngineInterface,
  path: string,
): Promise<string | undefined> {
  try {
    if (!(await $.fs.exists(path))) {
      return undefined;
    }
    return await $.fs.read(path);
  } catch {
    return undefined;
  }
}

async function readHeadCursorFast(
  $: EngineInterface,
  paths: EventsPaths,
): Promise<number | undefined> {
  const headText = await readOptionalFile($, paths.headPath);
  if (headText === undefined) {
    return undefined;
  }
  return parseHeadCursor(headText);
}

async function readHeadCursor(
  $: EngineInterface,
  paths: EventsPaths,
): Promise<number> {
  const fast = await readHeadCursorFast($, paths);
  if (fast !== undefined) {
    return fast;
  }
  const eventsText = await readOptionalFile($, paths.eventsPath);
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

async function readUnseenBatches(
  $: EngineInterface,
  paths: EventsPaths,
  afterCursor: number,
): Promise<{ readonly read: UnseenRead | undefined; readonly resetCursor: number | undefined }> {
  const headCursor = await readHeadCursorFast($, paths);
  if (headCursor !== undefined) {
    if (headCursor < afterCursor) {
      return { read: undefined, resetCursor: headCursor };
    }
    if (headCursor <= afterCursor) {
      return { read: undefined, resetCursor: undefined };
    }
  }

  const raw = await readOptionalFile($, paths.eventsPath);
  if (raw === undefined) {
    return { read: undefined, resetCursor: undefined };
  }
  const batches: BoardBatch[] = [];
  let maxCursor = afterCursor;
  for (const line of raw.split("\n")) {
    const batch = parseBatchLine(line);
    if (batch !== undefined && batch.nextCursor > afterCursor) {
      batches.push(batch);
      if (batch.nextCursor > maxCursor) {
        maxCursor = batch.nextCursor;
      }
    }
  }
  if (batches.length === 0) {
    return { read: undefined, resetCursor: undefined };
  }
  return { read: { batches, nextCursor: maxCursor }, resetCursor: undefined };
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

function logVisibleLines($: EngineInterface, text: string): void {
  for (const paragraph of text.split(/\n\s*\n/u)) {
    const normalized = paragraph.replace(/\s*\n\s*/gu, " ").trim();
    if (normalized.length === 0) {
      continue;
    }
    for (const piece of normalized.match(DRAWN_ROW_PIECE) ?? []) {
      $.ui.log(piece);
    }
  }
}

interface PluginState {
  readonly cursorsBySession: Map<string, number>;
  activeSessionId: string | undefined;
  activeTurnId: string | undefined;
  submitting: boolean;
  stoppedByUser: boolean;
  pollTimer: Timer | undefined;
  cachedPaths: EventsPaths | undefined;
}

async function getPaths(
  $: EngineInterface,
  state: PluginState,
): Promise<EventsPaths> {
  if (state.cachedPaths === undefined) {
    state.cachedPaths = await resolveEventsPaths($);
  }
  return state.cachedPaths;
}

async function ensureSessionCursor(
  $: EngineInterface,
  state: PluginState,
  sessionId: string,
): Promise<number> {
  const existing = state.cursorsBySession.get(sessionId);
  if (existing !== undefined) {
    return existing;
  }
  const paths = await getPaths($, state);
  const initial = await readHeadCursor($, paths);
  state.cursorsBySession.set(sessionId, initial);
  return initial;
}

async function submitUnseenWhileIdle(
  $: EngineInterface,
  state: PluginState,
): Promise<void> {
  if (
    state.activeSessionId === undefined ||
    state.activeTurnId !== undefined ||
    state.stoppedByUser ||
    state.submitting
  ) {
    return;
  }
  state.submitting = true;
  try {
    const currentSession = await $.session.id();
    if (currentSession !== state.activeSessionId) {
      state.activeSessionId = currentSession;
    }
    const seenCursor = await ensureSessionCursor($, state, currentSession);
    const paths = await getPaths($, state);
    const { read, resetCursor } = await readUnseenBatches($, paths, seenCursor);
    if (resetCursor !== undefined) {
      state.cursorsBySession.set(currentSession, resetCursor);
      return;
    }
    if (
      read === undefined ||
      state.activeTurnId !== undefined ||
      state.stoppedByUser
    ) {
      return;
    }
    state.cursorsBySession.set(currentSession, read.nextCursor);
    const text = formatNotification(read.batches, seenCursor);
    const entered = await $.prompt.submit({ text });
    if (entered.drop !== undefined) {
      state.cursorsBySession.set(currentSession, seenCursor);
    }
  } catch {
    return;
  } finally {
    state.submitting = false;
  }
}

function scheduleIdleCheck($: EngineInterface, state: PluginState): void {
  $.clock.after(0, () => {
    submitUnseenWhileIdle($, state).catch(() => undefined);
  });
}

export const register: Register = (on) => {
  const state: PluginState = {
    cursorsBySession: new Map<string, number>(),
    activeSessionId: undefined,
    activeTurnId: undefined,
    submitting: false,
    stoppedByUser: false,
    pollTimer: undefined,
    cachedPaths: undefined,
  };

  on("session.start", async ($, e, next) => {
    const started = await next(e);
    try {
      state.cachedPaths = await resolveEventsPaths($);
      const sessionId = await $.session.id();
      state.activeSessionId = sessionId;
      state.stoppedByUser = false;
      await ensureSessionCursor($, state, sessionId);
      if (state.pollTimer !== undefined) {
        state.pollTimer.cancel();
      }
      state.pollTimer = $.clock.every(POLL_INTERVAL_MS, () => {
        submitUnseenWhileIdle($, state).catch(() => undefined);
      });
    } catch {
      return started;
    }
    return started;
  });

  on("turn.start", async ($, e, next) => {
    if (e.agentId === undefined) {
      state.activeTurnId = e.turnId;
    }
    return next(e);
  });

  on("turn.complete", async ($, e, next) => {
    const completed = await next(e);
    if (e.agentId === undefined && state.activeTurnId === e.turnId) {
      state.activeTurnId = undefined;
      if (e.isAborted) {
        state.stoppedByUser = true;
      } else {
        scheduleIdleCheck($, state);
      }
    }
    return completed;
  });

  on("command.run", async ($, e, next) => {
    const endedStop = isTypedByUser(e.origin) && state.stoppedByUser;
    if (endedStop) {
      state.stoppedByUser = false;
    }
    try {
      return await next(e);
    } finally {
      if (endedStop) {
        scheduleIdleCheck($, state);
      }
    }
  });

  on("prompt.submit", async ($, e, next) => {
    if (isTypedByUser(e.origin)) {
      state.stoppedByUser = false;
    }
    if (state.activeSessionId === undefined || state.submitting) {
      return next(e);
    }
    let sessionId: string;
    let seenCursor: number;
    let read: UnseenRead | undefined;
    try {
      sessionId = await $.session.id();
      state.activeSessionId = sessionId;
      seenCursor = await ensureSessionCursor($, state, sessionId);
      const paths = await getPaths($, state);
      const result = await readUnseenBatches($, paths, seenCursor);
      if (result.resetCursor !== undefined) {
        state.cursorsBySession.set(sessionId, result.resetCursor);
        return next(e);
      }
      read = result.read;
    } catch {
      return next(e);
    }
    if (read === undefined) {
      return next(e);
    }
    const note = formatNotification(read.batches, seenCursor);
    const entered = await next({
      ...e,
      context: [...(e.context ?? []), note],
    });
    if (entered.drop === undefined && entered.context?.includes(note) === true) {
      state.cursorsBySession.set(sessionId, read.nextCursor);
      logVisibleLines($, note);
    }
    return entered;
  });

  on("tool.call", async ($, e, next) => {
    const called = await next(e);
    if (
      state.activeSessionId === undefined ||
      e.agentId !== undefined ||
      called.deny !== undefined ||
      next.origin.tier !== "core"
    ) {
      return called;
    }
    try {
      const sessionId = await $.session.id();
      state.activeSessionId = sessionId;
      const seenCursor = await ensureSessionCursor($, state, sessionId);
      const paths = await getPaths($, state);
      const { read, resetCursor } = await readUnseenBatches($, paths, seenCursor);
      if (resetCursor !== undefined) {
        state.cursorsBySession.set(sessionId, resetCursor);
        return called;
      }
      if (read === undefined) {
        return called;
      }
      state.cursorsBySession.set(sessionId, read.nextCursor);
      const note = formatNotification(read.batches, seenCursor);
      logVisibleLines($, note);
      return {
        ...called,
        context: [...(called.context ?? []), note],
      };
    } catch {
      return called;
    }
  });
};
