import type {
  CommandMap,
  InteractionResult,
  OperationRef,
  PluginHostSDK,
  SdkError,
  UiHandle,
} from "@crawler-media/plugin-ui-sdk";
import { isTerminalOperation } from "@crawler-media/plugin-ui-sdk";

import {
  type CachedUiHandle,
  makeSdkError,
  requireFreshOwnedDownloadHandle,
} from "@/lib/plugins/sdk-helpers";
import {
  cleanupPreviewMessage,
  extractValidCleanupPreviewPaths,
  shouldResetPendingAfterPreviewError,
} from "@/lib/plugins/sdk-cleanup-message";
import {
  type CleanupCommandSubmit,
  type CleanupMode,
  type CleanupOperationGet,
  type CleanupPhase,
  type CleanupTransport,
  type CleanupWriteEntry,
  type CleanupWriteState,
  type PendingCleanupEntry,
  type PreviewResponse,
  acquireCleanupContext,
  isUncertainSubmissionError,
  makeIdempotencyKey,
  makeWriteKey,
  matchesCleanupEntry,
  ownsLiveWrite,
  persistWrites,
  stableCleanupTarget,
} from "@/lib/plugins/sdk-cleanup-state";

export { acquireCleanupContext };
export type {
  CleanupCommandSubmit,
  CleanupMode,
  CleanupOperationGet,
  CleanupPhase,
  CleanupTransport,
  CleanupWriteEntry,
  CleanupWriteState,
  PendingCleanupEntry,
};

interface DownloadsContext {
  pluginIdEnc: string;
  openConfirm: (input: { title: string; message: string; confirmLabel: string }) => Promise<boolean>;
  transport: CleanupTransport;
  handleCache: Map<string, CachedUiHandle>;
  getPendingCleanups: () => Map<string, CleanupWriteEntry>;
  getContextKey: () => string;
  getContextVersion: () => number;
  submitCommand: CleanupCommandSubmit;
  getOperation: CleanupOperationGet;
}

interface DownloadsGuards {
  isSameContext: (expectedContextKey: string, expectedVersion: number) => boolean;
  assertSameContext: (expectedContextKey: string, expectedVersion: number) => void;
  awaitCurrent: <T>(
    work: Promise<T>,
    expectedContextKey: string,
    expectedVersion: number,
  ) => Promise<T>;
  saveState: (writes: Map<string, CleanupWriteEntry>, contextKey: string, version: number) => void;
  assertLiveWrite: (writes: Map<string, CleanupWriteEntry>, entry: CleanupWriteEntry) => void;
  persistLiveWrite: (writes: Map<string, CleanupWriteEntry>, entry: CleanupWriteEntry) => void;
}

function createDownloadsGuards(ctx: DownloadsContext): DownloadsGuards {
  const { pluginIdEnc, transport, getContextKey, getContextVersion } = ctx;

  function isSameContext(expectedContextKey: string, expectedVersion: number): boolean {
    try {
      transport.assertActive();
    } catch {
      return false;
    }
    return getContextKey() === expectedContextKey && getContextVersion() === expectedVersion;
  }

  function assertSameContext(expectedContextKey: string, expectedVersion: number): void {
    transport.assertActive();
    if (getContextKey() !== expectedContextKey || getContextVersion() !== expectedVersion) {
      throw makeSdkError("host-disposed", "Plugin UI actor context has changed");
    }
  }

  async function awaitCurrent<T>(
    work: Promise<T>,
    expectedContextKey: string,
    expectedVersion: number,
  ): Promise<T> {
    try {
      return await work;
    } finally {
      assertSameContext(expectedContextKey, expectedVersion);
    }
  }

  function saveState(
    writes: Map<string, CleanupWriteEntry>,
    contextKey: string,
    version: number,
  ): void {
    if (!isSameContext(contextKey, version)) return;
    persistWrites(pluginIdEnc, contextKey, writes);
  }

  function assertLiveWrite(
    writes: Map<string, CleanupWriteEntry>,
    entry: CleanupWriteEntry,
  ): void {
    if (!ownsLiveWrite(pluginIdEnc, writes, entry)) {
      throw makeSdkError("host-disposed", "Plugin UI actor context has changed");
    }
  }

  function persistLiveWrite(
    writes: Map<string, CleanupWriteEntry>,
    entry: CleanupWriteEntry,
  ): void {
    if (!ownsLiveWrite(pluginIdEnc, writes, entry)) return;
    persistWrites(pluginIdEnc, entry.contextKey, writes);
  }

  return {
    isSameContext,
    assertSameContext,
    awaitCurrent,
    saveState,
    assertLiveWrite,
    persistLiveWrite,
  };
}

