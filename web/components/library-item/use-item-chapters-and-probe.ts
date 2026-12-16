"use client";

import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type MutableRefObject } from "react";

import {
  fetchChapterFrameStatus,
  fetchItemChapters,
  fetchItemProbeStatus,
  fetchSeasonMarkers,
  generateItemChapters,
  probeItem,
  refreshItemChapters,
  type ChapterTarget,
  type ItemChapter,
  type LibraryItemDetail,
  type LibraryItemFile,
} from "@/lib/api/libraries";
import { createChapterFrameSession, type FrameTask } from "@/lib/chapter-frame-task";
import { createLibraryItemProbe } from "@/lib/library-item-probe";
import { startSingleFlightPoll } from "@/lib/single-flight-poll";

import { createChapterMarkerDetection, type ReadFollowedMarkerDiagnostics } from "./chapter-marker-detection";
import type { ChapterMarkerChange } from "./marker-control-helpers";
import type { SelectedEpisodeContext } from "./season-episodes-section";

export function useItemChaptersAndProbe({
  libraryId,
  mediaItemId,
  pageKey,
  currentPageKey,
  detail,
  selectedSeriesEpisode,
  selectedTrackFile,
  canManageLibraries,
  fetchDetail,
  toast,
  onError,
}: {
  libraryId: string;
  mediaItemId: string;
  pageKey: string;
  currentPageKey: MutableRefObject<string>;
  detail: LibraryItemDetail | null;
  selectedSeriesEpisode: SelectedEpisodeContext | null;
  selectedTrackFile: LibraryItemFile | null;
  canManageLibraries: boolean;
  fetchDetail: (signal?: AbortSignal) => Promise<LibraryItemDetail | null>;
  toast: { info: (message: string) => void; success: (message: string) => void };
  onError: (message: string | null) => void;
}) {
  const [chapterRows, setChapters] = useState<ItemChapter[]>([]);
  const [chapterPending, setChaptersBusy] = useState(false);
  const [knownChapterError, setChapterError] = useState<string | null>(null);
  const [knownFrameTask, setFrameTask] = useState<FrameTask | null>(null);
  const itemProbe = useRef<ReturnType<typeof createLibraryItemProbe> | null>(null);
  const [chapterDiscovery, setChapterDiscovery] = useState(0);
  const [probing, setProbing] = useState(false);

  const chapterFileId = selectedTrackFile?.file_id;
  const chapterIsTv = detail?.kind === "tv";
  const chapterSeason = selectedSeriesEpisode?.seasonNumber;
  const chapterEpisode = selectedSeriesEpisode?.episode.episode_number;
  const chapterTarget = useMemo<ChapterTarget | null>(() => {
    if (!chapterFileId || (chapterIsTv && (chapterSeason == null || chapterEpisode == null))) {
      return null;
    }
    return {
      file_id: chapterFileId,
      ...(chapterIsTv ? { season: chapterSeason, episode: chapterEpisode } : {}),
    };
  }, [chapterFileId, chapterIsTv, chapterSeason, chapterEpisode]);
  // Object identity distinguishes A → B → A from an unchanged selection of A.
  const chapterScope = useMemo(
    () => ({ libraryId, mediaItemId, pageKey, target: chapterTarget }),
    [libraryId, mediaItemId, pageKey, chapterTarget],
  );
  const chapterSession = useRef<{
    scope: typeof chapterScope;
    session: ReturnType<typeof createChapterFrameSession<ItemChapter>>;
    delegatedMarkerJobs: Set<string>;
  } | null>(null);
  const [presentedChapterScope, setPresentedChapterScope] = useState<typeof chapterScope | null>(null);
  const committedChapterScope = useRef<typeof chapterScope | null>(null);
  useLayoutEffect(() => {
    // Reject late callbacks as soon as the selection changes, before passive session cleanup.
    committedChapterScope.current = chapterScope;
    return () => { committedChapterScope.current = null; };
  }, [chapterScope]);

  const markerScope = useMemo(
    () => ({ chapterScope, canManageLibraries }),
    [chapterScope, canManageLibraries],
  );
  const committedMarkerScope = useRef<typeof markerScope | null>(null);
  const detection = useRef<ReturnType<typeof createChapterMarkerDetection> | null>(null);
  useLayoutEffect(() => {
    committedMarkerScope.current = markerScope;
    return () => {
      committedMarkerScope.current = null;
      if (detection.current) {
        detection.current.stop();
        detection.current = null;
        if (chapterSession.current?.scope === markerScope.chapterScope) {
          chapterSession.current.delegatedMarkerJobs.clear();
        }
      }
    };
  }, [markerScope]);

  const isCurrentMarkerScope = useCallback(() =>
    committedMarkerScope.current === markerScope &&
    markerScope.canManageLibraries &&
    currentPageKey.current === markerScope.chapterScope.pageKey,
  [currentPageKey, markerScope]);
  const getFollowedMarkerDiagnostics = useCallback<ReadFollowedMarkerDiagnostics>((season) => {
    const tracking = detection.current;
    if (!isCurrentMarkerScope() || tracking?.season !== season) return;
    return tracking;
  }, [isCurrentMarkerScope]);

  const currentChapterSelection = chapterScope === presentedChapterScope;
  const chapters = currentChapterSelection ? chapterRows : [];
  const frameTask = currentChapterSelection ? knownFrameTask : null;
  const chapterError = currentChapterSelection ? knownChapterError : null;
  const chaptersBusy = currentChapterSelection && chapterPending;

  useEffect(() => {
    const operation = createLibraryItemProbe({
      request: (signal) => probeItem(libraryId, mediaItemId, signal),
      reload: fetchDetail,
      chapterSession: () => chapterSession.current?.session ?? null,
      pageCurrent: () => currentPageKey.current === pageKey,
      onBusy: setProbing,
      onError,
      onResult: (result) => {
        if (result.already_running) toast.info("该条目已有媒体探测任务正在运行");
        else toast.success(`已提交 ${result.queued} 个文件的媒体信息与声纹探测`);
      },
    });
    itemProbe.current = operation;
    setProbing(false);
    return () => {
      operation.stop();
      if (itemProbe.current === operation) itemProbe.current = null;
    };
  }, [currentPageKey, fetchDetail, libraryId, mediaItemId, onError, pageKey, toast]);

  const probeQueued = !!detail?.files.some((file) => file.probe_queued);
  useEffect(() => {
    if (!probeQueued) return;
    return startSingleFlightPoll(async (signal) => {
      const latest = await fetchDetail(signal);
      return latest == null || latest.files.some((file) => file.probe_queued);
    }, 5000);
  }, [probeQueued, fetchDetail]);

  useEffect(() => {
    const { libraryId, mediaItemId, target } = chapterScope;
    setPresentedChapterScope(chapterScope);
    setChapters([]);
    setFrameTask(null);
    setChapterError(null);
    setChaptersBusy(false);
    if (!target) return;
    const session = createChapterFrameSession<ItemChapter>({
      loadChapters: (signal, loadOptions) =>
        fetchItemChapters(
          libraryId,
          mediaItemId,
          target,
          signal,
          loadOptions?.storedOnly ?? false,
        ),
      loadStatus: (expected, signal) =>
        fetchChapterFrameStatus(libraryId, mediaItemId, target, expected, signal),
      onChapters: setChapters,
      onTask: setFrameTask,
      onError: setChapterError,
      onBusy: setChaptersBusy,
    });
    chapterSession.current = { scope: chapterScope, session, delegatedMarkerJobs: new Set() };
    void session.discover();
    return () => {
      session.stop();
      if (chapterSession.current?.session === session) chapterSession.current = null;
    };
  }, [chapterScope]);

  const probeSeasonsKey =
    detail?.kind === "tv" ? [...new Set(detail.seasons)].sort((a, b) => a - b).join(",") : "";
  useEffect(() => {
    const chapter = chapterSession.current;
    const { libraryId, mediaItemId, target } = chapterScope;
    if (!canManageLibraries || !chapter || !target || !probeSeasonsKey) return;
    const { session, delegatedMarkerJobs } = chapter;
    const controller = new AbortController();
    const observedActive = new Set<number>();
    let lastSettledTargetJob: string | undefined;
    const read = async () => {
      let active = false;
      for (const season of probeSeasonsKey.split(",").map(Number)) {
        const version = session.version();
        try {
          const status = await fetchItemProbeStatus(libraryId, mediaItemId, season, controller.signal);
          if (controller.signal.aborted) return false;
          if (!session.active(version)) {
            active = true;
            continue;
          }
          if (status.active) {
            observedActive.add(season);
            active = true;
            continue;
          }
          const wasActive = observedActive.delete(season);
          // A receipt can adopt a job that this legacy poll already saw.
          const delegated = status.job != null && delegatedMarkerJobs.has(status.job.id);
          // Other seasons can keep this loop running for hours. The endpoint
          // returns the latest terminal job, not a stream of new completions.
          const newResult = status.job != null && status.job.id !== lastSettledTargetJob;
          if (target.season === season && !delegated && (wasActive || newResult)) {
            lastSettledTargetJob = status.job?.id;
            await session.discover();
          }
          if (controller.signal.aborted) return false;
        } catch {
          if (!controller.signal.aborted) active = true;
        }
      }
      return active;
    };
    let stop: (() => void) | undefined;
    void read().then((active) => {
      if (!controller.signal.aborted && active) stop = startSingleFlightPoll(read, 5000);
    });
    return () => {
      controller.abort();
      stop?.();
    };
  }, [canManageLibraries, chapterScope, probeSeasonsKey, chapterDiscovery]);

  const wasProbeQueued = useRef(false);
  useEffect(() => {
    if (wasProbeQueued.current && !probeQueued) void chapterSession.current?.session.discover();
    wasProbeQueued.current = probeQueued;
  }, [probeQueued]);

  const regenerateChapters = async () => {
    if (!chapterTarget || !detail) return;
    await chapterSession.current?.session.generate((signal) =>
      generateItemChapters(
        libraryId,
        detail.media_item_id,
        chapterTarget,
        frameTask?.state === "partial" || frameTask?.state === "failed",
        signal,
      ),
    );
  };

  const forceRefreshChaptersAndMarkers = async (capturePolicy: "reuse_valid" | "recapture") => {
    if (!chapterTarget || !detail) return;
    await chapterSession.current?.session.run(async (operation) => {
      const refreshed = await refreshItemChapters(
        libraryId,
        detail.media_item_id,
        chapterTarget,
        capturePolicy,
        operation.signal,
      );
      if (!operation.current()) return;
      if (refreshed.fingerprint_refresh_error) throw new Error(refreshed.fingerprint_refresh_error);
      if (refreshed.fingerprint_refresh_queued || refreshed.fingerprint_refresh_already_running) {
        toast.info("已提交片头片尾任务，当前结果会在完成后更新");
        setChapterDiscovery((value) => value + 1);
      }
      await operation.discover();
    });
  };

  const handleProbeMedia = () => itemProbe.current?.run();

  const reloadChaptersAndFrames = useCallback(
    (change?: ChapterMarkerChange) => {
      const active = chapterSession.current;
      if (
        committedChapterScope.current !== chapterScope ||
        active?.scope !== chapterScope ||
        !isCurrentMarkerScope()
      ) return;
      if (change) {
        const target = chapterScope.target;
        if (!target) return;
        const requested = "scope" in change ? change.scope : change.target;
        const matches = "scope" in change
          ? (requested.file_id === undefined || requested.file_id === target.file_id) &&
            (requested.season === undefined || requested.season === target.season) &&
            (requested.episode === undefined || requested.episode === target.episode)
          : requested.file_id === target.file_id &&
            requested.season === target.season &&
            requested.episode === target.episode;
        if (!matches) return;
        if (change.kind === "detection-started") {
          if (change.jobId) active.delegatedMarkerJobs.add(change.jobId);
          if (detection.current) {
            detection.current.acknowledge();
            return;
          }
          const season = requested.season ?? target.season ?? null;
          const tracking = createChapterMarkerDetection({
            season,
            load: (signal) => fetchSeasonMarkers(libraryId, mediaItemId, season, signal),
            current: () => isCurrentMarkerScope() &&
              chapterSession.current === active && detection.current === tracking,
            settled: () => {
              detection.current = null;
              void active.session.discover({ storedOnly: true });
            },
          });
          detection.current = tracking;
          tracking.start();
          return;
        }
        if (change.kind === "cleared") active.session.setStoredOnly(true);
        void active.session.discover({ storedOnly: true });
        return;
      }
      setChapterDiscovery((value) => value + 1);
      void active.session.discover();
    },
    [chapterScope, isCurrentMarkerScope, libraryId, mediaItemId],
  );

  return {
    chapterTarget,
    chapters,
    frameTask,
    chapterError,
    chaptersBusy,
    probing,
    regenerateChapters,
    forceRefreshChaptersAndMarkers,
    reloadChaptersAndFrames,
    getFollowedMarkerDiagnostics,
    handleProbeMedia,
  };
}
