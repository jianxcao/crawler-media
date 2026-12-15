import { useEffect, useRef, useState } from "react";

import type { SiteProgress } from "@/components/search/site-status-summary";
import {
  getTorrentSearchHistoryResults,
  hitStreamKey,
  mergeSearchPages,
  streamSearchTorrents,
  type SearchPageBatch,
  type SearchStreamDone,
  type SearchStreamSite,
  type SiteSearchStatus,
  type TorrentHit,
} from "@/lib/api/search";
import type { SearchQuery } from "@/lib/search-url";

export type SearchPhase = "connecting" | "streaming" | "done" | "error";

function toSiteProgress(s: SiteSearchStatus): SiteProgress {
  return {
    site_id: s.site_id,
    site_name: s.site_name,
    phase: s.error ? "error" : "ok",
    count: s.count,
    error: s.error,
    elapsed_ms: s.elapsed_ms ?? null,
  };
}

function patchSiteProgress(
  list: SiteProgress[],
  siteId: string,
  patch: Partial<SiteProgress>,
): SiteProgress[] {
  return list.map((s) => (s.site_id === siteId ? { ...s, ...patch } : s));
}

function failedSite(site: SiteProgress, message: string): SiteProgress {
  return { ...site, phase: "error", count: 0, error: site.error ?? message };
}

/** 超时未调度的站点可能只有 done.sites；重试时站点也可能已经不可用。 */
function settleSites(
  progress: SiteProgress[],
  statuses: SiteSearchStatus[],
  ownsSite: (siteId: string) => boolean,
): SiteProgress[] {
  const summary = new Map(statuses.map((status) => [status.site_id, status]));
  return progress.map((site) => {
    if (!ownsSite(site.site_id)) return site;
    const status = summary.get(site.site_id);
    if (status) return toSiteProgress(status);
    return site.phase === "searching" ? failedSite(site, "该站点未返回结果，请重试") : site;
  });
}

/** 分页只有在本次 start 宣告的全部站点均成功时才能提交。 */
function pageSiteError(
  sites: SearchStreamSite[],
  statuses: SiteSearchStatus[],
  streamedErrors: ReadonlyMap<string, string>,
): string | null {
  const summary = new Map(statuses.map((status) => [status.site_id, status]));
  const failures = sites.flatMap(({ site_id, site_name }) => {
    const status = summary.get(site_id);
    const error = streamedErrors.get(site_id) ??
      (status?.error === undefined ? "未返回结果" : status.error);
    return error == null ? [] : [`${site_name}：${error || "搜索失败"}`];
  });
  if (failures.length > 0) return failures.join("；");
  if (summary.size !== sites.length || statuses.length !== sites.length) {
    return "本页站点结果不完整，请重试";
  }
  return null;
}