function handleTrackedSubmissionError(
  pluginIdEnc: string,
  writes: Map<string, CleanupWriteEntry>,
  entry: CleanupWriteEntry,
  wasUnknown: boolean,
  err: unknown,
  unknownFallbackMessage: string,
  clearInMemoryPayload: boolean,
): never {
  if (!ownsLiveWrite(pluginIdEnc, writes, entry)) {
    throw makeSdkError("host-disposed", "Plugin UI actor context has changed");
  }
  if (isUncertainSubmissionError(err)) {
    entry.state = "unknown";
    persistWrites(pluginIdEnc, entry.contextKey, writes);
    throw makeSdkError(
      "result-unknown",
      (err as Partial<SdkError>)?.message ?? unknownFallbackMessage,
      (err as Partial<SdkError>)?.httpStatus,
    );
  }
  if (!wasUnknown) {
    if (clearInMemoryPayload) entry.inMemoryPayload = undefined;
    writes.delete(entry.key);
  } else {
    entry.state = "unknown";
  }
  persistWrites(pluginIdEnc, entry.contextKey, writes);
  throw err;
}

async function submitPrepareCommand(
  ctx: DownloadsContext,
  guards: DownloadsGuards,
  writes: Map<string, CleanupWriteEntry>,
  ownedEntry: CleanupWriteEntry,
  ownedTaskHandles: UiHandle[],
  contextKey: string,
  contextVersion: number,
): Promise<void> {
  const assertStillValid = () => guards.assertLiveWrite(writes, ownedEntry);
  const work = (async (): Promise<void> => {
    const wasUnknown = ownedEntry.state === "unknown";
    ownedEntry.state = "sending";
    guards.persistLiveWrite(writes, ownedEntry);
    const payload = (ownedEntry.submittedPayload ?? {
      owned_task_handles: [...ownedTaskHandles],
      expected_revision: ownedEntry.revision,
      reason: "boost-ui-prepare-cleanup",
    }) as unknown as CommandMap["downloader.prepare-cleanup"];
    try {
      const prepOp = await ctx.submitCommand(
        "downloader.prepare-cleanup",
        payload,
        { expectedRevision: ownedEntry.revision, idempotencyKey: ownedEntry.idempotencyKey },
        assertStillValid,
      );
      assertStillValid();
      ownedEntry.operationId = prepOp.operation_id;
      ownedEntry.state = "accepted";
      persistWrites(ctx.pluginIdEnc, ownedEntry.contextKey, writes);
    } catch (err) {
      handleTrackedSubmissionError(
        ctx.pluginIdEnc,
        writes,
        ownedEntry,
        wasUnknown,
        err,
        "清理准备请求结果未确认，请重试以对账",
        false,
      );
    }
  })();

  ownedEntry.inFlight = work;
  try {
    await guards.awaitCurrent(work, contextKey, contextVersion);
  } finally {
    if (ownedEntry.inFlight === work) {
      ownedEntry.inFlight = undefined;
    }
  }
}

