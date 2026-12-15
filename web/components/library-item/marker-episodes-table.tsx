"use client";

import type {
  EpisodeMarkerDetection,
  KindDetectionStatus,
  SeasonEpisodeMarkerRow,
  SeasonMarkersDiagnostics,
} from "@/lib/api/libraries";

import {
  formatRange,
  sourceBadgeLabel,
  type RowFileDisplay,
} from "./marker-control-helpers";

function rowDetectionTerminalNote(
  detection: EpisodeMarkerDetection | null,
): { label: string; error: string | null; tone: "failed" | "cancelled" | "partial" } | null {
  if (!detection) return null;
  const trimmedError = detection.error?.trim() || null;
  if (detection.status === "failed") {
    return { label: "检测失败", error: trimmedError, tone: "failed" };
  }
  if (detection.status === "cancelled") {
    return { label: "已取消", error: trimmedError, tone: "cancelled" };
  }
  if (detection.status === "partial" && trimmedError) {
    return { label: "部分完成", error: trimmedError, tone: "partial" };
  }
  return null;
}

function renderKindCell(
  range: string | null,
  multiUnit: boolean,
  detection: KindDetectionStatus | null | undefined,
) {
  if (range) {
    const uncertainNote =
      !multiUnit && detection?.status === "uncertain"
        ? detection.reason_label.trim() || null
        : null;
    return (
      <>
        <div>{range}</div>
        {uncertainNote && (
          <div className="mt-0.5 text-micro text-amber-300/85">{uncertainNote}</div>
        )}
      </>
    );
  }
  return (
    <span className="text-white/45">
      {multiUnit ? "合并文件跳过" : detection?.reason_label ?? "未识别"}
    </span>
  );
}

export function MarkerEpisodesTable({
  diag,
  isTv,
  busy,
  selectedFileId,
  rowDisplays,
  onCancel,
  onBeginEdit,
  onDeleteMarker,
}: {
  diag: SeasonMarkersDiagnostics;
  isTv: boolean;
  busy: string | null;
  selectedFileId?: string | null;
  rowDisplays: Map<string, RowFileDisplay> | null;
  onCancel: (fileId: string) => void;
  onBeginEdit: (row: SeasonEpisodeMarkerRow, editTargetLabel?: string) => void;
  onDeleteMarker: (row: SeasonEpisodeMarkerRow) => void;
}) {
  return (
    <div className="mt-3 max-h-72 overflow-y-auto rounded-xl border border-white/[0.06]">
      <table className="w-full text-left text-caption text-white/75">
        <thead className="border-b border-white/[0.06] bg-white/[0.02] text-white/50">
          <tr>
            <th className="px-3 py-1.5">{isTv ? "集" : "单元"}</th>
            <th className="px-3 py-1.5">片头</th>
            <th className="px-3 py-1.5">片尾</th>
            <th className="px-3 py-1.5">来源</th>
            <th className="px-3 py-1.5 text-right">操作</th>
          </tr>
        </thead>
        <tbody className="divide-y divide-white/[0.04]">
          {diag.episodes.map((row) => {
            const introRange = formatRange(
              row.marker?.intro_start_ms,
              row.marker?.intro_end_ms,
            );
            const outroRange = formatRange(
              row.marker?.outro_start_ms,
              row.marker?.outro_end_ms,
            );
            const rowActive =
              diag.active &&
              (row.detection?.status === "queued" || row.detection?.status === "running");
            const rowKey = `${row.file_id}:${row.episode ?? "whole"}`;
            const display = rowDisplays?.get(rowKey);
            const isSelectedFile =
              Boolean(display?.showFileName) &&
              selectedFileId != null &&
              row.file_id === selectedFileId;
            const terminalNote = rowDetectionTerminalNote(row.detection);
            return (
              <tr key={rowKey}>
                <td className="px-3 py-1.5 font-medium text-white/85">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <span>
                      {isTv && row.episode != null
                        ? `E${String(row.episode).padStart(2, "0")}`
                        : "正片"}
                    </span>
                    {display?.fileLabel && (
                      <span className="max-w-[16rem] truncate font-normal text-white/55">
                        {display.fileLabel}
                      </span>
                    )}
                    {isSelectedFile && (
                      <span className="rounded bg-sky-500/20 px-1.5 py-0.5 text-micro font-medium text-sky-200">
                        当前文件
                      </span>
                    )}
                  </div>
                  {terminalNote && (
                    <div
                      className={`mt-0.5 flex flex-wrap items-center gap-1.5 text-micro font-normal ${
                        terminalNote.tone === "failed"
                          ? "text-red-300/90"
                          : "text-amber-300/85"
                      }`}
                    >
                      <span
                        className={`rounded px-1.5 py-0.5 ${
                          terminalNote.tone === "failed"
                            ? "bg-red-500/15 text-red-200"
                            : "bg-amber-500/15 text-amber-200"
                        }`}
                      >
                        {terminalNote.label}
                      </span>
                      {terminalNote.error && (
                        <span className="max-w-[20rem] truncate" title={terminalNote.error}>
                          {terminalNote.error}
                        </span>
                      )}
                    </div>
                  )}
                </td>
                <td className="px-3 py-1.5">
                  {renderKindCell(introRange, row.multi_unit, row.detection?.intro)}
                </td>
                <td className="px-3 py-1.5">
                  {renderKindCell(outroRange, row.multi_unit, row.detection?.outro)}
                </td>
                <td className="px-3 py-1.5">
                  {row.marker ? (
                    <span className="rounded bg-white/[0.08] px-1.5 py-0.5 text-micro text-white/80">
                      {sourceBadgeLabel(row.marker.source, row.marker.locked)}
                    </span>
                  ) : (
                    <span className="text-white/35">—</span>
                  )}
                </td>
                <td className="px-3 py-1.5 text-right">
                  {!row.multi_unit && (
                    <div className="inline-flex items-center gap-1.5">
                      {rowActive && (
                        <button
                          type="button"
                          disabled={busy != null}
                          onClick={() => onCancel(row.file_id)}
                          className="text-amber-300 hover:underline disabled:opacity-40"
                        >
                          停止
                        </button>
                      )}
                      <button
                        type="button"
                        disabled={busy != null}
                        onClick={() => onBeginEdit(row, display?.editTargetLabel)}
                        className="text-sky-300 hover:underline disabled:opacity-40"
                      >
                        编辑/锁定
                      </button>
                      {row.marker && (
                        <button
                          type="button"
                          disabled={busy != null}
                          onClick={() => onDeleteMarker(row)}
                          className="text-white/50 hover:text-red-300 disabled:opacity-40"
                        >
                          清除
                        </button>
                      )}
                    </div>
                  )}
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}
