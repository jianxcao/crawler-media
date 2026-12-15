import { HttpError } from "@/lib/http";

import {
  disablePlugin,
  enablePlugin,
  ensureOperationSucceeded,
  getPluginDetail,
  getPluginRepositoryCatalog,
  listPluginRepositories,
  listPluginTasks,
  newIdempotencyKey,
  type PluginCatalogEntryView,
  type PluginConfigView,
  type PluginDetailView,
  type PluginTaskView,
  type SecretWriteAction,
  updatePluginConfig,
  updatePluginTask,
  waitOperationTerminal,
} from "./plugins";

export const PLUGINS_CHANGED_EVENT = "cm:plugins-changed";

export function notifyPluginsChanged(): void {
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent(PLUGINS_CHANGED_EVENT));
  }
}

export async function enablePluginAndTasks(
  pluginId: string,
  expectedRevision: number | string,
): Promise<void> {
  const op = await enablePlugin(pluginId, expectedRevision);
  ensureOperationSucceeded(await waitOperationTerminal(op, 30_000));
  try {
    const { items } = await listPluginTasks(pluginId);
    for (const task of items) {
      if (!task.enabled) {
        const taskOp = await updatePluginTask(
          pluginId,
          task.id,
          {
            enabled: true,
            schedule: { interval_secs: task.schedule.interval_secs },
            config: task.config ?? {},
          },
          task.definition_revision,
          newIdempotencyKey(),
        );
        ensureOperationSucceeded(await waitOperationTerminal(taskOp, 15_000));
      }
    }
  } catch {
    // Task auto-enable is best-effort for plugins without scheduled tasks
  }
  notifyPluginsChanged();
}

export class PluginConfigRestartError extends Error {
  readonly configSaved: boolean;

  constructor(
    readonly restartError: unknown,
    readonly savedConfig: PluginConfigView | null,
    readonly stage: "enable" | "restore-tasks",
    readonly pendingTaskIds: string[],
    saveError?: unknown,
  ) {
    const saved = savedConfig
      ? "配置已保存"
      : saveError instanceof Error ? saveError.message : "配置保存失败";
    const failure = stage === "enable"
      ? savedConfig ? "插件重新启动失败" : "插件未能自动重新启动，请手动启用"
      : "插件已重新启动，以下任务尚未恢复：" + pendingTaskIds.join("、");
    const reason = restartError instanceof Error ? `（${restartError.message}）` : "";
    super(`${saved}，但${failure}${reason}`);
    this.name = "PluginConfigRestartError";
    this.configSaved = savedConfig !== null;
  }
}

export function isPluginConfigConflict(error: unknown): boolean {
  const cause = error instanceof PluginConfigRestartError ? error.restartError : error;
  return cause instanceof HttpError && cause.status === 409;
}

function configConflict(message: string): HttpError {
  return new HttpError(message, 409, { error: { code: "plugin.revision_conflict" } });
}

// Both begin and finalize advance revision; only begin advances generation.
// Check the observed version, never synthesize an If-Match for a recovery write.
function matchesTransition(
  before: PluginDetailView,
  after: PluginDetailView,
  enabled: boolean,
  saved?: PluginConfigView | null,
): boolean {
  return after.id === before.id && after.package_hash === before.package_hash &&
    after.revision === (saved ?? before).revision + 2 &&
    after.config_revision === (saved ?? before).config_revision &&
    Number.isSafeInteger(after.generation) && after.generation === before.generation + 1 &&
    !after.active_operation_id && after.enabled === enabled &&
    after.lifecycle === (enabled ? "enabled" : "disabled");
}

