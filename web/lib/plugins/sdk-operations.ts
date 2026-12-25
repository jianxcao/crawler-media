import type {
  Operation,
  OperationState,
  PluginHostSDK,
} from "@crawler-media/plugin-ui-sdk";
import { isTerminalOperation } from "@crawler-media/plugin-ui-sdk";

import { makeSdkError } from "@/lib/plugins/sdk-helpers";

function assertNonNegativeSafeInteger(value: unknown, field: string, kind: string): void {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) {
    throw makeSdkError(
      "request-failed",
      `${kind} field "${field}" must be a non-negative safe integer`,
    );
  }
}

export function validateScheduleCommandPayload(kind: string, payload: unknown): void {
  if (kind !== "schedule.set" && kind !== "schedule.disable") return;
  if (!payload || typeof payload !== "object" || Array.isArray(payload)) {
    throw makeSdkError("request-failed", `Invalid ${kind} payload`);
  }
  const rec = payload as Record<string, unknown>;
  if (kind === "schedule.set") {
    assertNonNegativeSafeInteger(rec.interval_secs, "interval_secs", kind);
    assertNonNegativeSafeInteger(rec.expected_revision, "expected_revision", kind);
    return;
  }
  assertNonNegativeSafeInteger(rec.revision, "revision", kind);
}

export function isPermanentWatchError(err: unknown): boolean {
  if (!err || typeof err !== "object") return false;
  const { code, httpStatus } = err as { code?: unknown; httpStatus?: unknown };
  return (
    code === "stale-generation" ||
    code === "permission-denied" ||
    code === "stale-handle" ||
    code === "host-disposed" ||
    httpStatus === 401 ||
    httpStatus === 404
  );
}

export function permanentWatchErrorMessage(err: unknown): string {
  const { code, httpStatus } =
    err && typeof err === "object"
      ? (err as { code?: unknown; httpStatus?: unknown })
      : {};
  if (code === "stale-generation") {
    return "插件状态或代次已变更，已停止轮询，请重新加载页面";
  }
  if (httpStatus === 401) {
    return "会话已失效，已停止轮询，请重新登录后刷新页面";
  }
  if (code === "permission-denied") {
    return "权限已变更，已停止轮询，请重新加载页面";
  }
  if (code === "stale-handle") {
    return "操作引用已失效，已停止轮询，请重新加载页面";
  }
  if (httpStatus === 404) {
    return "操作不存在或已失效，已停止轮询";
  }
  return "操作轮询已停止，请重新加载页面";
}

interface OperationsTransport {
  apiJson: <T>(path: string, init?: RequestInit) => Promise<T>;
}

export function buildOperationsSubSdk(
  transport: OperationsTransport,
  activeTimers: Set<ReturnType<typeof setInterval>>,
  activeCleanups: Set<() => void>,
  isDisposed: () => boolean,
  notifyToast: (input: { message: string; level?: "info" | "warning" | "error" }) => void,
): PluginHostSDK["operations"] {
  const get: PluginHostSDK["operations"]["get"] = async (id: string): Promise<Operation> => {
    const raw = await transport.apiJson<Record<string, unknown>>(
      `/plugin-operations/${encodeURIComponent(id)}`,
    );
    return {
      operation_id: String(raw.operation_id ?? id),
      state: (raw.state as OperationState) ?? "unknown",
      revision: String(raw.revision ?? "0"),
      phase: typeof raw.phase === "string" ? raw.phase : null,
      job_id: typeof raw.job_id === "string" ? raw.job_id : null,
      progress: null,
      error: typeof raw.error === "string" ? raw.error : null,
      result: raw.result,
      next_run_at: typeof raw.next_run_at === "string" ? raw.next_run_at : null,
    };
  };

  return {
    get,
    watch(id: string, listener: (operation: Operation) => void) {
      let stopped = false;
      let inflight = false;
      let notified = false;
      let timer: ReturnType<typeof setInterval> | null = null;
      const hasDocument = typeof document !== "undefined";
      const isHidden = () => hasDocument && document.visibilityState === "hidden";

      const stop = () => {
        if (stopped) return;
        stopped = true;
        if (timer !== null) {
          clearInterval(timer);
          activeTimers.delete(timer);
          timer = null;
        }
        if (hasDocument) {
          document.removeEventListener("visibilitychange", onVisibilityChange);
        }
        activeCleanups.delete(stop);
      };

      const reportPermanentError = (err: unknown) => {
        if (notified || isDisposed()) return;
        const code = err && typeof err === "object" ? (err as { code?: unknown }).code : undefined;
        if (code === "host-disposed") return;
        notified = true;
        notifyToast({ message: permanentWatchErrorMessage(err), level: "error" });
      };

      const tick = async () => {
        if (stopped || inflight || isDisposed()) {
          if (isDisposed()) stop();
          return;
        }
        if (isHidden()) return;
        inflight = true;
        try {
          const op = await get(id);
          if (stopped || isDisposed()) {
            stop();
            return;
          }
          listener(op);
          if (isTerminalOperation(op.state)) {
            stop();
          }
        } catch (err) {
          if (stopped || isDisposed()) {
            stop();
            return;
          }
          if (isPermanentWatchError(err)) {
            stop();
            reportPermanentError(err);
          }
          /* transient poll errors (network, 429, 5xx, operation-not-ready) retry while visible */
        } finally {
          inflight = false;
        }
      };

      const onVisibilityChange = () => {
        if (stopped || isDisposed()) {
          stop();
          return;
        }
        if (!isHidden()) {
          void tick();
        }
      };

      if (hasDocument) {
        document.addEventListener("visibilitychange", onVisibilityChange);
      }
      timer = setInterval(() => void tick(), 500);
      activeTimers.add(timer);
      activeCleanups.add(stop);
      void tick();
      return stop;
    },
  };
}
