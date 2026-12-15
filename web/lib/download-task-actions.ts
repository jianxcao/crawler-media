import type { DownloadTask } from "@/lib/api/downloaders";

export function canActOnDownloadTask(task: Pick<DownloadTask, "actionable" | "id">): boolean {
  return task.actionable === true && typeof task.id === "string" && task.id.length > 0;
}

/** 只处理服务端已拒绝的旧投递；不把其它冲突或未知执行结果当成可重新确认。 */
export function isStaleDownloadTaskError(cause: unknown): boolean {
  if (!cause || typeof cause !== "object") return false;
  const error = cause as { status?: unknown; details?: { error?: { code?: unknown } } };
  return error.status === 409 && error.details?.error?.code === "task.stale";
}

/** 只有可操作的投递进入救援窗口后，才提供立即换种。 */
export function shouldOfferInlineReplacement(task: DownloadTask): boolean {
  const stalledOrError =
    task.state === "stalled" || task.state === "error" || task.state === "missing";
  return canActOnDownloadTask(task) && stalledOrError;
}
