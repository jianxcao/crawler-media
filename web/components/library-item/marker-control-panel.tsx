"use client";

import { useCallback, useEffect, useRef, useState } from "react";

import {
  deleteManualMarker,
  detectItemMarkers,
  fetchSeasonMarkers,
  saveManualMarker,
  type ChapterTarget,
  type MarkerDetectMode,
  type SeasonEpisodeMarkerRow,
  type SeasonMarkersDiagnostics,
} from "@/lib/api/libraries";
import { cancelFingerprintQueue } from "@/lib/api/probe";
import { startSingleFlightPoll } from "@/lib/single-flight-poll";

import type { ReadFollowedMarkerDiagnostics } from "./chapter-marker-detection";
import {
  buildRowFileDisplays,
  type ChapterMarkerChange,
  type EditDraft,
  isSourceVersionConflict,
  msToInputSeconds,
  parseSecondsInput,
  phaseLabel,
  pickDefaultSeason,
  samplingModeLabel,
  validateEditDraft,
} from "./marker-control-helpers";
import { MarkerEditForm } from "./marker-edit-form";
import { MarkerEpisodesTable } from "./marker-episodes-table";

export { msToInputSeconds, parseSecondsInput };

export function MarkerControlPanel({
  libraryId,
  mediaItemId,
  seasons,
  isTv = true,
  selectedSeason,
  selectedEpisode,
  selectedFileId,
  onChanged,
  onDetectionResult,
  getFollowedMarkerDiagnostics,
}: {
  libraryId: string;
  mediaItemId: string;
  seasons: number[];
  isTv?: boolean;
  selectedSeason?: number;
  selectedEpisode?: number;
  selectedFileId?: string | null;
  onChanged?: (change?: ChapterMarkerChange) => void;
  onDetectionResult?: (change: ChapterMarkerChange) => void;
  getFollowedMarkerDiagnostics?: ReadFollowedMarkerDiagnostics;
}) {
  const [season, setSeason] = useState<number>(() => pickDefaultSeason(seasons, selectedSeason));
  const [mode, setMode] = useState<MarkerDetectMode>(() =>
    isTv ? "reuse_valid" : "theintrodb_only",
  );
  const [diag, setDiag] = useState<SeasonMarkersDiagnostics | null>(null);
  const [pendingDetect, setPendingDetect] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [diagError, setDiagError] = useState<string | null>(null);
  const [editing, setEditing] = useState<EditDraft | null>(null);

  const mountedRef = useRef(true);
  const scopeGenRef = useRef(0);
  const prevActiveRef = useRef(false);
  const delegatedActiveRef = useRef(false);
  const loadSeqRef = useRef(0);
  const loadAbortRef = useRef<AbortController | null>(null);
  const onChangedRef = useRef(onChanged);
  onChangedRef.current = onChanged;
  const getFollowedRef = useRef(getFollowedMarkerDiagnostics);
  getFollowedRef.current = getFollowedMarkerDiagnostics;
  const seasonsRef = useRef(seasons);
  seasonsRef.current = seasons;
  const prevExternalRef = useRef({ isTv, libraryId, mediaItemId, selectedSeason });

  const targetSeason = isTv ? season : null;
  const effectiveMode: MarkerDetectMode = isTv ? mode : "theintrodb_only";
  const canDetectSingleEpisode = isTv && selectedSeason === season && selectedEpisode != null;

  const isCurrentScope = useCallback(
    (gen: number) => mountedRef.current && scopeGenRef.current === gen,
    [],
  );

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      scopeGenRef.current += 1;
      loadAbortRef.current?.abort();
    };
  }, []);

  useEffect(() => {
    const prev = prevExternalRef.current;
    prevExternalRef.current = { isTv, libraryId, mediaItemId, selectedSeason };
    if (!isTv) return;
    const itemChanged =
      prev.libraryId !== libraryId || prev.mediaItemId !== mediaItemId || prev.isTv !== isTv;
    const selectedSeasonChanged = prev.selectedSeason !== selectedSeason;
    if (selectedSeason != null && (itemChanged || selectedSeasonChanged)) {
      setSeason(selectedSeason);
    } else if (itemChanged) {
      setSeason(pickDefaultSeason(seasonsRef.current, selectedSeason));
    }
  }, [isTv, libraryId, mediaItemId, selectedSeason]);

  useEffect(() => {
    if (!isTv || seasons.length === 0) return;
    setSeason((current) =>
      seasons.includes(current) ? current : pickDefaultSeason(seasons),
    );
  }, [isTv, seasons]);

  const load = useCallback(
    async (
      expectedGen?: number,
      pollSignal?: AbortSignal,
      options?: { skipOnChanged?: boolean; fresh?: boolean },
    ): Promise<boolean> => {
      const gen = expectedGen ?? scopeGenRef.current;
      if (!isCurrentScope(gen)) return false;
      let signal: AbortSignal;
      if (pollSignal) {
        signal = pollSignal;
      } else {
        loadAbortRef.current?.abort();
        const controller = new AbortController();
        loadAbortRef.current = controller;
        signal = controller.signal;
      }
      const reqId = ++loadSeqRef.current;
      try {
        const followed = getFollowedRef.current?.(targetSeason);
        const shared = options?.fresh || options?.skipOnChanged ? null : followed?.request;
        const next = await (shared ?? fetchSeasonMarkers(libraryId, mediaItemId, targetSeason, signal));
        if (!isCurrentScope(gen) || signal.aborted) {
          return false;
        }
        if (reqId !== loadSeqRef.current) {
          return true;
        }
        const finishedActive = prevActiveRef.current && !next.active;
        const delegated = delegatedActiveRef.current || followed !== undefined ||
          getFollowedRef.current?.(targetSeason) !== undefined;
        prevActiveRef.current = next.active;
        delegatedActiveRef.current = next.active && delegated;
        setDiag(next);
        setDiagError(null);
        if (!next.active) {
          setPendingDetect(false);
        }
        if (finishedActive && !delegated && !options?.skipOnChanged && isCurrentScope(gen)) {
          onChangedRef.current?.();
        }
        return next.active;
      } catch (cause) {
        if (!isCurrentScope(gen) || signal.aborted) {
          return false;
        }
        if (reqId !== loadSeqRef.current) {
          return true;
        }
        setDiagError(`读取片头片尾诊断失败：${(cause as Error).message}`);
        return true;
      }
    },
    [isCurrentScope, libraryId, mediaItemId, targetSeason],
  );

  useEffect(() => {
    const gen = ++scopeGenRef.current;
    prevActiveRef.current = false;
    delegatedActiveRef.current = false;
    setPendingDetect(false);
    setDiag(null);
    setBusy(null);
    setMessage(null);
    setError(null);
    setDiagError(null);
    setEditing(null);
    void load(gen);
    return () => {
      scopeGenRef.current += 1;
      loadAbortRef.current?.abort();
    };
  }, [load]);

  const shouldPoll = (Boolean(diag?.active) || pendingDetect) && busy !== "delete";

  useEffect(() => {
    if (!shouldPoll) return;
    const gen = scopeGenRef.current;
    return startSingleFlightPoll(async (signal) => {
      if (!isCurrentScope(gen)) return false;
      return load(gen, signal);
    }, 2000);
  }, [shouldPoll, isCurrentScope, load]);

  const runDetect = async (singleEpisode: boolean) => {
    if (busy || (singleEpisode && !canDetectSingleEpisode)) return;
    const gen = scopeGenRef.current;
    const notifyOrigin = onChanged;
    const notifyDetection = onDetectionResult;
    const scope: Partial<ChapterTarget> = !isTv
      ? {}
      : singleEpisode && selectedEpisode != null
        ? { season, episode: selectedEpisode, ...(selectedFileId ? { file_id: selectedFileId } : {}) }
        : { season };
    const isCloudSync = effectiveMode === "theintrodb_only";
    const cloudChange = { kind: "cloud-sync" as const, scope };
    setBusy(singleEpisode ? "episode" : "season");
    setError(null);
    setMessage(null);
    try {
      const result = await detectItemMarkers(libraryId, mediaItemId, { ...scope, mode: effectiveMode }).then(
        (receipt) => ({ ok: true as const, receipt }),
        (cause: unknown) => ({ ok: false as const, cause }),
      );
      const started = !isCloudSync && result.ok && (result.receipt.queued || result.receipt.already_running);
      // The original chapter session can still be visible after the panel closes.
      // A cloud error may have committed earlier episodes, so re-read storage even on failure.
      if (isCloudSync) notifyDetection?.(cloudChange);
      else if (started && result.ok) {
        const jobId = result.receipt.job?.id;
        notifyDetection?.({ kind: "detection-started", scope, ...(jobId ? { jobId } : {}) });
      }
      if (!isCurrentScope(gen)) return;

      if (!result.ok) {
        setError(`提交检测失败：${(result.cause as Error).message}`);
        if (isCloudSync) {
          await load(gen, undefined, { skipOnChanged: true });
          if (!notifyDetection && isCurrentScope(gen)) notifyOrigin?.(cloudChange);
        }
        return;
      }

      const { receipt } = result;
      const skipNote =
        receipt.skipped_multi_unit > 0
          ? `（已自动跳过 ${receipt.skipped_multi_unit} 个合并集文件）`
          : "";
      if (isCloudSync) {
        if (!notifyDetection) notifyOrigin?.(cloudChange);
        const count = receipt.updated_episodes ?? 0;
        setMessage(
          count > 0
            ? `TheIntroDB 云端同步完成，已更新 ${count} 项标记${skipNote}。`
            : `TheIntroDB 云端同步完成，未发现可更新标记${skipNote}。`,
        );
        await load(gen, undefined, { skipOnChanged: true });
      } else {
        if (started) {
          prevActiveRef.current = true;
          delegatedActiveRef.current = notifyDetection !== undefined;
          setPendingDetect(true);
        }
        setMessage(
          receipt.already_running
            ? "该季已有片头片尾任务正在运行。"
            : receipt.queued
              ? `已提交片头片尾检测任务${skipNote}。`
              : `未创建新的片头片尾检测任务${skipNote}。`,
        );
        await load(gen);
      }
    } finally {
      if (isCurrentScope(gen)) setBusy(null);
    }
  };

  const handleCancel = async (targetFileId?: string) => {
    if (busy) return;
    const gen = scopeGenRef.current;
    setBusy("cancel");
    setError(null);
    setMessage(null);
    try {
      const receipt = await cancelFingerprintQueue({
        library_id: libraryId,
        media_id: mediaItemId,
        ...(isTv ? { season } : {}),
        ...(targetFileId ? { file_id: targetFileId } : {}),
        include_running: true,
      });
      if (!isCurrentScope(gen)) return;
      setMessage(
        receipt.cancelled_units === 0 && receipt.aborted_running === 0
          ? "当前没有可停止的检测。"
          : `已停止检测（取消 ${receipt.cancelled_units} 项，中断 ${receipt.aborted_running} 项在途读取）。`,
      );
      await load(gen, undefined, { fresh: true });
    } catch (cause) {
      if (isCurrentScope(gen)) setError(`取消检测失败：${(cause as Error).message}`);
    } finally {
      if (isCurrentScope(gen)) setBusy(null);
    }
  };

  const beginEdit = (row: SeasonEpisodeMarkerRow, targetLabel?: string) => {
    setEditing({
      fileId: row.file_id,
      fileVersion: row.file_version,
      targetLabel,
      season: row.season,
      episode: row.episode,
      durationMs: row.duration_ms,
      introStart: msToInputSeconds(row.marker?.intro_start_ms),
      introEnd: msToInputSeconds(row.marker?.intro_end_ms),
      outroStart: msToInputSeconds(row.marker?.outro_start_ms),
      outroEnd: msToInputSeconds(row.marker?.outro_end_ms),
      locked: true,
    });
    setError(null);
  };

  const submitManualEdit = async () => {
    if (!editing || busy) return;
    const validated = validateEditDraft(editing);
    if ("error" in validated) {
      setError(validated.error);
      return;
    }
    const gen = scopeGenRef.current;
    const notifyOrigin = onChanged;
    const target: ChapterTarget = {
      file_id: editing.fileId,
      ...(isTv && editing.season != null && editing.episode != null
        ? { season: editing.season, episode: editing.episode }
        : {}),
    };
    setBusy("manual");
    setError(null);
    try {
      await saveManualMarker(libraryId, mediaItemId, {
        ...target,
        file_version: editing.fileVersion,
        intro_start_ms: validated.introStartMs,
        intro_end_ms: validated.introEndMs,
        outro_start_ms: validated.outroStartMs,
        outro_end_ms: validated.outroEndMs,
        locked: editing.locked,
      });
      notifyOrigin?.({ kind: "saved", target });
      if (!isCurrentScope(gen)) return;
      const targetLabel =
        isTv && editing.episode != null ? `第 ${editing.episode} 集` : "正片";
      const lockAction = editing.locked ? "保存并锁定" : "保存并解锁";
      setEditing(null);
      setMessage(`已${lockAction}${targetLabel}片头片尾时间。`);
      await load(gen, undefined, { fresh: true });
    } catch (cause) {
      if (!isCurrentScope(gen)) return;
      if (isSourceVersionConflict(cause)) {
        setError(
          "源文件已替换为新版本，当前草稿已保留但未自动应用；请刷新并核对新版本剪辑后再重新编辑保存。",
        );
        await load(gen, undefined, { fresh: true });
      } else {
        setError(`保存人工标记失败：${(cause as Error).message}`);
      }
    } finally {
      if (isCurrentScope(gen)) setBusy(null);
    }
  };

  const handleDeleteMarker = async (row: SeasonEpisodeMarkerRow) => {
    if (busy) return;
    const gen = scopeGenRef.current;
    const notifyOrigin = onChanged;
    const target: ChapterTarget = {
      file_id: row.file_id,
      ...(isTv && row.season != null && row.episode != null
        ? { season: row.season, episode: row.episode }
        : {}),
    };
    // Invalidate any in-flight diagnostic load or poll before the DELETE starts
    // so a stale completion cannot fire an un-scoped onChanged() after clear.
    loadSeqRef.current += 1;
    loadAbortRef.current?.abort();
    setBusy("delete");
    setError(null);
    try {
      await deleteManualMarker(libraryId, mediaItemId, { ...target, file_version: row.file_version });
      // A committed clear belongs to the originating chapter session, not the panel lifetime.
      notifyOrigin?.({ kind: "cleared", target });
      if (!isCurrentScope(gen)) return;
      if (
        editing &&
        editing.fileId === row.file_id &&
        editing.season === row.season &&
        editing.episode === row.episode
      ) {
        setEditing(null);
      }
      const targetLabel = isTv && row.episode != null ? `第 ${row.episode} 集` : "正片";
      setMessage(`已清除${targetLabel}片头片尾标记。`);
      await load(gen, undefined, { skipOnChanged: true });
    } catch (cause) {
      if (!isCurrentScope(gen)) return;
      if (isSourceVersionConflict(cause)) {
        setError("源文件已替换为新版本，未能清除旧版本标记；已刷新列表，请重新核对后再操作。");
        await load(gen);
      } else {
        setError(`清除标记失败：${(cause as Error).message}`);
      }
    } finally {
      if (isCurrentScope(gen)) setBusy(null);
    }
  };

  const activePhase = diag?.active ? phaseLabel(diag.job?.phase) : null;
  const localizedSampling = samplingModeLabel(diag?.job?.sampling_mode);
  const rowDisplays = diag ? buildRowFileDisplays(diag.episodes, isTv) : null;

  return (
    <div className="mt-3 rounded-2xl border border-white/[0.08] bg-white/[0.03] p-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2 text-caption">
          {isTv && seasons.length > 0 && (
            <select
              aria-label="检测季选择"
              value={season}
              onChange={(e) => setSeason(Number(e.target.value))}
              className="rounded-lg border border-[var(--line)] bg-[var(--surface-inset)] px-2.5 py-1 text-[var(--text)]"
            >
              {seasons.map((s) => (
                <option key={s} value={s}>
                  {s === 0 ? "特别篇" : `第 ${s} 季`}
                </option>
              ))}
            </select>
          )}
          <select
            aria-label="片头片尾检测策略"
            value={effectiveMode}
            onChange={(e) => setMode(e.target.value as MarkerDetectMode)}
            className="rounded-lg border border-[var(--line)] bg-[var(--surface-inset)] px-2.5 py-1 text-[var(--text)]"
          >
            {isTv && <option value="reuse_valid">复用缓存重算（快速本地比对）</option>}
            {isTv && <option value="recapture">重新采样声纹（覆盖旧音频缓存）</option>}
            <option value="theintrodb_only">仅同步 TheIntroDB 云端</option>
          </select>
        </div>

        <div className="flex flex-wrap items-center gap-1.5 text-caption">
          <button
            type="button"
            disabled={busy != null}
            onClick={() => void runDetect(false)}
            className="rounded-lg bg-sky-500/20 px-3 py-1 font-medium text-sky-200 transition hover:bg-sky-500/30 disabled:opacity-40"
          >
            {isTv ? "检测本季" : "同步云端标记"}
          </button>
          {canDetectSingleEpisode && (
            <button
              type="button"
              disabled={busy != null}
              onClick={() => void runDetect(true)}
              className="rounded-lg border border-white/12 bg-white/[0.06] px-3 py-1 text-white/85 transition hover:bg-white/[0.12] disabled:opacity-40"
            >
              {`检测第 ${selectedEpisode} 集`}
            </button>
          )}
          {diag?.active && (
            <button
              type="button"
              disabled={busy != null}
              onClick={() => void handleCancel()}
              className="rounded-lg border border-red-400/25 bg-red-500/15 px-3 py-1 text-red-200 transition hover:bg-red-500/25 disabled:opacity-40"
            >
              取消当前检测
            </button>
          )}
          <button
            type="button"
            disabled={busy != null}
            onClick={() => void load(undefined, undefined, { fresh: true })}
            className="rounded-lg border border-white/10 px-2.5 py-1 text-white/60 transition hover:bg-white/[0.06] hover:text-white/90 disabled:opacity-40"
          >
            刷新诊断
          </button>
        </div>
      </div>

      {diag?.paused && (
        <p className="mt-2 text-caption text-amber-200/80">
          后台声纹队列当前处于暂停状态；上方手动触发的检测任务仍可立即执行。
        </p>
      )}

      {diag?.job && (
        <div className="mt-2.5 flex flex-wrap items-center gap-3 rounded-xl border border-white/[0.06] bg-black/20 px-3 py-2 text-caption text-white/70">
          <span>
            最近任务：
            {diag.job.status === "running" || diag.job.status === "queued"
              ? "进行中"
              : diag.job.status === "succeeded"
                ? "已完成"
                : diag.job.status === "partial"
                  ? "部分完成"
                  : diag.job.status === "cancelled"
                    ? "已取消"
                    : "失败"}
          </span>
          {activePhase && <span>阶段：{activePhase}</span>}
          {localizedSampling && <span>模式：{localizedSampling}</span>}
          <span>
            进度：{diag.job.completed}/{diag.job.total}（成功 {diag.job.succeeded}
            {diag.job.partial > 0 ? `，部分完成 ${diag.job.partial}` : ""}
            {diag.job.failed > 0 ? `，失败 ${diag.job.failed}` : ""}）
          </span>
        </div>
      )}

      {message && (
        <p role="status" className="mt-2 text-caption text-emerald-300/85">
          {message}
        </p>
      )}
      {error && (
        <p role="alert" className="mt-2 text-caption text-amber-300/90">
          {error}
        </p>
      )}
      {diagError && (
        <div role="alert" className="mt-2 flex flex-wrap items-center gap-2 text-caption text-amber-300/90">
          <span>{diagError}</span>
          <button
            type="button"
            disabled={busy != null}
            onClick={() => void load(undefined, undefined, { fresh: true })}
            className="underline hover:text-amber-200 disabled:opacity-40"
          >
            重试读取诊断
          </button>
        </div>
      )}

      {editing && (
        <MarkerEditForm
          editing={editing}
          setEditing={setEditing}
          isTv={isTv}
          busy={busy}
          onSubmit={() => void submitManualEdit()}
        />
      )}

      {diag && diag.episodes.length > 0 && (
        <MarkerEpisodesTable
          diag={diag}
          isTv={isTv}
          busy={busy}
          selectedFileId={selectedFileId}
          rowDisplays={rowDisplays}
          onCancel={(fileId) => void handleCancel(fileId)}
          onBeginEdit={beginEdit}
          onDeleteMarker={(row) => void handleDeleteMarker(row)}
        />
      )}
    </div>
  );
}
