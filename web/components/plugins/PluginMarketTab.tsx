"use client";

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Link } from "react-router-dom";

import { useToast } from "@/components/feedback";
import { Modal } from "@/components/modal";
import {
  prepareUpgradeWithSavedConfig,
  runPreparedInstallOrUpgrade,
} from "@/components/plugins/PluginUploadModal";
import {
  ensureOperationSucceeded,
  extractHttpErrorCode,
  getPluginRepositoryCatalog,
  type InstallationPreparationView,
  listPluginRepositories,
  type PluginCatalogEntryView,
  type PluginRepositoryCatalogView,
  type PluginRepositoryView,
  type PluginSummaryView,
  preparePluginInstall,
  type UpgradePreparationView,
  waitOperationTerminal,
} from "@/lib/api/plugins";

const UPGRADE_RECOVERY_CODES = new Set([
  "plugin.state_schema_mismatch",
  "plugin.state_schema_incompatible",
  "plugin.config_invalid",
]);

interface UpgradeRecoveryModal {
  entry: PluginCatalogEntryView;
  preparing: boolean;
  executing: boolean;
  error: string | null;
  upgradePrep: UpgradePreparationView | null;
  upgradeBaseRev: number | null;
  statePolicy: "preserve" | "reset";
  resetConfigDefaults: boolean;
  reauthPassword: string;
}

function recoveryDescription(recovery: UpgradeRecoveryModal): string {
  const ver = `v${recovery.entry.version}`;
  const suffix = recovery.upgradePrep?.impact.requires_reauth ? "，请输入管理员密码确认。" : "。";
  const resetsState =
    recovery.statePolicy === "reset" || Boolean(recovery.upgradePrep?.impact.resets_state);
  if (resetsState) {
    if (recovery.resetConfigDefaults) {
      return `更新到 ${ver} 将重置该插件的旧状态数据并使用新版默认配置${suffix}`;
    }
    return `更新到 ${ver} 需要重置该插件的旧状态数据${suffix}`;
  }
  if (recovery.resetConfigDefaults) {
    return `更新到 ${ver} 将使用新版默认配置覆盖旧配置（保留插件状态数据）${suffix}`;
  }
  return `更新到 ${ver} 需要确认升级${suffix}`;
}

