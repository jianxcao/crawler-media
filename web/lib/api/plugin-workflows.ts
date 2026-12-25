import { HttpError } from "@/lib/http";

import {
  disablePlugin,
  enablePlugin,
  ensureOperationSucceeded,
  getPluginDetail,
  getPluginRepositoryCatalog,
  ifMatchHeader,
  isPluginConfigEditable,
  listPluginRepositories,
  listPluginTasks,
  newIdempotencyKey,
  type PluginCatalogEntryView,
  type PluginConfigView,
  type PluginDetailView,
  type PluginTaskRevision,
  type PluginTaskView,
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

export class PluginTaskEnableError extends Error {
  constructor(
    readonly stage: "list" | "update",
    readonly pendingTaskIds: string[],
  ) {
    const reason = stage === "list"
      ? "无法确认完整的任务列表，请刷新后检查"
      : "请检查以下任务：" + pendingTaskIds.join("、");
    super("插件已启用，任务未全部启动。" + reason);
    this.name = "PluginTaskEnableError";
  }
}

export async function enablePluginAndTasks(
  pluginId: string,
  expectedRevision: number | string,
): Promise<void> {
  const before = await getPluginDetail(pluginId);
  if (before.id !== pluginId || ifMatchHeader(before.revision) !== ifMatchHeader(expectedRevision)) {
    throw configConflict("插件版本已变更，请刷新后重试");
  }
  return enableSnapshotAndTasks(before);
}

export async function captureUpgradeTasks(pluginId: string, revision: number) {
  const current = await getPluginDetail(pluginId);
  if (current.id !== pluginId || current.revision !== revision || !current.enabled ||
      current.lifecycle !== "enabled" || current.active_operation_id) {
    throw configConflict("升级前插件状态已变更，请刷新后重新预检");
  }
  const tasks = await readLiveTasks(pluginId);
  if (tasks.size < current.task_count) throw new Error("升级前的任务列表不完整，请刷新后重新预检");
  const definitions = [...tasks.values()];
  return { expected: definitions.map(taskRevision), enabled: definitions.filter((task) => task.enabled) };
}

function taskRevision({ id, binding_id, definition_revision }: PluginTaskView): PluginTaskRevision {
  return { task_id: id, binding_id, definition_revision };
}

export async function enableSnapshotAndTasks(
  before: PluginDetailView,
  upgradeTasks?: PluginTaskView[],
): Promise<void> {
  if (!isPluginConfigEditable(before) || !before.package_hash ||
      !Number.isSafeInteger(before.generation) || !Number.isSafeInteger(before.revision)) {
    throw configConflict("插件状态已变更，请刷新后重试");
  }
  const op = await enablePlugin(before.id, before.revision);
  ensureOperationSucceeded(await waitOperationTerminal(op, 30_000));
  try {
    let detail: PluginDetailView;
    let tasks: Map<string, PluginTaskView>;
    try {
      detail = await getPluginDetail(before.id);
      // The operation's revision is not the plugin revision. Never take the
      // generation from an intervening disable/re-enable or package switch.
      if (!matchesTransition(before, detail, true)) throw new Error("插件状态已变更");
      tasks = await readLiveTasks(before.id);
      if (tasks.size < detail.task_count) throw new Error("任务列表不完整");
    } catch {
      throw new PluginTaskEnableError("list", []);
    }
    const pending: string[] = [];
    const updated: PluginTaskView[] = [];
    for (const previous of upgradeTasks ?? tasks.values()) {
      const task = tasks.get(previous.id);
      // Draining an enabled plugin and committing the switch each increment
      // the definition once. Any extra edit or replacement needs a new decision.
      if (!task || task.binding_id !== previous.binding_id ||
          (upgradeTasks && task.definition_revision !== previous.definition_revision + 2)) {
        pending.push(previous.id);
        continue;
      }
      if (task.enabled) {
        if (task.projection_pending !== false) pending.push(task.id);
        continue;
      }
      try {
        await enableBoundTask(detail, task);
        updated.push(task);
      } catch {
        pending.push(task.id);
      }
    }
    pending.push(...await unconfirmedTaskProjections(detail.id, updated));
    if (pending.length) throw new PluginTaskEnableError("update", pending);
  } finally {
    notifyPluginsChanged();
  }
}

async function enableBoundTask(detail: PluginDetailView, task: PluginTaskView) {
  const interval = task.schedule?.interval_secs;
  if ((interval !== null && !Number.isSafeInteger(interval)) || task.config == null) {
    throw new Error("无法确认任务配置");
  }
  const op = await updatePluginTask(
    detail.id,
    task.id,
    {
      enabled: true,
      schedule: { interval_secs: interval },
      config: task.config,
      restore_precondition: { binding_id: task.binding_id, generation: detail.generation },
    },
    task.definition_revision,
    newIdempotencyKey(),
  );
  ensureOperationSucceeded(await waitOperationTerminal(op, 15_000));
}

// A successful task-update is a durable definition receipt, not a Jobs
// receipt. Verify once after independent updates, without rewriting or polling.
async function unconfirmedTaskProjections(pluginId: string, updated: PluginTaskView[]): Promise<string[]> {
  if (!updated.length) return [];
  let current: Awaited<ReturnType<typeof readLiveTasks>>;
  try {
    current = await readLiveTasks(pluginId);
  } catch {
    return updated.map((task) => task.id);
  }
  return updated.filter((task) => {
    const now = current.get(task.id);
    return !now?.enabled || now.binding_id !== task.binding_id ||
      now.definition_revision !== task.definition_revision + 1 || now.projection_pending !== false;
  }).map((task) => task.id);
}

export class PluginConfigRestartError extends Error {
  readonly configSaved: boolean;

  constructor(
    readonly restartError: unknown,
    readonly savedConfig: PluginConfigView | null,
    readonly stage: "enable" | "verify-restart" | "restore-tasks",
    readonly pendingTaskIds: string[],
    saveError?: unknown,
  ) {
    const saved = savedConfig
      ? "配置已保存"
      : saveError instanceof Error ? saveError.message : "配置保存失败";
    const failure = stage === "enable"
      ? savedConfig ? "插件重新启动失败" : "插件未能自动重新启动，请手动启用"
      : stage === "verify-restart"
        ? "无法确认插件重新启动后的状态，请刷新核对" +
          (pendingTaskIds.length ? "，以下任务尚未恢复：" + pendingTaskIds.join("、") : "")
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

export async function readLiveTasks(pluginId: string, signal?: AbortSignal) {
  const tasks = new Map<string, PluginTaskView>();
  const seen = new Set<string>();
  let cursor: string | null = null;
  do {
    const page = await listPluginTasks(pluginId, cursor, signal);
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
): Promise<{ pending: string[]; restored: Map<string, PluginTaskRevision>; current: Map<string, PluginTaskView> }> {
  const pending: string[] = [];
  const updated: PluginTaskView[] = [];
  for (const previous of enabled) {
    const task = current.get(previous.id);
    if (!task || task.binding_id !== previous.binding_id) {
      pending.push(previous.id);
      continue;
    }
    // Config saves may adjust a periodic interval, but must not restore a
    // previously manual binding as scheduled, even with a valid write receipt.
    if (previous.schedule?.interval_secs === null && task.schedule?.interval_secs !== null) {
      pending.push(task.id);
      continue;
    }
    if (task.enabled) {
      if (task.projection_pending !== false) pending.push(task.id);
      continue;
    }
    if (!observedAfterOwnWrites(previous, task, change)) {
      pending.push(previous.id);
      continue;
    }
    try {
      // A config save may have changed the interval and the definition revision.
      await enableBoundTask(restarted, task);
      updated.push(task);
    } catch {
      // Independent bindings can still be restored; report all incomplete IDs together.
      pending.push(previous.id);
    }
  }
  const unconfirmed = new Set(await unconfirmedTaskProjections(restarted.id, updated));
  const restored = new Map(updated.filter(({ id }) => !unconfirmed.has(id)).map((task) => [
    task.id, { ...taskRevision(task), definition_revision: task.definition_revision + 1 },
  ]));
  return { pending: [...pending, ...unconfirmed], restored, current };

}

function verifiedRollbackTasks(
  expectedTasks: PluginTaskRevision[],
  enabledIds: Set<string>,
  current: Map<string, PluginTaskView>,
  restored: Map<string, PluginTaskRevision>,
): PluginTaskRevision[] | null {
  if (current.size !== expectedTasks.length) return null;
  const tasks: PluginTaskRevision[] = [];
  for (const row of expectedTasks) {
    if (enabledIds.has(row.task_id)) {
      const next = restored.get(row.task_id);
      if (!next) return null;
      tasks.push(next);
      continue;
    }
    const observed = current.get(row.task_id);
    if (!observed || observed.binding_id !== row.binding_id ||
        observed.definition_revision !== row.definition_revision + 1) {
      return null;
    }
    tasks.push({ ...row, definition_revision: row.definition_revision + 1 });
  }
  return tasks;
}

export interface PluginConfigRollbackBaseline {
  revision: number;
  config_revision: number;
  generation: number;
  package_hash: string;
  tasks: PluginTaskRevision[];
}

export async function savePluginConfigLive(
  pluginId: string,
  body: {
    schema_revision: string;
    values: Record<string, unknown>;
  },
  opts: {
    expectedRevision: number | string;
    isRunning: boolean;
    expectedTasks?: PluginTaskRevision[];
    attribution?: { packageHash: string; generation: number };
    onRolledBack?: (baseline: PluginConfigRollbackBaseline) => void;
  },
): Promise<PluginConfigView> {
  if (!opts.isRunning) {
    if (!opts.expectedTasks) throw configConflict("无法确认草稿中的插件任务版本，请先刷新核对");
    return updatePluginConfig(
      pluginId, { ...body, expected_tasks: opts.expectedTasks }, opts.expectedRevision, opts.attribution,
    );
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
  const expectedTasks = Array.from(tasks.values(), taskRevision);
  if (opts.expectedTasks) {
    const draft = new Map(opts.expectedTasks.map((record) => [record.task_id, record]));
    if (draft.size !== opts.expectedTasks.length || draft.size !== tasks.size ||
        expectedTasks.some((record) => {
          const old = draft.get(record.task_id);
          return old?.binding_id !== record.binding_id || old.definition_revision !== record.definition_revision;
        })) {
      throw configConflict("打开草稿后任务已变更，未停用插件，请刷新并核对周期");
    }
  }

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
          { ...body, expected_tasks: expectedTasks.map((row) => ({
            ...row, definition_revision: row.definition_revision + 1,
          })) },
          disabled.revision,
          opts.attribution ? { packageHash: disabled.package_hash, generation: disabled.generation } : undefined,
        );
      } catch (error) {
        if (isPluginConfigConflict(error)) {
          throw configConflict("插件已停用，但配置或任务已变更，未写入草稿，请核对插件和任务状态");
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

    const restarted = await getPluginDetail(pluginId).catch((error) => {
      throw new PluginConfigRestartError(error, updated, "verify-restart", taskIds, saveError);
    });
    if (!matchesTransition(disabled, restarted, true, updated)) {
      const prefix = updated ? "配置已保存，但" : "";
      const warning = taskIds.length ? `，请核对未恢复的任务：${taskIds.join("、")}` : "";
      throw configConflict(`${prefix}插件或配置已变更，请刷新确认${warning}`);
    }
    if (updated) updated = { ...updated, revision: restarted.revision };
    let recovery: Awaited<ReturnType<typeof restoreLiveTasks>> | null = null;
    if (enabled.length > 0) {
      try {
        recovery = await restoreLiveTasks(
          restarted, enabled, await readLiveTasks(pluginId), updated?.task_revision_change,
        );
      } catch (error) {
        throw new PluginConfigRestartError(error, updated, "restore-tasks", taskIds, saveError);
      }
      if (updated) {
        // Advance only task versions confirmed to come from our own restore,
        // not an arbitrary later observation that may contain another edit.
        updated = { ...updated, tasks: updated.tasks.map((task) =>
          recovery?.restored.get(task.task_id) ?? task,
        ) };
      }
      if (recovery.pending.length > 0) {
        throw new PluginConfigRestartError(null, updated, "restore-tasks", recovery.pending, saveError);
      }
    }
    if (!updated) {
      if (opts.onRolledBack) {
        const current = recovery?.current ?? (expectedTasks.length > 0
          ? await readLiveTasks(pluginId).catch(() => null)
          : new Map<string, PluginTaskView>());
        const proven = current
          ? verifiedRollbackTasks(expectedTasks, new Set(taskIds), current, recovery?.restored ?? new Map())
          : null;
        if (proven) {
          opts.onRolledBack({
            revision: restarted.revision,
            config_revision: restarted.config_revision,
            generation: restarted.generation,
            package_hash: restarted.package_hash,
            tasks: proven,
          });
        }
      }
      throw saveError;
    }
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