async function resolvePrepareOperation(
  ctx: DownloadsContext,
  guards: DownloadsGuards,
  writes: Map<string, CleanupWriteEntry>,
  stableTarget: string,
  ownedTaskHandles: UiHandle[],
  targetRevision: string,
  contextKey: string,
  contextVersion: number,
): Promise<{ planHandle: string; entry: CleanupWriteEntry }> {
  const key = makeWriteKey(contextKey, stableTarget, "files", "prepare");
  const existing = writes.get(key);
  if (existing?.inFlight) {
    await guards.awaitCurrent(existing.inFlight, contextKey, contextVersion);
  }

  let ownedEntry = writes.get(key) ?? existing;
  if (!ownedEntry) {
    ownedEntry = {
      key,
      phase: "prepare",
      idempotencyKey: makeIdempotencyKey("prepare"),
      state: "sending",
      revision: targetRevision,
      contextKey,
      submittedPayload: {
        owned_task_handles: [...ownedTaskHandles],
        expected_revision: targetRevision,
        reason: "boost-ui-prepare-cleanup",
      },
    };
    writes.set(key, ownedEntry);
    guards.saveState(writes, contextKey, contextVersion);
  }

  if (!ownedEntry.operationId) {
    await submitPrepareCommand(
      ctx,
      guards,
      writes,
      ownedEntry,
      ownedTaskHandles,
      contextKey,
      contextVersion,
    );
  }

  const assertSame = () => guards.assertSameContext(contextKey, contextVersion);
  const operationId = ownedEntry.operationId!;
  let finalOp = await ctx.getOperation(operationId, assertSame);
  assertSame();
  for (let i = 0; i < 30 && !isTerminalOperation(finalOp.state); i += 1) {
    await new Promise((r) => setTimeout(r, 200));
    assertSame();
    finalOp = await ctx.getOperation(operationId, assertSame);
    assertSame();
  }
  if (!isTerminalOperation(finalOp.state)) {
    // Keep operationId so a later retry resumes polling instead of re-preparing.
    throw makeSdkError("operation-not-ready", finalOp.phase ?? "清理计划仍在准备中，请稍后重试");
  }
  const resObj = (finalOp.result ?? {}) as { plan_handle?: string };
  if (finalOp.state !== "succeeded" || !resObj.plan_handle) {
    if (ownsLiveWrite(ctx.pluginIdEnc, writes, ownedEntry)) {
      writes.delete(key);
      persistWrites(ctx.pluginIdEnc, ownedEntry.contextKey, writes);
    }
    throw makeSdkError("request-failed", finalOp.error ?? finalOp.phase ?? "准备清理计划失败");
  }
  if (ownsLiveWrite(ctx.pluginIdEnc, writes, ownedEntry)) {
    ownedEntry.planHandle = resObj.plan_handle;
    persistWrites(ctx.pluginIdEnc, ownedEntry.contextKey, writes);
  }
  return { planHandle: resObj.plan_handle, entry: ownedEntry };
}

async function submitTrackedDelete(
  ctx: DownloadsContext,
  guards: DownloadsGuards,
  writes: Map<string, CleanupWriteEntry>,
  entry: CleanupWriteEntry,
  kind: "downloader.delete-task" | "downloader.delete-files",
  payload: Record<string, unknown>,
  expectedRevision: string,
  contextKey: string,
  contextVersion: number,
  onSettled?: () => void,
): Promise<InteractionResult> {
  if (entry.inFlight) {
    return (await guards.awaitCurrent(
      entry.inFlight,
      contextKey,
      contextVersion,
    )) as InteractionResult;
  }
  const assertStillValid = () => guards.assertLiveWrite(writes, entry);
  const work = (async (): Promise<InteractionResult> => {
    if (entry.operationId) {
      const op = await ctx.getOperation(entry.operationId, assertStillValid);
      assertStillValid();
      if (isTerminalOperation(op.state) && ownsLiveWrite(ctx.pluginIdEnc, writes, entry)) {
        onSettled?.();
        persistWrites(ctx.pluginIdEnc, entry.contextKey, writes);
      }
      return { status: "submitted", operation: op };
    }
    const wasUnknown = entry.state === "unknown";
    entry.state = "sending";
    guards.persistLiveWrite(writes, entry);
    try {
      const op: OperationRef =
        kind === "downloader.delete-task"
          ? await ctx.submitCommand(
              kind,
              payload as unknown as CommandMap["downloader.delete-task"],
              { expectedRevision, idempotencyKey: entry.idempotencyKey },
              assertStillValid,
            )
          : await ctx.submitCommand(
              kind,
              payload as unknown as CommandMap["downloader.delete-files"],
              { expectedRevision, idempotencyKey: entry.idempotencyKey },
              assertStillValid,
            );
      assertStillValid();
      entry.operationId = op.operation_id;
      entry.state = "accepted";
      entry.inMemoryPayload = undefined;
      if (isTerminalOperation(op.state)) {
        onSettled?.();
      }
      persistWrites(ctx.pluginIdEnc, entry.contextKey, writes);
      return { status: "submitted", operation: op };
    } catch (err) {
      handleTrackedSubmissionError(
        ctx.pluginIdEnc,
        writes,
        entry,
        wasUnknown,
        err,
        "删除请求结果未确认，请勿重复发起新删除",
        true,
      );
    }
  })();

  entry.inFlight = work;
  try {
    return await guards.awaitCurrent(work, contextKey, contextVersion);
  } finally {
    if (entry.inFlight === work) {
      entry.inFlight = undefined;
    }
  }
}

