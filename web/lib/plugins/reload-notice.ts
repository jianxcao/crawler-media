const NOTICE_KEY = "cm:plugin-upgrade-reload-notice";
const TTL_MS = 60_000;
const TASK_LIMIT = 12;

export type UpgradeReloadReason = "partial" | "trust-required" | "trust-unavailable";

// Only a display receipt stays in this tab across the document reload. Never
// persist raw request/response errors, passwords, configuration, or tokens.
export function queueUpgradeReloadNotice(
  pluginId: string,
  version: string,
  partial: boolean,
  taskIds: string[],
  reason?: UpgradeReloadReason,
): void {
  try {
    window.sessionStorage.setItem(NOTICE_KEY, JSON.stringify({
      expires: Date.now() + TTL_MS, path: window.location.pathname,
      pluginId, version, partial, taskIds: taskIds.slice(0, TASK_LIMIT), taskCount: taskIds.length,
      reason: reason ?? (partial ? "partial" : undefined),
    }));
  } catch {
    // Some browser policies disallow session storage; reload must still occur.
  }
}

export function takeUpgradeReloadNotice(): { tone: "success" | "info"; message: string } | null {
  try {
    const raw = window.sessionStorage.getItem(NOTICE_KEY);
    if (!raw) return null;
    window.sessionStorage.removeItem(NOTICE_KEY);
    const notice = JSON.parse(raw);
    if (!(notice.expires > Date.now()) || notice.path !== window.location.pathname ||
        typeof notice.pluginId !== "string" || typeof notice.version !== "string" ||
        typeof notice.partial !== "boolean" || !Array.isArray(notice.taskIds) ||
        !notice.taskIds.every((id: unknown) => typeof id === "string")) return null;
    const status = `已升级 ${notice.pluginId} v${notice.version}`;
    if (notice.reason === "trust-required") {
      return { tone: "info", message: status + "。新版本进程插件尚未获得进程执行信任，请在详情页单独授予信任后再启动。" };
    }
    if (notice.reason === "trust-unavailable") {
      return { tone: "info", message: status + "。无法核验进程执行信任状态，请刷新后在详情页核对并启动。" };
    }
    if (!notice.partial) return { tone: "success", message: status };
    if (!notice.taskIds.length) {
      return { tone: "info", message: status + "。未能确认插件或任务均已启动，请核对当前状态。" };
    }
    const rest = notice.taskCount > notice.taskIds.length ? `（共 ${notice.taskCount} 项）` : "";
    return { tone: "info", message: status + "。以下任务尚未确认启动：" + notice.taskIds.join("、") + rest };
  } catch {
    return null;
  }
}
