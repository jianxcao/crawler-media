"use client";

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Link } from "react-router-dom";

import { useRepositoryReview } from "@/components/plugins/useRepositoryReview";
import {
  getPluginRepositoryCatalog,
  listPluginRepositories,
  type PluginRepositoryCatalogView,
  type PluginRepositoryView,
  type PluginSummaryView,
} from "@/lib/api/plugins";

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
  const [repos, setRepos] = useState<PluginRepositoryView[]>([]);
  const [selectedRepoId, setSelectedRepoId] = useState("");
  const [catalog, setCatalog] = useState<PluginRepositoryCatalogView | null>(null);
  const [loadingRepos, setLoadingRepos] = useState(true);
  const [loadingCatalog, setLoadingCatalog] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [query, setQuery] = useState("");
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

  const { prepare, dialog, busyPluginId } = useRepositoryReview(async () => {
    await onChanged();
    await loadCatalog(selectedRepoIdRef.current);
  });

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
          disabled={!selectedRepoId || loadingCatalog || busyPluginId !== null}
          onClick={() => void loadCatalog(selectedRepoId)}
          className="btn-glass px-3.5 py-1.5 text-sub font-medium"
        >
          {loadingCatalog ? "同步中…" : "刷新目录"}
        </button>
      </div>

      {error && (
        <div role="alert" className="rounded-xl border border-[var(--danger)]/30 bg-[var(--danger)]/10 px-4 py-3 text-sub text-[var(--danger)]">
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
                      {entry.runtime === "process" && (
                        <span className="rounded-full border border-sky-400/30 bg-sky-400/15 px-2 py-0.5 text-micro font-medium text-sky-200">
                          独立进程
                        </span>
                      )}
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
                  {entry.platform_supported === false ? (
                    <button type="button" disabled className="btn-glass px-3.5 py-1.5 text-caption font-medium opacity-60">
                      当前平台暂不支持
                    </button>
                  ) : !installedVer ? (
                    <button
                      type="button"
                      disabled={busyPluginId !== null}
                      onClick={() => void prepare({ repoId: selectedRepoId, entry, mode: "install" })}
                      className="btn-accent rounded-full px-4 py-1.5 text-caption font-semibold disabled:opacity-50"
                    >
                      {busy ? "预检中…" : "安装"}
                    </button>
                  ) : entry.update_available ? (
                    <button
                      type="button"
                      disabled={busyPluginId !== null}
                      onClick={() => void prepare({ repoId: selectedRepoId, entry, mode: "upgrade" })}
                      className="btn-accent rounded-full px-4 py-1.5 text-caption font-semibold disabled:opacity-50"
                    >
                      {busy ? "预检中…" : `更新到 v${entry.version}`}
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

      {dialog}
    </div>
  );
}
