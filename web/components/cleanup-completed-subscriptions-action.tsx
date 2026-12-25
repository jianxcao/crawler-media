"use client";

import { useState } from "react";

import { Modal } from "@/components/modal";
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
        className="btn-glass inline-flex items-center gap-1.5 px-3 py-1.5 text-sub font-medium text-[var(--text)] transition"
      >
        清理已完成订阅 ({completedCount})
      </button>

      <Modal
        open={confirmOpen}
        onClose={() => {
          if (!busy) setConfirmOpen(false);
        }}
        label={`清理 ${completedCount} 条已完成订阅`}
        width="md"
      >
        <div className="p-6">
          <h3 className="text-body font-semibold text-[var(--text)]">
            清理 {completedCount} 条已完成订阅？
          </h3>
          <p className="mt-2.5 text-sub leading-6 text-[var(--text-muted)]">
            仅删除已处于「已完成」状态的订阅记录及其定时搜索任务，
            <strong className="font-medium text-[var(--text)]">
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
              className="btn-glass px-3.5 py-1.5 text-sub font-medium disabled:opacity-50"
            >
              取消
            </button>
            <button
              type="button"
              disabled={busy}
              onClick={() => void handleConfirm()}
              className="btn-accent px-4 py-1.5 text-sub font-semibold disabled:opacity-50"
            >
              {busy ? "清理中…" : "确认清理"}
            </button>
          </div>
        </div>
      </Modal>
    </>
  );
}
