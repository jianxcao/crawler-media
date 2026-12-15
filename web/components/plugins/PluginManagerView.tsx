"use client";

import { useCallback, useEffect, useRef, useState } from "react";
import type React from "react";
import { Link } from "react-router-dom";

import { useConfirm, useToast } from "@/components/feedback";
import { PluginAdvancedSettingsModal } from "@/components/plugins/PluginAdvancedSettingsModal";
import { PluginMarketTab } from "@/components/plugins/PluginMarketTab";
import {
  type PendingUpgradeReauth,
  PluginUpgradeReauthModal,
} from "@/components/plugins/PluginUpgradeReauthModal";
import {
  PluginUploadModal,
  prepareUpgradeWithSavedConfig,
  runPreparedInstallOrUpgrade,
} from "@/components/plugins/PluginUploadModal";
import {
  disablePlugin,
  enablePluginAndTasks,
  ensureOperationSucceeded,
  extractHttpErrorCode,
  listMarketUpdates,
  listPlugins,
  notifyPluginsChanged,
  type PluginMarketUpdateInfo,
  type PluginSummaryView,
  uninstallPlugin,
  waitOperationTerminal,
} from "@/lib/api/plugins";
import { evictPluginFederationCache } from "@/lib/plugins/federation-loader";
import { useTabParam } from "@/lib/use-tab-param";

const TABS = [
  { id: "installed", label: "已安装" },
  { id: "market", label: "插件市场" },
] as const;

type ManagerTab = (typeof TABS)[number]["id"];

const STATUS_BADGE: Record<string, { text: string; cls: string }> = {
  enabled: { text: "运行中", cls: "border-emerald-400/30 bg-emerald-400/15 text-emerald-300" },
  disabled: { text: "已停用", cls: "border-white/15 bg-white/[0.06] text-[var(--text-muted)]" },
  "installed-disabled": { text: "已停用", cls: "border-white/15 bg-white/[0.06] text-[var(--text-muted)]" },
  failed: { text: "异常", cls: "border-[#ff6b6b]/30 bg-[#ff6b6b]/15 text-[#ff6b6b]" },
  draining: { text: "处理中", cls: "border-amber-400/30 bg-amber-400/15 text-amber-300" },
  enabling: { text: "启动中", cls: "border-amber-400/30 bg-amber-400/15 text-amber-300" },
};

const UPGRADE_RECOVERY_CODES = new Set([
  "plugin.state_schema_mismatch",
  "plugin.state_schema_incompatible",
  "plugin.config_invalid",
]);