async function handleTaskOnlyCleanup(
  ctx: DownloadsContext,
  guards: DownloadsGuards,
  writes: Map<string, CleanupWriteEntry>,
  firstHandle: UiHandle,
  targetRevision: string,
  stableTarget: string,
  contextKey: string,
  contextVersion: number,
): Promise<InteractionResult> {
  const dtKey = makeWriteKey(contextKey, stableTarget, "task-only", "delete-task");
  const settleDt = (expected: CleanupWriteEntry) => {
    if (matchesCleanupEntry(writes, dtKey, expected)) writes.delete(dtKey);
  };
  const resumeExisting = (existing: CleanupWriteEntry) => {
    if (!existing.operationId && existing.revision !== targetRevision && !existing.submittedPayload) {
      throw makeSdkError(
        "result-unknown",
        "上次删除任务请求结果未确认且版本已变更，请先确认任务状态后再操作",
      );
    }
    const payload = existing.submittedPayload ?? {
      owned_task_handle: firstHandle,
      revision: existing.revision,
      reason: "boost-ui-delete-task",
    };
    return submitTrackedDelete(
      ctx,
      guards,
      writes,
      existing,
      "downloader.delete-task",
      payload,
      existing.revision,
      contextKey,
      contextVersion,
      () => settleDt(existing),
    );
  };

  const existingDt = writes.get(dtKey);
  if (existingDt) return resumeExisting(existingDt);

  const ok = await ctx.openConfirm({
    title: "仅删除下载任务",
    message: "将从下载器移除所选任务记录，本地文件暂保留（计入待清理配额）。",
    confirmLabel: "删除任务",
  });
  guards.assertSameContext(contextKey, contextVersion);
  if (!ok) return { status: "cancelled" };

  const raced = writes.get(dtKey);
  if (raced) return resumeExisting(raced);

  const freshEntry = requireFreshOwnedDownloadHandle(ctx.handleCache, firstHandle, Date.now());
  const payload = {
    owned_task_handle: firstHandle,
    revision: freshEntry.revision,
    reason: "boost-ui-delete-task",
  };
  const entry: CleanupWriteEntry = {
    key: dtKey,
    phase: "delete-task",
    idempotencyKey: makeIdempotencyKey("delete-task"),
    state: "sending",
    revision: freshEntry.revision,
    contextKey,
    submittedPayload: payload,
  };
  writes.set(dtKey, entry);
  guards.saveState(writes, contextKey, contextVersion);
  return submitTrackedDelete(
    ctx,
    guards,
    writes,
    entry,
    "downloader.delete-task",
    payload,
    freshEntry.revision,
    contextKey,
    contextVersion,
    () => settleDt(entry),
  );
}

function canReplayDeleteFiles(entry: CleanupWriteEntry, revision: string): boolean {
  const body = entry.inMemoryPayload;
  return (
    entry.phase === "delete-files" &&
    entry.state === "unknown" &&
    !!entry.planHandle &&
    !!entry.planRevision &&
    !!body &&
    body.host_file_plan_handle === entry.planHandle &&
    body.revision === entry.planRevision &&
    typeof body.confirmation_token === "string" &&
    body.confirmation_token.length > 0 &&
    (revision === entry.revision || revision === entry.planRevision)
  );
}