export function useSearchStream(query: SearchQuery, onResetQuery: () => void) {
  const [phase, setPhase] = useState<SearchPhase>("connecting");
  const [fatalError, setFatalError] = useState<string | null>(null);
  const [items, setItems] = useState<TorrentHit[]>([]);
  const [siteProgress, setSiteProgress] = useState<SiteProgress[]>([]);
  const [totalElapsedMs, setTotalElapsedMs] = useState<number | null>(null);
  const [snapshotAt, setSnapshotAt] = useState<string | null>(null);
  const [page, setPage] = useState(1);
  const [loadingMore, setLoadingMore] = useState(false);
  const [pageError, setPageError] = useState<string | null>(null);
  const [exhausted, setExhausted] = useState(false);

  const onResetQueryRef = useRef(onResetQuery);
  onResetQueryRef.current = onResetQuery;
  const queryEpochRef = useRef(0);
  const pageBatchesRef = useRef<Map<number, SearchPageBatch>>(new Map());
  const seenRawKeysRef = useRef<Set<string>>(new Set());
  const activeControllersRef = useRef<Map<string, AbortController>>(new Map());

  const ensurePageBatch = (pageNum: number): SearchPageBatch => {
    let batch = pageBatchesRef.current.get(pageNum);
    if (!batch) {
      batch = { items: [], retries: new Map() };
      pageBatchesRef.current.set(pageNum, batch);
    }
    return batch;
  };

  const syncMergedItems = () => {
    setItems(mergeSearchPages(pageBatchesRef.current));
  };

  const recordPageRawKeys = (pageKeys: ReadonlySet<string>): boolean => {
    let hasNew = false;
    for (const key of pageKeys) {
      if (!seenRawKeysRef.current.has(key)) {
        hasNew = true;
        seenRawKeysRef.current.add(key);
      }
    }
    return hasNew;
  };

  const abortAllActiveControllers = () => {
    for (const ctrl of activeControllersRef.current.values()) ctrl.abort();
    activeControllersRef.current.clear();
  };

  const registerController = (slotKey: string): AbortController => {
    const prev = activeControllersRef.current.get(slotKey);
    if (prev) prev.abort();
    const controller = new AbortController();
    activeControllersRef.current.set(slotKey, controller);
    return controller;
  };

  const isCurrentController = (epoch: number, slotKey: string, controller: AbortController) =>
    queryEpochRef.current === epoch &&
    !controller.signal.aborted &&
    activeControllersRef.current.get(slotKey) === controller;

  const releaseController = (slotKey: string, controller: AbortController) => {
    if (activeControllersRef.current.get(slotKey) === controller) {
      activeControllersRef.current.delete(slotKey);
    }
  };

  useEffect(() => {
    const epoch = ++queryEpochRef.current;
    abortAllActiveControllers();
    pageBatchesRef.current = new Map([[1, { items: [], retries: new Map() }]]);
    seenRawKeysRef.current = new Set();
    const slotKey = "primary:1";
    const controller = registerController(slotKey);
    setPhase("connecting");
    setFatalError(null);
    setItems([]);
    setSiteProgress([]);
    setTotalElapsedMs(null);
    setSnapshotAt(null);
    setPage(1);
    setLoadingMore(false);
    setPageError(null);
    setExhausted(false);
    onResetQueryRef.current();

    if (query.snapshotId != null) {
      getTorrentSearchHistoryResults(query.snapshotId, { signal: controller.signal })
        .then((snap) => {
          if (!isCurrentController(epoch, slotKey, controller)) return;
          pageBatchesRef.current = new Map([[1, { items: snap.items, retries: new Map() }]]);
          syncMergedItems();
          setSiteProgress(snap.sites.map(toSiteProgress));
          setTotalElapsedMs(snap.elapsed_ms ?? null);
          setSnapshotAt(snap.snapshot_at);
          setPhase("done");
        })
        .catch((err: unknown) => {
          if (!isCurrentController(epoch, slotKey, controller)) return;
          setPhase("error");
          setFatalError(err instanceof Error ? err.message : "快照加载失败，请稍后重试");
        })
        .finally(() => releaseController(slotKey, controller));
      return () => {
        queryEpochRef.current += 1;
        abortAllActiveControllers();
      };
    }

    const patchSite = (siteId: string, patch: Partial<SiteProgress>) =>
      setSiteProgress((prev) => patchSiteProgress(prev, siteId, patch));

    const primaryRawKeys = new Set<string>();
    streamSearchTorrents(
      { keyword: query.keyword, scope: query.scope, saveHistory: true },
      (event) => {
        if (!isCurrentController(epoch, slotKey, controller)) return;
        const page1 = ensurePageBatch(1);
        switch (event.type) {
          case "start":
            setPhase("streaming");
            setSiteProgress(
              event.data.sites.map((s) => ({
                ...s,
                phase: "searching",
                count: 0,
                error: null,
                elapsed_ms: null,
              })),
            );
            break;
          case "site_start":
            break;
          case "site_result": {
            const d = event.data;
            for (const h of d.items) primaryRawKeys.add(hitStreamKey(h));
            page1.items = [...page1.items, ...d.items];
            syncMergedItems();
            if (
              !activeControllersRef.current.has(`retry:1:${d.site_id}`) &&
              !page1.retries.has(d.site_id)
            ) {
              patchSite(d.site_id, { phase: "ok", count: d.count, elapsed_ms: d.elapsed_ms });
            }
            break;
          }
          case "site_error": {
            const d = event.data;
            if (
              !activeControllersRef.current.has(`retry:1:${d.site_id}`) &&
              !page1.retries.has(d.site_id)
            ) {
              patchSite(d.site_id, { phase: "error", error: d.error, elapsed_ms: d.elapsed_ms });
            }
            break;
          }
          case "done": {
            for (const h of event.data.items) primaryRawKeys.add(hitStreamKey(h));
            page1.items = event.data.items;
            syncMergedItems();
            const retried = new Set(page1.retries.keys());
            setSiteProgress((prev) => settleSites(prev, event.data.sites, (id) => !retried.has(id)));
            const hasNewKey = recordPageRawKeys(primaryRawKeys);
            if (!hasNewKey && seenRawKeysRef.current.size === 0) setExhausted(true);
            else if (hasNewKey) setExhausted(false);
            setTotalElapsedMs(event.data.elapsed_ms);
            setPhase("done");
            break;
          }
        }
      },
      { signal: controller.signal },
    )
      .catch((err: unknown) => {
        if (!isCurrentController(epoch, slotKey, controller)) return;
        // 汇总过滤前的命中不能作为最终结果；重试拥有独立的结果和状态。
        const batch = ensurePageBatch(1);
        batch.items = [];
        syncMergedItems();
        const retried = new Set(batch.retries.keys());
        setSiteProgress((prev) =>
          prev.map((s) => retried.has(s.site_id) ? s : failedSite(s, "搜索中断，请重试")),
        );
        setPhase("error");
        setFatalError(err instanceof Error ? err.message : "搜索失败，请稍后重试");
      })
      .finally(() => releaseController(slotKey, controller));

    return () => {
      queryEpochRef.current += 1;
      abortAllActiveControllers();
    };
  }, [query]);

  const retrySite = (siteId: string) => {
    const epoch = queryEpochRef.current;
    const slotKey = `retry:1:${siteId}`;
    const controller = registerController(slotKey);
    const page1 = ensurePageBatch(1);
    page1.retries.set(siteId, []);
    syncMergedItems();
    setSiteProgress((prev) =>
      patchSiteProgress(prev, siteId, {
        phase: "searching",
        count: 0,
        error: null,
        elapsed_ms: null,
      }),
    );
    const retryRawKeys = new Set<string>();
    streamSearchTorrents(
      { keyword: query.keyword, scope: { ...query.scope, siteIds: [siteId] } },
      (event) => {
        if (!isCurrentController(epoch, slotKey, controller)) return;
        const batch = ensurePageBatch(1);
        if (event.type === "site_result") {
          const d = event.data;
          for (const h of d.items) retryRawKeys.add(hitStreamKey(h));
          const prevRetry = batch.retries.get(siteId) ?? [];
          batch.retries.set(siteId, [...prevRetry, ...d.items]);
          syncMergedItems();
          setSiteProgress((prev) =>
            patchSiteProgress(prev, d.site_id, {
              phase: "ok",
              count: d.count,
              error: null,
              elapsed_ms: d.elapsed_ms,
            }),
          );
        } else if (event.type === "site_error") {
          const d = event.data;
          setSiteProgress((prev) =>
            patchSiteProgress(prev, d.site_id, {
              phase: "error",
              error: d.error,
              elapsed_ms: d.elapsed_ms,
            }),
          );
        } else if (event.type === "done") {
          for (const h of event.data.items) retryRawKeys.add(hitStreamKey(h));
          batch.retries.set(siteId, event.data.items);
          syncMergedItems();
          setSiteProgress((prev) => settleSites(prev, event.data.sites, (id) => id === siteId));
          if (recordPageRawKeys(retryRawKeys)) setExhausted(false);
        }
      },
      { signal: controller.signal },
    )
      .catch(() => {
        if (!isCurrentController(epoch, slotKey, controller)) return;
        page1.retries.set(siteId, []);
        syncMergedItems();
        setSiteProgress((prev) =>
          prev.map((s) =>
            s.site_id === siteId ? failedSite(s, "重试失败，请稍后再试") : s,
          ),
        );
      })
      .finally(() => releaseController(slotKey, controller));
  };

  const loadMore = () => {
    if (loadingMore || exhausted) return;
    const epoch = queryEpochRef.current;
    const next = page + 1;
    const slotKey = `page:${next}`;
    // The click handler may run twice before React commits loadingMore.
    if (activeControllersRef.current.has(slotKey)) return;
    const controller = registerController(slotKey);
    setLoadingMore(true);
    setPageError(null);
    const batch: SearchPageBatch = { items: [], retries: new Map() };
    pageBatchesRef.current.set(next, batch);
    const pageRawKeys = new Set<string>();
    const streamedErrors = new Map<string, string>();
    let sites: SearchStreamSite[] | null = null;
    let done: SearchStreamDone | null = null;
    streamSearchTorrents(
      { keyword: query.keyword, scope: query.scope, page: next },
      (event) => {
        if (!isCurrentController(epoch, slotKey, controller)) return;
        switch (event.type) {
          case "start":
            sites = event.data.sites;
            break;
          case "site_result":
            for (const hit of event.data.items) pageRawKeys.add(hitStreamKey(hit));
            if (event.data.items.length > 0) {
              batch.items = [...batch.items, ...event.data.items];
              syncMergedItems();
            }
            break;
          case "site_error":
            streamedErrors.set(event.data.site_id, event.data.error);
            break;
          case "done":
            done = event.data;
            break;
        }
      },
      { signal: controller.signal },
    )
      .then(() => {
        if (!isCurrentController(epoch, slotKey, controller)) return;
        if (!Array.isArray(sites) || !done) throw new Error("本页搜索结果不完整，请重试");
        const error = pageSiteError(sites, done.sites, streamedErrors);
        if (error) throw new Error(error);

        // Commit the aggregate hook's order and the raw-key ledger together, only on success.
        batch.items = done.items;
        for (const hit of done.items) pageRawKeys.add(hitStreamKey(hit));
        const hasNewKey = recordPageRawKeys(pageRawKeys);
        syncMergedItems();
        setPage(next);
        if (!hasNewKey) setExhausted(true);
      })
      .catch((err: unknown) => {
        if (!isCurrentController(epoch, slotKey, controller)) return;
        pageBatchesRef.current.delete(next);
        syncMergedItems();
        setPageError(err instanceof Error ? err.message : "本页搜索失败，请稍后重试");
      })
      .finally(() => {
        const current = isCurrentController(epoch, slotKey, controller);
        releaseController(slotKey, controller);
        if (current) setLoadingMore(false);
      });
  };

  return {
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
  };
}