export function PluginManagerView() {
  const toast = useToast();
  const confirm = useConfirm();
  const [tab, setTab] = useTabParam<ManagerTab>(TABS.map((t) => t.id), "installed");
  const [plugins, setPlugins] = useState<PluginSummaryView[]>([]);
  const [marketUpdates, setMarketUpdates] = useState<Map<string, PluginMarketUpdateInfo>>(new Map());
  const [loading, setLoading] = useState(true);
  const [busyIds, setBusyIds] = useState<Set<string>>(() => new Set());
  const [marketRefreshKey, setMarketRefreshKey] = useState(0);
  const [error, setError] = useState<string | null>(null);
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [uploadOpen, setUploadOpen] = useState(false);
  const [upgradeReauth, setUpgradeReauth] = useState<PendingUpgradeReauth | null>(null);
  const updatesAbortRef = useRef<AbortController | null>(null);
  const updatesSeqRef = useRef(0);

  const userPlugins = plugins.filter((p) => p.source !== "builtin");

  const markBusy = useCallback((id: string) => {
    setBusyIds((prev) => {
      if (prev.has(id)) return prev;
      const next = new Set(prev);
      next.add(id);
      return next;
    });
  }, []);

  const unmarkBusy = useCallback((id: string) => {
    setBusyIds((prev) => {
      if (!prev.has(id)) return prev;
      const next = new Set(prev);
      next.delete(id);
      return next;
    });
  }, []);

  const loadInstalled = useCallback(async () => {
    setError(null);
    try {
      setPlugins((await listPlugins()).items);
    } catch (err) {
      setError((err as Error).message || "无法加载插件列表");
    } finally {
      setLoading(false);
    }
  }, []);

  const refreshMarketUpdates = useCallback(async () => {
    updatesAbortRef.current?.abort();
    const ac = new AbortController();
    updatesAbortRef.current = ac;
    const seq = ++updatesSeqRef.current;
    const updates = await listMarketUpdates(ac.signal);
    if (!ac.signal.aborted && seq === updatesSeqRef.current) {
      setMarketUpdates(updates);
    }
  }, []);

  const loadInstalledAndUpdates = useCallback(async () => {
    await Promise.all([loadInstalled(), refreshMarketUpdates()]);
  }, [loadInstalled, refreshMarketUpdates]);

  const refreshAll = useCallback(async () => {
    if (tab === "market") {
      setMarketRefreshKey((k) => k + 1);
      await loadInstalled();
    } else {
      await loadInstalledAndUpdates();
    }
  }, [tab, loadInstalled, loadInstalledAndUpdates]);

  useEffect(() => {
    void loadInstalled();
  }, [loadInstalled]);

  useEffect(() => {
    if (tab !== "installed") return;
    void refreshMarketUpdates();
    return () => {
      updatesSeqRef.current += 1;
      updatesAbortRef.current?.abort();
    };
  }, [tab, refreshMarketUpdates]);

  useEffect(
    () => () => {
      updatesSeqRef.current += 1;
      updatesAbortRef.current?.abort();
    },
    [],
  );

  async function toggleLifecycle(plugin: PluginSummaryView) {
    if (busyIds.has(plugin.id)) return;
    const enabling = !plugin.enabled;
    if (!enabling) {
      const ok = await confirm({
        title: `停用插件「${plugin.name}」？`,
        description: "停用后将暂停定时任务与页面功能，配置与数据会保留。",
        confirmLabel: "停用",
      });
      if (!ok) return;
    }
    markBusy(plugin.id);
    try {
      if (enabling) {
        await enablePluginAndTasks(plugin.id, plugin.revision);
        toast.success(`已启动 ${plugin.name}`);
      } else {
        const op = await disablePlugin(plugin.id, plugin.revision, "admin-ui-toggle");
        ensureOperationSucceeded(await waitOperationTerminal(op, 30_000));
        toast.success(`已停用 ${plugin.name}`);
      }
    } catch (err) {
      toast.error((err as Error).message || "操作失败");
    } finally {
      notifyPluginsChanged();
      await loadInstalled();
      unmarkBusy(plugin.id);
    }
  }

  async function handleOneClickUpdate(plugin: PluginSummaryView, update: PluginMarketUpdateInfo) {
    if (busyIds.has(plugin.id)) return;
    markBusy(plugin.id);
    let awaitingReauth = false;
    try {
      const { prep, baseRevision } = await prepareUpgradeWithSavedConfig(
        plugin.id,
        { repo_id: update.repoId, version: update.entry.version },
        "preserve",
        false,
      );
      if (prep.impact.requires_reauth) {
        awaitingReauth = true;
        setUpgradeReauth({
          pluginId: plugin.id,
          pluginName: plugin.name,
          targetVersion: update.entry.version,
          upgradePrep: prep,
          baseRevision,
          autoEnable: plugin.enabled,
          password: "",
          executing: false,
          error: null,
        });
        return;
      }
      const res = await runPreparedInstallOrUpgrade({
        installPrep: null,
        upgradePrep: prep,
        upgradeBaseRev: baseRevision,
        selectedCaps: new Set(prep.grant_diff.required),
        reauthPassword: "",
        autoEnable: plugin.enabled,
      });
      if (res.enableWarning) {
        toast.info(`已更新 ${plugin.name} 到 v${update.entry.version}，但自动启动失败：${res.enableWarning}`);
      } else {
        toast.success(`已更新 ${plugin.name} 到 v${update.entry.version}`);
      }
    } catch (err) {
      const code = extractHttpErrorCode(err);
      if (code && UPGRADE_RECOVERY_CODES.has(code)) {
        toast.info("该版本需要重置状态或使用新版默认配置，请前往「插件市场」确认更新");
        setTab("market");
      } else {
        toast.error((err as Error).message || "更新失败");
      }
    } finally {
      if (!awaitingReauth) {
        notifyPluginsChanged();
        await loadInstalledAndUpdates();
      }
      unmarkBusy(plugin.id);
    }
  }

  async function handleConfirmUpgradeReauth(e: React.FormEvent) {
    e.preventDefault();
    if (!upgradeReauth) return;
    const current = upgradeReauth;
    setUpgradeReauth((cur) => (cur ? { ...cur, executing: true, error: null } : null));
    try {
      const res = await runPreparedInstallOrUpgrade({
        installPrep: null,
        upgradePrep: current.upgradePrep,
        upgradeBaseRev: current.baseRevision,
        selectedCaps: new Set(current.upgradePrep.grant_diff.required),
        reauthPassword: current.password,
        autoEnable: current.autoEnable,
      });
      if (res.enableWarning) {
        toast.info(`已更新 ${current.pluginName} 到 v${current.targetVersion}，但自动启动失败：${res.enableWarning}`);
      } else {
        toast.success(`已更新 ${current.pluginName} 到 v${current.targetVersion}`);
      }
      setUpgradeReauth(null);
      notifyPluginsChanged();
      await loadInstalledAndUpdates();
    } catch (err) {
      setUpgradeReauth((cur) =>
        cur ? { ...cur, executing: false, error: (err as Error).message || "更新失败" } : null,
      );
    }
  }

  async function handleUninstall(plugin: PluginSummaryView) {
    if (busyIds.has(plugin.id)) return;
    const res = await confirm({
      title: `卸载插件「${plugin.name}」？`,
      description: "卸载后将移除插件版本与授权。",
      confirmLabel: "卸载",
      tone: "danger",
      checkbox: { label: "同时删除插件私有数据", description: "一并清除该插件保存的配置、密钥和状态数据" },
    });
    if (!res.ok) return;
    markBusy(plugin.id);
    try {
      const op = await uninstallPlugin(plugin.id, res.checked, plugin.revision);
      ensureOperationSucceeded(await waitOperationTerminal(op, 30_000));
      evictPluginFederationCache(plugin.id);
      toast.success(`已卸载 ${plugin.name}`);
    } catch (err) {
      toast.error((err as Error).message || "卸载失败");
    } finally {
      notifyPluginsChanged();
      await loadInstalledAndUpdates();
      unmarkBusy(plugin.id);
    }
  }

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex flex-wrap gap-1.5" role="tablist" aria-label="插件管理分区">
          {TABS.map((t) => (
            <button
              key={t.id}
              type="button"
              role="tab"
              aria-selected={tab === t.id}
              onClick={() => setTab(t.id)}
              className={`rounded-full px-3.5 py-1.5 text-sub font-medium transition-colors ${
                tab === t.id
                  ? "bg-white/[0.14] text-white"
                  : "text-[var(--text-muted)] hover:bg-white/[0.07] hover:text-[var(--text)]"
              }`}
            >
              {t.id === "installed" ? `${t.label} (${userPlugins.length})` : t.label}
            </button>
          ))}
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <button type="button" onClick={() => setAdvancedOpen(true)} className="btn-glass px-3.5 py-1.5 text-sub font-medium">
            仓库源
          </button>
          <button type="button" onClick={() => void refreshAll()} className="btn-glass px-3.5 py-1.5 text-sub font-medium">
            刷新
          </button>
        </div>
      </div>

      {tab === "installed" ? (
        <>
          {error && (
            <div role="alert" className="rounded-xl border border-[#ff6b6b]/30 bg-[#ff6b6b]/10 px-4 py-3 text-sub text-[#ff6b6b]">
              {error}
            </div>
          )}
          {loading ? (
            <div className="rounded-xl border border-white/10 bg-white/[0.03] p-6 text-sub text-[var(--text-muted)]">
              正在加载已安装插件…
            </div>
          ) : userPlugins.length === 0 ? (
            <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-white/10 bg-white/[0.03] p-6 text-sub text-[var(--text-muted)]">
              <span>暂未安装任何插件，前往「插件市场」即可一键安装。</span>
              <button type="button" onClick={() => setTab("market")} className="btn-accent rounded-full px-4 py-1.5 text-sub font-semibold">
                浏览插件市场
              </button>
            </div>
          ) : (
            <div className="divide-y divide-white/[0.06] overflow-hidden rounded-xl border border-white/[0.08] bg-white/[0.03]">
              {userPlugins.map((plugin) => {
                const status = STATUS_BADGE[plugin.lifecycle] ?? STATUS_BADGE.disabled;
                const busy = busyIds.has(plugin.id);
                const update = marketUpdates.get(plugin.id);
                return (
                  <div key={plugin.id} className="flex flex-wrap items-center justify-between gap-4 px-5 py-4 transition-colors hover:bg-white/[0.03]">
                    <div className="min-w-0 flex-1 space-y-1">
                      <div className="flex flex-wrap items-center gap-2">
                        <Link
                          to={`/plugin-apps/${encodeURIComponent(plugin.id)}`}
                          className="text-body font-semibold text-[var(--text)] hover:underline"
                        >
                          {plugin.name}
                        </Link>
                        <span className="rounded-full border border-white/10 bg-white/[0.04] px-2 py-0.5 text-micro text-[var(--text-muted)]">
                          v{plugin.version}
                        </span>
                        <span className={`rounded-full border px-2 py-0.5 text-micro font-medium ${status.cls}`}>
                          {status.text}
                        </span>
                        {update && (
                          <span className="rounded-full border border-amber-400/30 bg-amber-400/15 px-2 py-0.5 text-micro font-medium text-amber-200">
                            可更新 v{update.entry.version}
                          </span>
                        )}
                      </div>
                      {plugin.lifecycle === "failed" && plugin.failure_reason && (
                        <p className="text-caption text-[#ff6b6b]">{plugin.failure_reason}</p>
                      )}
                    </div>
                    <div className="flex shrink-0 flex-wrap items-center gap-2">
                      <Link to={`/plugin-apps/${encodeURIComponent(plugin.id)}`} className="btn-accent rounded-full px-3.5 py-1.5 text-caption font-semibold">
                        打开
                      </Link>
                      <Link to={`/plugin-apps/${encodeURIComponent(plugin.id)}?tab=config`} className="btn-glass px-3 py-1.5 text-caption font-medium">
                        配置
                      </Link>
                      <button
                        type="button"
                        disabled={busy}
                        onClick={() => void toggleLifecycle(plugin)}
                        className="btn-glass px-3 py-1.5 text-caption font-medium disabled:opacity-50"
                      >
                        {busy ? "处理中…" : plugin.enabled ? "停用" : "启动"}
                      </button>
                      {update && (
                        <button
                          type="button"
                          disabled={busy}
                          onClick={() => void handleOneClickUpdate(plugin, update)}
                          className="btn-glass border-amber-400/35 bg-amber-400/15 px-3 py-1.5 text-caption font-medium text-amber-200 disabled:opacity-50"
                        >
                          更新
                        </button>
                      )}
                      <button
                        type="button"
                        disabled={busy}
                        onClick={() => void handleUninstall(plugin)}
                        className="btn-glass btn-glass--danger px-3 py-1.5 text-caption font-medium disabled:opacity-50"
                      >
                        卸载
                      </button>
                    </div>
                  </div>
                );
              })}
            </div>
          )}
        </>
      ) : (
        <PluginMarketTab
          installedPlugins={userPlugins}
          refreshKey={marketRefreshKey}
          onChanged={loadInstalled}
          onOpenSources={() => setAdvancedOpen(true)}
        />
      )}

      {upgradeReauth && (
        <PluginUpgradeReauthModal
          pending={upgradeReauth}
          onPasswordChange={(password) =>
            setUpgradeReauth((cur) => (cur ? { ...cur, password } : null))
          }
          onClose={() => setUpgradeReauth(null)}
          onConfirm={(e) => void handleConfirmUpgradeReauth(e)}
        />
      )}

      <PluginAdvancedSettingsModal
        open={advancedOpen}
        onClose={() => setAdvancedOpen(false)}
        onOpenUpload={() => {
          setAdvancedOpen(false);
          setUploadOpen(true);
        }}
        onChanged={refreshAll}
      />

      <PluginUploadModal
        open={uploadOpen}
        onClose={() => setUploadOpen(false)}
        installedPlugins={userPlugins}
        initialUpgradePlugin={null}
        onCompleted={refreshAll}
      />
    </div>
  );
}