export function PluginMarketTab({
  installedPlugins,
  refreshKey = 0,
  onChanged,
  onOpenSources,
}: {
  installedPlugins: PluginSummaryView[];
  refreshKey?: number;
  onChanged: () => Promise<void> | void;
  onOpenSources: () => void;
}) {
  const toast = useToast();
  const [repos, setRepos] = useState<PluginRepositoryView[]>([]);
  const [selectedRepoId, setSelectedRepoId] = useState("");
  const [catalog, setCatalog] = useState<PluginRepositoryCatalogView | null>(null);
  const [loadingRepos, setLoadingRepos] = useState(true);
  const [loadingCatalog, setLoadingCatalog] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [query, setQuery] = useState("");
  const [busyPluginId, setBusyPluginId] = useState<string | null>(null);
  const [recovery, setRecovery] = useState<UpgradeRecoveryModal | null>(null);

  const selectedRepoIdRef = useRef(selectedRepoId);
  selectedRepoIdRef.current = selectedRepoId;
  const catalogReqSeqRef = useRef(0);
  const catalogAbortRef = useRef<AbortController | null>(null);
  const reposReqSeqRef = useRef(0);
  const reposAbortRef = useRef<AbortController | null>(null);

  const installedById = useMemo(
    () => new Map(installedPlugins.map((p) => [p.id, p])),
    [installedPlugins],
  );
  const enabledRepos = useMemo(() => repos.filter((r) => r.enabled), [repos]);

  const loadCatalog = useCallback(async (repoId: string) => {
    catalogAbortRef.current?.abort();
    const seq = ++catalogReqSeqRef.current;
    if (!repoId) {
      catalogAbortRef.current = null;
      setCatalog(null);
      setLoadingCatalog(false);
      return;
    }
    const ac = new AbortController();
    catalogAbortRef.current = ac;
    setLoadingCatalog(true);
    setError(null);
    try {
      const nextCatalog = await getPluginRepositoryCatalog(repoId, { signal: ac.signal });
      if (seq !== catalogReqSeqRef.current || ac.signal.aborted) return;
      setCatalog(nextCatalog);
    } catch (err) {
      if (seq !== catalogReqSeqRef.current || ac.signal.aborted) return;
      setCatalog(null);
      setError((err as Error).message || "加载插件市场目录失败");
    } finally {
      if (seq === catalogReqSeqRef.current) {
        setLoadingCatalog(false);
      }
    }
  }, []);

  const loadReposAndCatalog = useCallback(async () => {
    reposAbortRef.current?.abort();
    const seq = ++reposReqSeqRef.current;
    const ac = new AbortController();
    reposAbortRef.current = ac;
    setLoadingRepos(true);
    setError(null);
    try {
      const res = await listPluginRepositories({ signal: ac.signal });
      if (seq !== reposReqSeqRef.current || ac.signal.aborted) return;
      setRepos(res.repositories);
      const enabled = res.repositories.filter((r) => r.enabled);
      const currentSelected = selectedRepoIdRef.current;
      const nextRepo =
        enabled.find((r) => r.id === currentSelected)?.id ??
        enabled.find((r) => r.id === "official")?.id ??
        enabled[0]?.id ??
        "";
      setSelectedRepoId(nextRepo);
      await loadCatalog(nextRepo);
    } catch (err) {
      if (seq !== reposReqSeqRef.current || ac.signal.aborted) return;
      setError((err as Error).message || "加载插件仓库列表失败");
    } finally {
      if (seq === reposReqSeqRef.current) {
        setLoadingRepos(false);
      }
    }
  }, [loadCatalog]);

  useEffect(() => {
    void loadReposAndCatalog();
  }, [loadReposAndCatalog, refreshKey]);

  useEffect(
    () => () => {
      reposReqSeqRef.current += 1;
      catalogReqSeqRef.current += 1;
      reposAbortRef.current?.abort();
      catalogAbortRef.current?.abort();
    },
    [],
  );

  const filteredPlugins = useMemo(() => {
    const list = catalog?.plugins ?? [];
    const q = query.trim().toLowerCase();
    return q
      ? list.filter(
          (p) =>
            p.name.toLowerCase().includes(q) ||
            p.id.toLowerCase().includes(q) ||
            p.description.toLowerCase().includes(q),
        )
      : list;
  }, [catalog, query]);

  async function handleOneClickInstall(entry: PluginCatalogEntryView) {
    const repoId = selectedRepoIdRef.current;
    if (!repoId) return;
    setBusyPluginId(entry.id);
    try {
      const prepOp = await preparePluginInstall({
        repo_id: repoId,
        plugin_id: entry.id,
        version: entry.version,
      });
      const term = ensureOperationSucceeded(await waitOperationTerminal(prepOp, 60_000));
      const prep = term.result as InstallationPreparationView;
      const res = await runPreparedInstallOrUpgrade({
        installPrep: prep,
        upgradePrep: null,
        upgradeBaseRev: null,
        selectedCaps: new Set(prep.grant_diff.required),
        reauthPassword: "",
        autoEnable: true,
      });
      if (res.enableWarning) {
        toast.info(`已安装 ${entry.name}，请进入插件页面配置后启动`);
      } else {
        toast.success(`已安装并启动 ${entry.name} v${entry.version}`);
      }
      await onChanged();
      await loadCatalog(selectedRepoIdRef.current);
    } catch (err) {
      toast.error((err as Error).message || `安装 ${entry.name} 失败`);
    } finally {
      setBusyPluginId(null);
    }
  }

  async function handleOneClickUpgrade(entry: PluginCatalogEntryView) {
    const repoId = selectedRepoIdRef.current;
    if (!repoId) return;
    setBusyPluginId(entry.id);
    try {
      let prep: UpgradePreparationView;
      let baseRevision: number;
      try {
        const prepared = await prepareUpgradeWithSavedConfig(
          entry.id,
          { repo_id: repoId, version: entry.version },
          "preserve",
          false,
        );
        prep = prepared.prep;
        baseRevision = prepared.baseRevision;
      } catch (err) {
        const code = extractHttpErrorCode(err);
        if (code && UPGRADE_RECOVERY_CODES.has(code)) {
          setRecovery({
            entry,
            preparing: false,
            executing: false,
            error: (err as Error).message || "更新预检失败",
            upgradePrep: null,
            upgradeBaseRev: null,
            statePolicy: "preserve",
            resetConfigDefaults: false,
            reauthPassword: "",
          });
          return;
        }
        throw err;
      }
      if (prep.impact.requires_reauth) {
        setRecovery({
          entry,
          preparing: false,
          executing: false,
          error: null,
          upgradePrep: prep,
          upgradeBaseRev: baseRevision,
          statePolicy: "preserve",
          resetConfigDefaults: false,
          reauthPassword: "",
        });
        return;
      }
      const local = installedById.get(entry.id);
      const res = await runPreparedInstallOrUpgrade({
        installPrep: null,
        upgradePrep: prep,
        upgradeBaseRev: baseRevision,
        selectedCaps: new Set(prep.grant_diff.required),
        reauthPassword: "",
        autoEnable: local ? local.enabled : true,
      });
      if (res.enableWarning) {
        toast.info(`已更新 ${entry.name} v${entry.version}，但自动启动失败：${res.enableWarning}`);
      } else {
        toast.success(`已更新 ${entry.name} 到 v${entry.version}`);
      }
      await onChanged();
      await loadCatalog(selectedRepoIdRef.current);
    } catch (err) {
      toast.error((err as Error).message || `更新 ${entry.name} 失败`);
    } finally {
      setBusyPluginId(null);
    }
  }

  async function retryRecoveryPrepare(
    entry: PluginCatalogEntryView,
    policy: "preserve" | "reset",
    useDefaultCfg: boolean,
  ) {
    const repoId = selectedRepoIdRef.current;
    if (!repoId) return;
    setRecovery({
      entry,
      preparing: true,
      executing: false,
      error: null,
      upgradePrep: null,
      upgradeBaseRev: null,
      statePolicy: policy,
      resetConfigDefaults: useDefaultCfg,
      reauthPassword: "",
    });
    try {
      const { prep, baseRevision } = await prepareUpgradeWithSavedConfig(
        entry.id,
        { repo_id: repoId, version: entry.version },
        policy,
        useDefaultCfg,
      );
      setRecovery((cur) =>
        cur ? { ...cur, preparing: false, upgradePrep: prep, upgradeBaseRev: baseRevision } : null,
      );
    } catch (err) {
      setRecovery((cur) =>
        cur ? { ...cur, preparing: false, error: (err as Error).message || "更新预检失败" } : null,
      );
    }
  }

  async function handleConfirmRecovery(e: React.FormEvent) {
    e.preventDefault();
    if (!recovery?.upgradePrep || recovery.upgradeBaseRev === null) return;
    setRecovery((cur) => (cur ? { ...cur, executing: true, error: null } : null));
    try {
      const local = installedById.get(recovery.entry.id);
      const res = await runPreparedInstallOrUpgrade({
        installPrep: null,
        upgradePrep: recovery.upgradePrep,
        upgradeBaseRev: recovery.upgradeBaseRev,
        selectedCaps: new Set(recovery.upgradePrep.grant_diff.required),
        reauthPassword: recovery.reauthPassword,
        autoEnable: local ? local.enabled : true,
      });
      if (res.enableWarning) {
        toast.info(`已更新 ${recovery.entry.name}，但自动启动失败：${res.enableWarning}`);
      } else {
        toast.success(`已更新 ${recovery.entry.name} 到 v${recovery.entry.version}`);
      }
      setRecovery(null);
      await onChanged();
      await loadCatalog(selectedRepoIdRef.current);
    } catch (err) {
      setRecovery((cur) =>
        cur ? { ...cur, executing: false, error: (err as Error).message || "更新失败" } : null,
      );
    }
  }

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex flex-wrap items-center gap-2">
          {enabledRepos.length > 1 && (
            <select
              aria-label="选择插件仓库"
              value={selectedRepoId}
              disabled={loadingRepos || enabledRepos.length === 0 || busyPluginId !== null}
              onChange={(e) => {
                setSelectedRepoId(e.target.value);
                void loadCatalog(e.target.value);
              }}
              className="input-glass rounded-full px-3.5 py-1.5 text-sub font-medium"
            >
              {enabledRepos.map((repo) => (
                <option key={repo.id} value={repo.id}>
                  {repo.name}
                </option>
              ))}
            </select>
          )}
          <input
            type="search"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder="搜索插件名称或说明…"
            className="input-glass w-60 rounded-full px-3.5 py-1.5 text-sub max-sm:w-full"
          />
        </div>
        <button
          type="button"
          disabled={!selectedRepoId || loadingCatalog}
          onClick={() => void loadCatalog(selectedRepoId)}
          className="btn-glass px-3.5 py-1.5 text-sub font-medium"
        >
          {loadingCatalog ? "同步中…" : "刷新目录"}
        </button>
      </div>

      {error && (
        <div role="alert" className="rounded-xl border border-[#ff6b6b]/30 bg-[#ff6b6b]/10 px-4 py-3 text-sub text-[#ff6b6b]">
          {error}
        </div>
      )}

      {loadingRepos || loadingCatalog ? (
        <div className="rounded-xl border border-white/10 bg-white/[0.03] p-6 text-sub text-[var(--text-muted)]">
          正在获取插件市场目录…
        </div>
      ) : enabledRepos.length === 0 ? (
        <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-white/10 bg-white/[0.03] p-6 text-sub text-[var(--text-muted)]">
          <span>当前没有已启用的插件仓库源。</span>
          <button type="button" onClick={onOpenSources} className="btn-accent rounded-full px-4 py-1.5 text-sub font-semibold">
            前往启用仓库
          </button>
        </div>
      ) : filteredPlugins.length === 0 ? (
        <div className="rounded-xl border border-white/10 bg-white/[0.03] p-6 text-sub text-[var(--text-muted)]">
          {catalog?.plugins.length ? "没有匹配的插件。" : "该仓库暂无可用插件。"}
        </div>
      ) : (
        <div className="grid gap-4 lg:grid-cols-2">
          {filteredPlugins.map((entry) => {
            const local = installedById.get(entry.id);
            const installedVer = entry.installed_version ?? local?.version ?? null;
            const busy = busyPluginId === entry.id;
            return (
              <article key={entry.id} className="css-glass flex flex-col justify-between gap-4 p-5">
                <div className="space-y-2">
                  <div className="flex flex-wrap items-start justify-between gap-2">
                    <div className="flex flex-wrap items-center gap-2">
                      <h3 className="text-body font-semibold text-[var(--text)]">{entry.name}</h3>
                      <span className="rounded-full border border-white/10 bg-white/[0.05] px-2 py-0.5 text-micro text-[var(--text-muted)]">
                        v{entry.version}
                      </span>
                    </div>
                    {installedVer ? (
                      entry.update_available ? (
                        <span className="rounded-full border border-amber-400/30 bg-amber-400/15 px-2.5 py-0.5 text-micro font-medium text-amber-200">
                          可更新 v{installedVer} → v{entry.version}
                        </span>
                      ) : (
                        <span className="rounded-full border border-emerald-400/30 bg-emerald-400/15 px-2.5 py-0.5 text-micro font-medium text-emerald-300">
                          已安装
                        </span>
                      )
                    ) : null}
                  </div>
                  <p className="text-sub leading-relaxed text-[var(--text-muted)]">
                    {entry.description || "暂无简介"}
                  </p>
                </div>

                <div className="flex flex-wrap items-center justify-end gap-2 border-t border-white/[0.06] pt-3">
                  {installedVer && (
                    <Link
                      to={`/plugin-apps/${encodeURIComponent(entry.id)}`}
                      className="btn-glass px-3.5 py-1.5 text-caption font-medium"
                    >
                      打开
                    </Link>
                  )}
                  {!installedVer ? (
                    <button
                      type="button"
                      disabled={busyPluginId !== null}
                      onClick={() => void handleOneClickInstall(entry)}
                      className="btn-accent rounded-full px-4 py-1.5 text-caption font-semibold disabled:opacity-50"
                    >
                      {busy ? "安装中…" : "安装"}
                    </button>
                  ) : entry.update_available ? (
                    <button
                      type="button"
                      disabled={busyPluginId !== null}
                      onClick={() => void handleOneClickUpgrade(entry)}
                      className="btn-accent rounded-full px-4 py-1.5 text-caption font-semibold disabled:opacity-50"
                    >
                      {busy ? "更新中…" : `更新到 v${entry.version}`}
                    </button>
                  ) : (
                    <button type="button" disabled className="btn-glass px-3.5 py-1.5 text-caption font-medium opacity-60">
                      已是最新
                    </button>
                  )}
                </div>
              </article>
            );
          })}
        </div>
      )}

      {recovery && (
        <Modal
          open
          onClose={recovery.preparing || recovery.executing ? () => {} : () => setRecovery(null)}
          label={`更新 ${recovery.entry.name}`}
          width="md"
        >
          <form onSubmit={(e) => void handleConfirmRecovery(e)} className="space-y-4 p-6">
            <h2 className="text-title font-bold text-[var(--text)]">更新 {recovery.entry.name}</h2>
            {recovery.preparing ? (
              <div className="rounded-xl border border-white/10 bg-white/[0.03] p-4 text-sub text-[var(--text-muted)]">
                正在检查插件兼容性…
              </div>
            ) : (
              <>
                {recovery.error && (
                  <div role="alert" className="space-y-3 rounded-xl border border-[#ff6b6b]/30 bg-[#ff6b6b]/10 p-4 text-caption text-[#ff6b6b]">
                    <p>{recovery.error}</p>
                    {!recovery.upgradePrep && (
                      <div className="flex flex-wrap gap-2">
                        <button
                          type="button"
                          onClick={() => void retryRecoveryPrepare(recovery.entry, "reset", recovery.resetConfigDefaults)}
                          className="btn-glass px-3 py-1 text-micro font-medium text-[var(--text)]"
                        >
                          以重置状态模式重试
                        </button>
                        <button
                          type="button"
                          onClick={() => void retryRecoveryPrepare(recovery.entry, recovery.statePolicy, true)}
                          className="btn-glass px-3 py-1 text-micro font-medium text-[var(--text)]"
                        >
                          使用新版默认配置重试
                        </button>
                      </div>
                    )}
                  </div>
                )}
                {recovery.upgradePrep && (
                  <>
                    <p className="text-sub text-[var(--text-muted)]">
                      {recoveryDescription(recovery)}
                    </p>
                    {recovery.upgradePrep.impact.requires_reauth && (
                      <input
                        type="password"
                        required
                        value={recovery.reauthPassword}
                        onChange={(e) =>
                          setRecovery((cur) => (cur ? { ...cur, reauthPassword: e.target.value } : null))
                        }
                        placeholder="管理员密码二次验证"
                        className="input-glass w-full rounded-lg px-3 py-2 text-ui"
                      />
                    )}
                  </>
                )}
              </>
            )}
            <div className="flex justify-end gap-2">
              <button
                type="button"
                disabled={recovery.preparing || recovery.executing}
                onClick={() => setRecovery(null)}
                className="btn-glass px-4 py-2 text-sub"
              >
                取消
              </button>
              {!recovery.preparing && recovery.upgradePrep && (
                <button
                  type="submit"
                  disabled={
                    recovery.executing ||
                    (Boolean(recovery.upgradePrep.impact.requires_reauth) && !recovery.reauthPassword)
                  }
                  className="btn-accent rounded-full px-4 py-2 text-sub font-semibold disabled:opacity-50"
                >
                  {recovery.executing ? "更新中…" : "确认更新"}
                </button>
              )}
            </div>
          </form>
        </Modal>
      )}
    </div>
  );
}
