"use client";

import { useEffect, useMemo, useState } from "react";
import { Link } from "react-router-dom";

import {
  EmptyHint, SearchProgressBar, SiteStatusSummary, SkeletonList, SnapshotBadge,
} from "@/components/search/site-status-summary";
import { DownloadTargetPrefContext, GrabContext, useDownloadTargetPrefs } from "@/components/search/torrent-contexts";
import { AppliedChips, FilterToolbar } from "@/components/search/torrent-filter-toolbar";
import { GroupedResults } from "@/components/search/torrent-grouped-results";
import { PosterResults } from "@/components/search/torrent-poster-grid";
import { TorrentRow } from "@/components/search/torrent-row";
import { useSearchStream } from "@/components/search/use-search-stream";
import type { SiteSearchStatus } from "@/lib/api/search";
import { getSubscription } from "@/lib/api/subscriptions";
import type { SearchScope } from "@/lib/categories";
import { usePermissions } from "@/lib/permissions";
import type { SearchQuery } from "@/lib/search-url";
import {
  aggregateFacets,
  collectEntities,
  computeSmartSortKeys,
  emptyFilters,
  type Filters,
  hasActiveFilters,
  initialView,
  matchesFilters,
  readSortFromUrl,
  type ResultView,
  sortHits,
  type SortState,
  torrentIdOf,
} from "@/lib/torrent-search-view";
import { useScrollRestoration } from "@/lib/use-scroll-restoration";

/**
 * 搜索结果页（主内容区）——消费 SSE 流式搜索，结果渐进渲染。
 *
 * 数据流：useSearchStream 管理主查询、单站重试与分页隔离；筛选与排序是纯前端操作，
 * 委派给 lib/torrent-search-view.ts。
 */
export interface SearchResultsProps {
  query: SearchQuery;
  /** 发起实时搜索（快照提示条的「重新搜索」按钮）；不传则不渲染该按钮。 */
  onResearch?: (keyword: string, scope: SearchScope) => void;
  /** 手动选种模式（URL 的 for_sub 参数）：每条资源多一颗「投给订阅」按钮，
   *  点击直接投给该订阅（跳过规则组过滤，身份匹配照常）。 */
  grabForSubscriptionId?: string | null;
}