async function resumeExistingDeleteFiles(
  ctx: DownloadsContext,
  guards: DownloadsGuards,
  writes: Map<string, CleanupWriteEntry>,
  existing: CleanupWriteEntry,
  targetRevision: string,
  contextKey: string,
  contextVersion: number,
  settle: () => void,
): Promise<InteractionResult> {
  if (existing.inFlight) {
    return (await guards.awaitCurrent(
      existing.inFlight,
      contextKey,
      contextVersion,
    )) as InteractionResult;
  }
  if (existing.operationId) {
    const assertSame = () => guards.assertSameContext(contextKey, contextVersion);
    const op = await ctx.getOperation(existing.operationId, assertSame);
    assertSame();
    if (isTerminalOperation(op.state)) {
      settle();
      guards.saveState(writes, contextKey, contextVersion);
    }
    return { status: "submitted", operation: op };
  }
  if (!existing.inMemoryPayload || !canReplayDeleteFiles(existing, targetRevision)) {
    throw makeSdkError(
      "result-unknown",
      "上次删除文件请求结果未确认，请先确认任务状态后再操作",
    );
  }
  guards.assertSameContext(contextKey, contextVersion);
  guards.assertLiveWrite(writes, existing);
  return submitTrackedDelete(
    ctx,
    guards,
    writes,
    existing,
    "downloader.delete-files",
    existing.inMemoryPayload,
    existing.planRevision!,
    contextKey,
    contextVersion,
    settle,
  );
}

async function fetchValidatedPreview(
  ctx: DownloadsContext,
  guards: DownloadsGuards,
  writes: Map<string, CleanupWriteEntry>,
  prepKey: string,
  prepEntry: CleanupWriteEntry,
  planHandle: string,
  contextKey: string,
  contextVersion: number,
): Promise<{ preview: PreviewResponse; paths: string[] }> {
  let preview: PreviewResponse;
  try {
    preview = await ctx.transport.apiJson<PreviewResponse>(
      `/plugins/${ctx.pluginIdEnc}/brush-cleanup-preview?plan_handle=${encodeURIComponent(planHandle)}`,
    );
  } catch (err) {
    guards.assertSameContext(contextKey, contextVersion);
    if (shouldResetPendingAfterPreviewError(err) && matchesCleanupEntry(writes, prepKey, prepEntry)) {
      writes.delete(prepKey);
      guards.saveState(writes, contextKey, contextVersion);
    }
    throw err;
  }
  guards.assertSameContext(contextKey, contextVersion);
  const paths = extractValidCleanupPreviewPaths(preview, planHandle);
  if (!paths) {
    if (matchesCleanupEntry(writes, prepKey, prepEntry)) {
      writes.delete(prepKey);
      guards.saveState(writes, contextKey, contextVersion);
    }
    throw makeSdkError("stale-handle", "清理预览缺失目标、句柄不匹配或已失效，请重新预览");
  }
  return { preview, paths };
}

