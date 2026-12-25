import type {
  CommandMap,
  Operation,
  OperationRef,
  SdkError,
  WriteOptions,
} from "@crawler-media/plugin-ui-sdk";

import type { CachedUiHandle } from "@/lib/plugins/sdk-helpers";

export type CleanupPhase = "prepare" | "delete-task" | "delete-files";
export type CleanupWriteState = "sending" | "unknown" | "accepted";
export type CleanupMode = "task-only" | "files";

export interface CleanupWriteEntry {
  key: string;
  phase: CleanupPhase;
  idempotencyKey: string;
  operationId?: string;
  state: CleanupWriteState;
  revision: string;
  contextKey: string;
  planHandle?: string;
  planRevision?: string;
  /** Safe payload for `prepare` / `delete-task` reconciliation (never contains confirmation tokens). */
  submittedPayload?: Record<string, unknown>;
  /** Exact in-memory payload for reconciling an uncertain `delete-files` call within the same session; never persisted. */
  inMemoryPayload?: Record<string, unknown>;
  inFlight?: Promise<unknown>;
}

/** @deprecated Kept as alias for `CleanupWriteEntry` internal map typing. */
export type PendingCleanupEntry = CleanupWriteEntry;

export interface CleanupTransport {
  assertActive: () => void;
  apiJson: <T>(path: string, init?: RequestInit) => Promise<T>;
}

export type CleanupCommandSubmit = <K extends keyof CommandMap>(
  kind: K,
  payload: CommandMap[K],
  writeOpts: WriteOptions,
  assertStillValid: () => void,
) => Promise<OperationRef>;

export type CleanupOperationGet = (
  id: string,
  assertStillValid: () => void,
) => Promise<Operation>;

export interface PreviewResponse {
  plan_handle?: string | null;
  revision?: number | null;
  confirmation_token?: string | null;
  total_retained_bytes?: number;
  tasks?: Array<{ paths?: string[] }>;
}

interface PersistedCleanupWrite {
  key: string;
  phase: CleanupPhase;
  idempotencyKey: string;
  operationId?: string;
  state: CleanupWriteState;
  revision: string;
  planHandle?: string;
  planRevision?: string;
  submittedPayload?: Record<string, unknown>;
}

function getSessionStorage(): Storage | null {
  try {
    return typeof globalThis.sessionStorage === "object" && globalThis.sessionStorage !== null
      ? globalThis.sessionStorage
      : null;
  } catch {
    return null;
  }
}

export function storageKeyFor(pluginIdEnc: string, contextKey: string): string {
  return `cm.plugin.cleanup.v1:${pluginIdEnc}:${contextKey}`;
}

function sanitizePersistedPayload(
  phase: CleanupPhase,
  payload: Record<string, unknown> | undefined,
): Record<string, unknown> | undefined {
  if (!payload || phase === "delete-files") return undefined;
  const copy: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(payload)) {
    if (k === "confirmation_token") continue;
    copy[k] = v;
  }
  return copy;
}

function loadPersistedWrites(
  pluginIdEnc: string,
  contextKey: string,
  target: Map<string, CleanupWriteEntry>,
): void {
  const storage = getSessionStorage();
  if (!storage) return;
  try {
    const raw = storage.getItem(storageKeyFor(pluginIdEnc, contextKey));
    if (!raw) return;
    const parsed = JSON.parse(raw) as unknown;
    if (!Array.isArray(parsed)) return;
    for (const item of parsed) {
      if (!item || typeof item !== "object") continue;
      const rec = item as Partial<PersistedCleanupWrite>;
      if (
        typeof rec.key !== "string" ||
        typeof rec.idempotencyKey !== "string" ||
        typeof rec.revision !== "string" ||
        (rec.phase !== "prepare" && rec.phase !== "delete-task" && rec.phase !== "delete-files")
      ) {
        continue;
      }
      if (!target.has(rec.key)) {
        // After a refresh, any previously "sending" write has an unknown outcome.
        const state: CleanupWriteState =
          rec.state === "accepted" && typeof rec.operationId === "string" ? "accepted" : "unknown";
        target.set(rec.key, {
          key: rec.key,
          phase: rec.phase,
          idempotencyKey: rec.idempotencyKey,
          operationId: typeof rec.operationId === "string" ? rec.operationId : undefined,
          state,
          revision: rec.revision,
          contextKey,
          planHandle: typeof rec.planHandle === "string" ? rec.planHandle : undefined,
          planRevision: typeof rec.planRevision === "string" ? rec.planRevision : undefined,
          submittedPayload: sanitizePersistedPayload(rec.phase, rec.submittedPayload),
        });
      }
    }
  } catch {
    // Ignore storage read errors; in-memory tracking remains active.
  }
}