export function SearchResults({ query, onResearch, grabForSubscriptionId }: SearchResultsProps) {
  const { canDirectDownload: pageCanDirectDownload } = usePermissions();
  const scrollRef = useScrollRestoration(
    `search:torrent:${query.keyword}:${query.scope.label ?? "all"}:${query.scope.categories.join(",")}:${query.scope.siteIds.join(",")}:${query.snapshotId ?? "live"}`,
  );
  const [grabTarget, setGrabTarget] = useState<{ id: string; title: string } | null>(null);
  useEffect(() => {
    if (!grabForSubscriptionId) {
      setGrabTarget(null);
      return;
    }
    let cancelled = false;
    getSubscription(grabForSubscriptionId)
      .then((d) => {
        if (!cancelled) setGrabTarget({ id: d.id, title: d.media.title });
      })
      .catch(() => {
        if (!cancelled) setGrabTarget(null);
      });
    return () => {
      cancelled = true;
    };
  }, [grabForSubscriptionId]);

  const [filters, setFilters] = useState<Filters>(emptyFilters);
  const [sort, setSort] = useState<SortState>(readSortFromUrl);
  const [view, setView] = useState<ResultView>(initialView);

  const {
    phase,
    fatalError,
    items,
    siteProgress,
    totalElapsedMs,
    snapshotAt,
    page,
    loadingMore,
    pageError,
    exhausted,
    retrySite,
    loadMore,
  } = useSearchStream(query, () => {
    setFilters(emptyFilters());
    setView((prev) =>
      query.scope.posterMode ? "poster" : prev === "poster" ? "group" : prev,
    );
  });

  // 视图态（排序 / 展示视图）实时同步进地址栏，不触发路由切换
  useEffect(() => {
    if (typeof window === "undefined") return;
    const params = new URLSearchParams(window.location.search);
    if (sort.key === "policy") params.delete("sort");
    else params.set("sort", `${sort.key}:${sort.dir}`);
    if (view === "poster") params.set("poster", "1");
    else params.delete("poster");
    if (view === "list") params.set("view", "list");
    else params.delete("view");
    const qs = params.toString();
    window.history.replaceState(
      window.history.state,
      "",
      qs ? `${window.location.pathname}?${qs}` : window.location.pathname,
    );
  }, [sort, view]);

  const facets = useMemo(() => aggregateFacets(items, filters), [items, filters]);
  const entities = useMemo(() => collectEntities(items), [items]);
  const filtered = useMemo(
    () => items.filter((hit) => matchesFilters(hit, filters)),
    [items, filters],
  );
  const sorted = useMemo(() => sortHits(filtered, sort), [filtered, sort]);
  const smartSortKeys = useMemo(() => computeSmartSortKeys(items), [items]);
  const filtering = hasActiveFilters(filters);

  const settledStatuses: SiteSearchStatus[] = useMemo(
    () =>
      siteProgress
        .filter((s) => s.phase !== "searching")
        .map((s) => ({
          site_id: s.site_id,
          site_name: s.site_name,
          count: s.count,
          error: s.error,
          elapsed_ms: s.elapsed_ms,
        })),
    [siteProgress],
  );
  const settledCount = settledStatuses.length;
  const streaming = phase === "connecting" || phase === "streaming";
  const downloadTargetPrefs = useDownloadTargetPrefs(pageCanDirectDownload);

  return (
    <GrabContext.Provider value={grabTarget}>
      <DownloadTargetPrefContext.Provider value={downloadTargetPrefs}>
        <div className="relative flex h-full flex-col">
          {grabTarget && (
            <div className="mx-6 mt-3 flex flex-wrap items-center gap-x-3 gap-y-1 rounded-xl border border-[var(--info)]/30 bg-[var(--info)]/10 px-4 py-2.5 text-sub text-[var(--info)] backdrop-blur-sm max-md:mx-4">
              <span className="min-w-0">
                正在为《{grabTarget.title}》手动选种——点资源上的「投给订阅」直接下载并计入该订阅
                （跳过规则组限制）
              </span>
              <Link
                to={`/subscriptions/${grabTarget.id}`}
                className="ml-auto shrink-0 font-medium text-[var(--text)] hover:underline"
              >
                返回订阅 ›
              </Link>
            </div>
          )}
          <header className="relative z-20 shrink-0 px-6 pb-3 pt-4 max-md:px-4 max-md:pt-3">
            <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1.5">
              <h1 className="text-on-image text-title-lg font-semibold tracking-[-0.01em] text-white">
                {query.keyword ? `“${query.keyword}”` : "最新资源"}
              </h1>
              {query.scope.label && (
                <span className="rounded-full border border-[var(--line)] bg-[var(--accent-soft)] px-2.5 py-0.5 text-caption text-[var(--accent)]">
                  {query.scope.label}
                </span>
              )}
              {phase === "streaming" && (
                <span className="text-on-image flex items-center gap-1.5 text-sub text-[var(--text-muted)]">
                  <span className="size-1.5 animate-pulse rounded-full bg-[var(--accent)]" />
                  已找到 {items.length} 条
                </span>
              )}
              {phase === "done" && (
                <span className="text-on-image text-sub text-[var(--text-muted)]">
                  {filtering
                    ? `筛选后 ${filtered.length} / 共 ${items.length} 条`
                    : `共 ${items.length} 条结果`}
                </span>
              )}

              <div className="ml-auto flex items-center gap-2">
                {snapshotAt && phase === "done" && (
                  <SnapshotBadge
                    snapshotAt={snapshotAt}
                    onResearch={onResearch ? () => onResearch(query.keyword, query.scope) : undefined}
                  />
                )}
                <SiteStatusSummary
                  sites={siteProgress}
                  streaming={streaming}
                  onRetrySite={snapshotAt ? undefined : retrySite}
                  totalElapsedMs={totalElapsedMs}
                />
              </div>
            </div>
            {phase === "done" && siteProgress.length === 0 && !snapshotAt && (
              <p className="text-on-image mt-2 text-sub text-[var(--text-muted)]">
                当前没有「已启用且验证通过」的站点，请先在设置里配置站点。
              </p>
            )}
            {siteProgress.length > 0 && (
              <>
                <FilterToolbar
                  sites={settledStatuses}
                  facets={facets}
                  filters={filters}
                  onChange={setFilters}
                  sort={sort}
                  smartSortKeys={smartSortKeys}
                  onSortChange={setSort}
                  resultCount={filtered.length}
                  view={view}
                  onViewChange={setView}
                />
                <AppliedChips
                  sites={settledStatuses}
                  filters={filters}
                  onChange={setFilters}
                />
              </>
            )}
            {streaming && (
              <SearchProgressBar settled={settledCount} total={siteProgress.length} />
            )}
          </header>

          <div
            ref={scrollRef}
            className="scroll-thin scroll-safe relative z-0 min-h-0 flex-1 overflow-y-auto px-6 pb-6 max-md:px-4"
          >
            {streaming && items.length === 0 && (
              <SkeletonList siteCount={siteProgress.length} />
            )}
            {phase === "error" && (
              <EmptyHint title="搜索出错" hint={fatalError ?? "搜索失败，请稍后重试"} />
            )}
            {sorted.length > 0 ? (
              view === "poster" ? (
                <PosterResults hits={sorted} />
              ) : view === "group" && entities.size >= 2 ? (
                <GroupedResults hits={sorted} entities={entities} />
              ) : (
                <ul className="space-y-2">
                  {sorted.map((hit) => (
                    <TorrentRow
                      key={`${hit.site_id}:${torrentIdOf(hit)}`}
                      hit={hit}
                      showRawTitles={view === "list"}
                    />
                  ))}
                </ul>
              )
            ) : items.length ? (
              <EmptyHint
                title="没有符合筛选条件的结果"
                hint="放宽或清除顶部的筛选条件试试。"
              />
            ) : phase === "done" ? (
              <EmptyHint
                title="没有找到匹配的资源"
                hint={
                  query.keyword
                    ? "换个关键词，或检查已配置站点是否验证通过。"
                    : "换个分类，或检查已配置站点是否验证通过。"
                }
              />
            ) : null}

            {phase === "done" && !snapshotAt && !exhausted && (
              <div className="mt-4 flex flex-col items-center gap-2 text-center">
                {pageError && (
                  <p role="alert" className="text-caption text-[var(--danger)]">
                    第 {page + 1} 页加载失败：{pageError}
                  </p>
                )}
                <button
                  type="button"
                  disabled={loadingMore}
                  onClick={loadMore}
                  className="btn-glass px-5 py-2 text-sub font-medium disabled:opacity-50"
                >
                  {loadingMore ? "正在加载…" : pageError ? `重试第 ${page + 1} 页` : `加载更多（第 ${page + 1} 页）`}
                </button>
              </div>
            )}
            {phase === "done" && exhausted && !snapshotAt && (items.length > 0 || page > 1) && (
              <p className="mt-4 text-center text-caption text-[var(--text-faint)]">
                已加载全部 {page} 页结果
              </p>
            )}
          </div>
        </div>
      </DownloadTargetPrefContext.Provider>
    </GrabContext.Provider>
  );
}