async function readLiveTasks(pluginId: string) {
  const tasks = new Map<string, PluginTaskView>();
  const seen = new Set<string>();
  let cursor: string | null = null;
  do {
    const page = await listPluginTasks(pluginId, cursor);
    if (!Array.isArray(page.items)) throw new Error("任务列表格式无效");
    for (const task of page.items) {
      if (task?.plugin_id !== pluginId || typeof task.id !== "string" || !task.id ||
          typeof task.binding_id !== "string" || !task.binding_id ||
          !Number.isSafeInteger(task.definition_revision) || task.definition_revision <= 0 ||
          typeof task.enabled !== "boolean" || tasks.has(task.id)) {
        throw new Error("无法确认插件任务身份，请刷新重试");
      }
      tasks.set(task.id, task);
    }
    cursor = page.next_cursor;
    if (cursor !== null) {
      if (!cursor || typeof cursor !== "string" || !page.items.length || seen.has(cursor)) {
        throw new Error("插件任务列表不完整，请刷新重试");
      }
      seen.add(cursor);
    }
  } while (cursor !== null);
  return tasks;
}

function observedAfterOwnWrites(
  previous: PluginTaskView,
  current: PluginTaskView,
  change: PluginConfigView["task_revision_change"],
): boolean {
  // The disable transaction first compared the complete binding set and
  // incremented every task once. Only extend that proof with this PUT's receipt.
  const closedRevision = previous.definition_revision + 1;
  if (change?.task_id !== current.id) return current.definition_revision === closedRevision;
  return change.binding_id === previous.binding_id &&
    change.previous_definition_revision === closedRevision &&
    change.definition_revision === closedRevision + 1 &&
    current.definition_revision === change.definition_revision;
}

async function restoreLiveTasks(
  restarted: PluginDetailView,
  enabled: PluginTaskView[],
  current: Map<string, PluginTaskView>,
  change: PluginConfigView["task_revision_change"],
): Promise<string[]> {
  const pending: string[] = [];
  for (const previous of enabled) {
    const task = current.get(previous.id);
    if (!task || task.binding_id !== previous.binding_id) {
      pending.push(previous.id);
      continue;
    }
    if (task.enabled) continue;
    const interval = task.schedule?.interval_secs;
    if ((interval !== null && (typeof interval !== "number" || !Number.isSafeInteger(interval))) ||
        !observedAfterOwnWrites(previous, task, change) || task.config == null) {
      pending.push(previous.id);
      continue;
    }
    try {
      // A config save may have changed the interval and the definition revision.
      const op = await updatePluginTask(
        restarted.id,
        task.id,
        {
          enabled: true,
          schedule: { interval_secs: interval },
          config: task.config,
          restore_precondition: { binding_id: previous.binding_id, generation: restarted.generation },
        },
        task.definition_revision,
        newIdempotencyKey(),
      );
      ensureOperationSucceeded(await waitOperationTerminal(op, 15_000));
    } catch {
      // Independent bindings can still be restored; report all incomplete IDs together.
      pending.push(previous.id);
    }
  }
  return pending;
}

