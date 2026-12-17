"use client";

import { useEffect, useState } from "react";

import {
  getSubscriptionSettings,
  updateSubscriptionSettings,
} from "@/lib/api/subscription-settings";
import { usePermissions } from "@/lib/permissions";

export function SubscriptionCompletionSettingsCard() {
  const { isAdmin } = usePermissions();
  const [enabled, setEnabled] = useState(false);
  const [loaded, setLoaded] = useState(false);
  const [saving, setSaving] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    void getSubscriptionSettings()
      .then((data) => {
        if (cancelled) return;
        setEnabled(Boolean(data.auto_delete_completed));
        setLoaded(true);
      })
      .catch(() => {
        if (cancelled) return;
        setLoaded(true);
        setError("读取订阅完成清理设置失败");
      });
    return () => {
      cancelled = true;
    };
  }, []);

  async function toggle() {
    if (!isAdmin || saving) return;
    const next = !enabled;
    setSaving(true);
    setError(null);
    setNotice(null);
    try {
      const saved = await updateSubscriptionSettings({ auto_delete_completed: next });
      setEnabled(Boolean(saved.auto_delete_completed));
      setNotice(
        saved.auto_delete_completed
          ? "已开启：后续完成的订阅将自动移除订阅记录（保留媒体库文件与下载任务）"
          : "已关闭：完成的订阅将保留为已完成状态并停用定时搜索",
      );
    } catch {
      setError("保存设置失败，请稍后重试");
    } finally {
      setSaving(false);
    }
  }

  return (
    <section className="rounded-2xl border border-white/[0.08] bg-white/[0.03] p-5">
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="min-w-0 flex-1">
          <h3 className="text-body font-semibold text-white/90">订阅完成后自动删除</h3>
          <p className="mt-1.5 text-sub leading-6 text-[var(--text-muted)]">
            开启后，订阅目标全部入库完成（含 TMDB 已完结剧集）时会自动删除订阅记录与定时搜索任务，
            <strong className="font-medium text-white/80">不会删除媒体库文件或下载器中的种子</strong>。
            若开启了自动追下一季，会先创建下一季订阅再移除当前记录；开启洗版的订阅不会自动完结。
          </p>
        </div>
        <button
          type="button"
          role="switch"
          aria-checked={enabled}
          aria-label="订阅完成后自动删除"
          disabled={!loaded || !isAdmin || saving}
          onClick={() => void toggle()}
          className={`relative mt-0.5 inline-flex h-7 w-12 shrink-0 items-center rounded-full border transition ${
            enabled
              ? "border-emerald-400/50 bg-emerald-500/75"
              : "border-white/15 bg-white/10"
          } disabled:cursor-not-allowed disabled:opacity-50`}
        >
          <span
            className={`inline-block size-5 transform rounded-full bg-white shadow transition ${
              enabled ? "translate-x-6" : "translate-x-1"
            }`}
          />
        </button>
      </div>
      {notice && <p className="mt-3 text-xs text-emerald-300">{notice}</p>}
      {error && <p className="mt-3 text-xs text-[var(--danger)]">{error}</p>}
    </section>
  );
}
