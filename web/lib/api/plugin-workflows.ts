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
            schedule: { interval_secs: task.schedule.interval_secs ?? 3600 },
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
  readonly configSaved = true;
  readonly savedConfig: PluginConfigView | null;
  readonly restartError: unknown;

  constructor(restartError: unknown, savedConfig: PluginConfigView | null) {
    const detail =
      restartError instanceof Error && restartError.message
        ? `：${restartError.message}`
        : "";
    super(`配置已保存，但插件重新启动失败${detail}`);
    this.name = "PluginConfigRestartError";
    this.restartError = restartError;
    this.savedConfig = savedConfig;
  }
}

function resolveAttribution(
  attribution: { packageHash: string; generation: number } | undefined,
  detail: { package_hash: string; generation: number },
): { packageHash: string; generation: number } | undefined {
  if (!attribution) return undefined;
  if (detail.package_hash === attribution.packageHash) {
    return { packageHash: detail.package_hash, generation: detail.generation };
  }
  return attribution;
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
  if (!detail.enabled && detail.lifecycle !== "enabled") {
    return updatePluginConfig(
      pluginId,
      body,
      detail.revision,
      resolveAttribution(opts.attribution, detail),
    );
  }
  const tasksBefore = await listPluginTasks(pluginId)
    .then((r) => r.items)
    .catch(() => [] as PluginTaskView[]);
  const enabledTaskIds = new Set(tasksBefore.filter((t) => t.enabled).map((t) => t.id));

  let disableInvoked = false;
  try {
    disableInvoked = true;
    const disOp = await disablePlugin(pluginId, detail.revision, "config-live-save");
    ensureOperationSucceeded(await waitOperationTerminal(disOp, 30_000));

    let afterDisable: PluginDetailView | null = null;
    let updated: PluginConfigView | null = null;
    let saveError: unknown = null;
    try {
      afterDisable = await getPluginDetail(pluginId);
      const saveAttribution = resolveAttribution(opts.attribution, afterDisable);
      updated = await updatePluginConfig(pluginId, body, afterDisable.revision, saveAttribution);
    } catch (err) {
      saveError = err;
    }

    let restartError: unknown = null;
    try {
      let reEnableRev: number | string;
      if (updated) {
        reEnableRev = updated.revision;
      } else if (afterDisable) {
        reEnableRev = afterDisable.revision;
      } else {
        const fallbackDetail = await getPluginDetail(pluginId).catch(() => null);
        reEnableRev = fallbackDetail ? fallbackDetail.revision : detail.revision + 1;
      }
      const enOp = await enablePlugin(pluginId, reEnableRev);
      ensureOperationSucceeded(await waitOperationTerminal(enOp, 30_000));
      if (enabledTaskIds.size > 0) {
        const tasksAfter = await listPluginTasks(pluginId)
          .then((r) => r.items)
          .catch(() => [] as PluginTaskView[]);
        for (const t of tasksAfter) {
          if (enabledTaskIds.has(t.id) && !t.enabled) {
            const tOp = await updatePluginTask(
              pluginId,
              t.id,
              {
                enabled: true,
                schedule: { interval_secs: t.schedule.interval_secs ?? 3600 },
                config: t.config ?? {},
              },
              t.definition_revision,
              newIdempotencyKey(),
            );
            ensureOperationSucceeded(await waitOperationTerminal(tOp, 15_000));
          }
        }
      }
    } catch (err) {
      if (!saveError) {
        throw new PluginConfigRestartError(err, updated);
      }
      restartError = err;
    }
    if (saveError) {
      if (restartError) {
        const saveMsg = saveError instanceof Error ? saveError.message : String(saveError);
        const restartMsg =
          restartError instanceof Error && restartError.message
            ? `（${restartError.message}）`
            : "";
        throw new Error(`${saveMsg}；且插件未能自动重新启动，请手动启用${restartMsg}`);
      }
      throw saveError;
    }
    const afterEnable = await getPluginDetail(pluginId).catch(() => null);
    if (afterEnable && updated) {
      return {
        ...updated,
        revision: afterEnable.revision,
        config_revision: afterEnable.config_revision ?? updated.config_revision,
      };
    }
    return updated!;
  } finally {
    if (disableInvoked) {
      notifyPluginsChanged();
    }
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