async function handleFilesCleanup(
  ctx: DownloadsContext,
  guards: DownloadsGuards,
  writes: Map<string, CleanupWriteEntry>,
  ownedTaskHandles: UiHandle[],
  targetRevision: string,
  stableTarget: string,
  contextKey: string,
  contextVersion: number,
): Promise<InteractionResult> {
  const prepKey = makeWriteKey(contextKey, stableTarget, "files", "prepare");
  const dfKey = makeWriteKey(contextKey, stableTarget, "files", "delete-files");
  const settleFiles = (dfExpected: CleanupWriteEntry, prepExpected?: CleanupWriteEntry) => {
    if (matchesCleanupEntry(writes, dfKey, dfExpected)) writes.delete(dfKey);
    if (prepExpected) {
      if (matchesCleanupEntry(writes, prepKey, prepExpected)) writes.delete(prepKey);
    } else {
      const curPrep = writes.get(prepKey);
      if (curPrep && curPrep.contextKey === contextKey && curPrep.phase === "prepare") {
        writes.delete(prepKey);
      }
    }
  };
  const existingDf = writes.get(dfKey);
  if (existingDf) {
    return resumeExistingDeleteFiles(
      ctx,
      guards,
      writes,
      existingDf,
      targetRevision,
      contextKey,
      contextVersion,
      () => settleFiles(existingDf),
    );
  }

  const { planHandle, entry: prepEntry } = await resolvePrepareOperation(
    ctx,
    guards,
    writes,
    stableTarget,
    ownedTaskHandles,
    targetRevision,
    contextKey,
    contextVersion,
  );
  guards.assertSameContext(contextKey, contextVersion);
  const { preview, paths } = await fetchValidatedPreview(
    ctx,
    guards,
    writes,
    prepKey,
    prepEntry,
    planHandle,
    contextKey,
    contextVersion,
  );
  // Never cache confirmation results; every attempt re-fetches preview and asks anew.
  const ok = await ctx.openConfirm({
    title: "确认彻底删除刷流文件",
    message: cleanupPreviewMessage(paths, preview.total_retained_bytes ?? 0),
    confirmLabel: "确认删除文件",
  });
  guards.assertSameContext(contextKey, contextVersion);
  if (!ok || !preview.confirmation_token || !preview.plan_handle) {
    return { status: "cancelled" };
  }
  const racedDf = writes.get(dfKey);
  if (racedDf) {
    return resumeExistingDeleteFiles(
      ctx,
      guards,
      writes,
      racedDf,
      targetRevision,
      contextKey,
      contextVersion,
      () => settleFiles(racedDf, prepEntry),
    );
  }
  const planRevision = String(preview.revision ?? 0);
  const delPayload = {
    host_file_plan_handle: preview.plan_handle as UiHandle,
    revision: planRevision,
    reason: "host-cleanup-confirmed",
    confirmation_token: preview.confirmation_token,
  };
  const dfEntry: CleanupWriteEntry = {
    key: dfKey,
    phase: "delete-files",
    idempotencyKey: makeIdempotencyKey("delete-files"),
    state: "sending",
    revision: targetRevision,
    contextKey,
    planHandle: preview.plan_handle,
    planRevision,
    inMemoryPayload: delPayload,
  };
  writes.set(dfKey, dfEntry);
  guards.saveState(writes, contextKey, contextVersion);
  return submitTrackedDelete(
    ctx,
    guards,
    writes,
    dfEntry,
    "downloader.delete-files",
    delPayload,
    planRevision,
    contextKey,
    contextVersion,
    () => settleFiles(dfEntry, prepEntry),
  );
}

export function buildDownloadsSubSdk(
  pluginIdEnc: string,
  openConfirm: (input: { title: string; message: string; confirmLabel: string }) => Promise<boolean>,
  transport: CleanupTransport,
  handleCache: Map<string, CachedUiHandle>,
  getPendingCleanups: () => Map<string, CleanupWriteEntry>,
  getContextKey: () => string,
  submitCommand: CleanupCommandSubmit,
  getOperation: CleanupOperationGet,
  getContextVersion: () => number = () => 0,
): PluginHostSDK["downloads"] {
  const ctx: DownloadsContext = {
    pluginIdEnc,
    openConfirm,
    transport,
    handleCache,
    getPendingCleanups,
    getContextKey,
    getContextVersion,
    submitCommand,
    getOperation,
  };
  const guards = createDownloadsGuards(ctx);

  return {
    async add(): Promise<InteractionResult> {
      return { status: "cancelled" };
    },
    async cleanup(input): Promise<InteractionResult> {
      transport.assertActive();
      if (input.owned_task_handles.length === 0) {
        return { status: "cancelled" };
      }
      if (input.owned_task_handles.length > 1) {
        throw makeSdkError("request-failed", "cleanup supports one owned_task_handle at a time");
      }
      const contextKey = getContextKey();
      const contextVersion = getContextVersion();
      const writes = getPendingCleanups();
      const firstHandle = input.owned_task_handles[0];
      const initialEntry = requireFreshOwnedDownloadHandle(handleCache, firstHandle, Date.now());
      const stableTarget = stableCleanupTarget(firstHandle, initialEntry);

      if (input.mode === "task-only") {
        return handleTaskOnlyCleanup(
          ctx,
          guards,
          writes,
          firstHandle,
          initialEntry.revision,
          stableTarget,
          contextKey,
          contextVersion,
        );
      }
      return handleFilesCleanup(
        ctx,
        guards,
        writes,
        input.owned_task_handles,
        initialEntry.revision,
        stableTarget,
        contextKey,
        contextVersion,
      );
    },
  };
}