export function persistWrites(
  pluginIdEnc: string,
  contextKey: string,
  writes: Map<string, CleanupWriteEntry>,
): void {
  const storage = getSessionStorage();
  if (!storage) return;
  const rows: PersistedCleanupWrite[] = [];
  for (const entry of writes.values()) {
    if (entry.contextKey !== contextKey) continue;
    rows.push({
      key: entry.key,
      phase: entry.phase,
      idempotencyKey: entry.idempotencyKey,
      operationId: entry.operationId,
      state: entry.state,
      revision: entry.revision,
      planHandle: entry.planHandle,
      planRevision: entry.planRevision,
      // Never persist confirmation_token or delete-files payloads.
      submittedPayload: sanitizePersistedPayload(entry.phase, entry.submittedPayload),
    });
  }
  try {
    const sk = storageKeyFor(pluginIdEnc, contextKey);
    if (rows.length === 0) {
      storage.removeItem(sk);
    } else {
      storage.setItem(sk, JSON.stringify(rows));
    }
  } catch {
    // Ignore storage quota / security errors.
  }
}

export function isUncertainSubmissionError(err: unknown): boolean {
  const sdkErr = err as Partial<SdkError> | null;
  if (!sdkErr || typeof sdkErr !== "object") return true;
  if (sdkErr.code === "result-unknown" || sdkErr.code === "operation-not-ready") return true;
  if (sdkErr.code === "host-disposed") return false;
  if (sdkErr.httpStatus === undefined) return sdkErr.code === "request-failed";
  if (sdkErr.httpStatus >= 500 || sdkErr.httpStatus === 408) return true;
  return sdkErr.httpStatus >= 200 && sdkErr.httpStatus < 300 && sdkErr.code === "request-failed";
}

export function stableCleanupTarget(handle: string, entry: CachedUiHandle): string {
  if (entry.targetKind === "ownership" && entry.downloaderId && entry.targetId) {
    return JSON.stringify(["ownership", entry.downloaderId, entry.targetId]);
  }
  if (entry.targetId) {
    return JSON.stringify([entry.targetKind ?? entry.kind, entry.targetId]);
  }
  return handle;
}

export function makeWriteKey(
  contextKey: string,
  target: string,
  mode: CleanupMode,
  phase: CleanupPhase,
): string {
  return JSON.stringify([contextKey, target, mode, phase]);
}

export function makeIdempotencyKey(phase: CleanupPhase): string {
  const suffix =
    typeof globalThis.crypto?.randomUUID === "function"
      ? globalThis.crypto.randomUUID()
      : `${Date.now()}-${Math.random().toString(16).slice(2)}`;
  return `cm-${phase}-${suffix}`;
}

export function matchesCleanupEntry(
  writes: Map<string, CleanupWriteEntry>,
  key: string,
  expected: CleanupWriteEntry,
): boolean {
  const cur = writes.get(key);
  return (
    cur !== undefined &&
    cur.contextKey === expected.contextKey &&
    cur.phase === expected.phase &&
    cur.idempotencyKey === expected.idempotencyKey
  );
}

interface SharedCleanupContext {
  writes: Map<string, CleanupWriteEntry>;
  refs: number;
}

const sharedCleanupContexts = new Map<string, SharedCleanupContext>();

export function ownsLiveWrite(
  pluginIdEnc: string,
  writes: Map<string, CleanupWriteEntry>,
  entry: CleanupWriteEntry,
): boolean {
  const ctx = sharedCleanupContexts.get(storageKeyFor(pluginIdEnc, entry.contextKey));
  return (
    !!ctx &&
    ctx.refs > 0 &&
    ctx.writes === writes &&
    matchesCleanupEntry(writes, entry.key, entry)
  );
}

export function acquireCleanupContext(
  pluginIdEnc: string,
  contextKey: string,
): { writes: Map<string, CleanupWriteEntry>; release: () => void } {
  const storageKey = storageKeyFor(pluginIdEnc, contextKey);
  let ctx = sharedCleanupContexts.get(storageKey);
  if (!ctx) {
    const writes = new Map<string, CleanupWriteEntry>();
    loadPersistedWrites(pluginIdEnc, contextKey, writes);
    ctx = { writes, refs: 0 };
    sharedCleanupContexts.set(storageKey, ctx);
  }
  ctx.refs += 1;
  let released = false;
  return {
    writes: ctx.writes,
    release: () => {
      if (released) return;
      released = true;
      const current = sharedCleanupContexts.get(storageKey);
      if (!current) return;
      current.refs -= 1;
      if (current.refs <= 0) {
        sharedCleanupContexts.delete(storageKey);
      }
    },
  };
}
