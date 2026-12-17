"use client";

import { useState } from "react";

import { cleanupCompletedSubscriptions } from "@/lib/api/subscription-settings";

export function CleanupCompletedSubscriptionsAction({
  completedCount,
  onCleaned,
}: {
  completedCount: number;
  onCleaned: () => void;
}) {
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  if (completedCount <= 0) return null;

  async function handleConfirm() {
    if (busy) return;
    setBusy(true);
    setError(null);
    try {
      await cleanupCompletedSubscriptions();
      setConfirmOpen(false);
      onCleaned();
    } catch {
      setError("清理已完成订阅失败，请稍后重试");
    } finally {
      setBusy(false);
    }
  }

  return (
    <>
      <button
        type="button"
        onClick={() => {
          setError(null);
          setConfirmOpen(true);
        }}
        className="btn-glass inline-flex items-center gap-1.5 px-3 py-1.5 text-sub font-medium text-white/85 transition hover:text-white"
      >
        清理已完成订阅 ({completedCount})
      </button>

      {confirmOpen && (
        <div
          role="dialog"
          aria-modal="true"
          aria-labelledby="cleanup-completed-title"
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/70 px-4 backdrop-blur-sm"
          onClick={() => {
            if (!busy) setConfirmOpen(false);
          }}
        >
          <div
            className="w-full max-w-md rounded-2xl border border-white/12 bg-[var(--surface-elevated,#141720)] p-6 shadow-2xl"
            onClick={(event) => event.stopPropagation()}
          >
            <h3
              id="cleanup-completed-title"
              className="text-body font-semibold text-white"
            >
              清理 {completedCount} 条已完成订阅？
            </h3>
            <p className="mt-2.5 text-sub leading-6 text-[var(--text-muted)]">
              仅删除已处于「已完成」状态的订阅记录及其定时搜索任务，
              <strong className="font-medium text-white/85">
                不会删除媒体库中的视频文件，也不会删除下载器里的种子
              </strong>
              。进行中和已暂停的订阅不受影响。
            </p>
            {error && <p className="mt-3 text-xs text-[var(--danger)]">{error}</p>}
            <div className="mt-5 flex items-center justify-end gap-2.5">
              <button
                type="button"
                disabled={busy}
                onClick={() => setConfirmOpen(false)}
                className="btn-glass px-3.5 py-1.5 text-sub font-medium text-white/80 disabled:opacity-50"
              >
                取消
              </button>
              <button
                type="button"
                disabled={busy}
                onClick={() => void handleConfirm()}
                className="rounded-lg bg-white/90 px-4 py-1.5 text-sub font-semibold text-black transition hover:bg-white disabled:opacity-50"
              >
                {busy ? "清理中…" : "确认清理"}
              </button>
            </div>
          </div>
        </div>
      )}
    </>
  );
}