export async function savePluginConfigLive(
  pluginId: string,
  body: {
    schema_revision: string;
    values: Record<string, unknown>;
    secrets?: Record<string, SecretWriteAction>;
    site_id?: string;
  },
  opts: {
    expectedRevision: number | string;
    isRunning: boolean;
    attribution?: { packageHash: string; generation: number };
  },
): Promise<PluginConfigView> {
  if (!opts.isRunning) {
    return updatePluginConfig(pluginId, body, opts.expectedRevision, opts.attribution);
  }
  const detail = await getPluginDetail(pluginId);
  if (detail.id !== pluginId || String(detail.revision) !== String(opts.expectedRevision) ||
      !detail.enabled || detail.lifecycle !== "enabled" || detail.active_operation_id ||
      (opts.attribution && (detail.package_hash !== opts.attribution.packageHash ||
        detail.generation !== opts.attribution.generation))) {
    throw configConflict("插件配置或运行状态已变更，请先核对最新版本");
  }
  const tasks = await readLiveTasks(pluginId);
  // Detail counts one capped page, so this is a lower bound, not an exact total.
  if (tasks.size < detail.task_count) throw new Error("插件任务列表不完整，请刷新重试");
  const expectedTasks = Array.from(
    tasks.values(),
    ({ id, binding_id, definition_revision }) => ({ task_id: id, binding_id, definition_revision }),
  );
  const enabled = Array.from(tasks.values()).filter((task) => task.enabled);
  const taskIds = enabled.map((task) => task.id);

  try {
    const disOp = await disablePlugin(
      pluginId, opts.expectedRevision, "config-live-save", expectedTasks,
    ).catch((error) => {
      if (isPluginConfigConflict(error)) {
        throw configConflict("插件状态或任务已变更，未停用插件，请先核对最新版本");
      }
      throw error;
    });
    ensureOperationSucceeded(await waitOperationTerminal(disOp, 30_000));

    let saveError: unknown;
    const disabled = await getPluginDetail(pluginId).catch(async (error) => {
      // A second observation permits recovery only, not an unverified config write.
      saveError = error instanceof Error ? error : new Error("读取插件状态失败");
      return getPluginDetail(pluginId).catch(() => {
        const reason = error instanceof Error ? error.message : "读取插件状态失败";
        throw new Error(`${reason}；无法确认停用后的版本，请核对插件和任务状态`);
      });
    });
    if (!matchesTransition(detail, disabled, false)) {
      throw configConflict("停用后插件或配置已变更，未写入草稿，请核对插件和任务状态");
    }

    let updated: PluginConfigView | null = null;
    if (!saveError) {
      try {
        updated = await updatePluginConfig(
          pluginId,
          body,
          disabled.revision,
          opts.attribution ? { packageHash: disabled.package_hash, generation: disabled.generation } : undefined,
        );
      } catch (error) {
        if (isPluginConfigConflict(error)) {
          throw configConflict("插件配置已变更，未写入草稿，请核对插件和任务状态");
        }
        saveError = error instanceof Error ? error : new Error("配置保存失败");
      }
    }

    try {
      const enOp = await enablePlugin(pluginId, (updated ?? disabled).revision);
      ensureOperationSucceeded(await waitOperationTerminal(enOp, 30_000));
    } catch (error) {
      throw new PluginConfigRestartError(error, updated, "enable", taskIds, saveError);
    }

    const restarted = await getPluginDetail(pluginId).catch(() => null);
    if (restarted && !matchesTransition(disabled, restarted, true, updated)) {
      const prefix = updated ? "配置已保存，但" : "";
      const warning = taskIds.length ? `，请核对未恢复的任务：${taskIds.join("、")}` : "";
      throw configConflict(`${prefix}插件或配置已变更，请刷新确认${warning}`);
    }
    if (updated && restarted) updated = { ...updated, revision: restarted.revision };
    if (enabled.length > 0) {
      let pending: string[];
      try {
        if (!restarted) throw new Error("无法确认重启后的插件版本");
        pending = await restoreLiveTasks(
          restarted, enabled, await readLiveTasks(pluginId), updated?.task_revision_change,
        );
      } catch (error) {
        throw new PluginConfigRestartError(error, updated, "restore-tasks", taskIds, saveError);
      }
      if (pending.length > 0) {
        throw new PluginConfigRestartError(null, updated, "restore-tasks", pending, saveError);
      }
    }
    if (!updated) throw saveError;
    return updated;
  } finally {
    notifyPluginsChanged();
  }
}

export interface PluginMarketUpdateInfo {
  repoId: string;
  entry: PluginCatalogEntryView;
}

export async function listMarketUpdates(
  signal?: AbortSignal,
): Promise<Map<string, PluginMarketUpdateInfo>> {
  const updates = new Map<string, PluginMarketUpdateInfo>();
  try {
    const { repositories } = await listPluginRepositories({ signal });
    const enabled = repositories.filter((r) => r.enabled);
    const catalogs = await Promise.all(
      enabled.map((repo) =>
        getPluginRepositoryCatalog(repo.id, { signal })
          .then((cat) => ({ repoId: repo.id, cat }))
          .catch(() => null),
      ),
    );
    for (const item of catalogs) {
      if (!item) continue;
      for (const entry of item.cat.plugins) {
        if (entry.update_available && !updates.has(entry.id)) {
          updates.set(entry.id, { repoId: item.repoId, entry });
        }
      }
    }
  } catch {
    // Non-fatal: market may be offline
  }
  return updates;
}
