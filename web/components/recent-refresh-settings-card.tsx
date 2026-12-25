"use client";

import type { EffectiveScrapeConfig, ScrapeSetting } from "@/lib/api/scrape";

const INPUT_CLASS =
  "w-full rounded-xl border border-white/[0.08] bg-white/[0.04] px-3 py-2 text-ui " +
  "text-[var(--text)] outline-none focus:border-[var(--accent)]/60";
const LABEL_CLASS = "mb-1.5 block text-sub font-medium text-[var(--text-muted)]";

function Toggle({
  label,
  hint,
  value,
  onChange,
}: {
  label: string;
  hint: string;
  value: boolean;
  onChange: (next: boolean) => void;
}) {
  return (
    <label className="flex cursor-pointer items-center justify-between gap-4 border-b border-white/[0.06] py-3 first:pt-0 last:border-b-0 last:pb-0">
      <div className="min-w-0">
        <p className="text-ui font-medium text-[var(--text)]">{label}</p>
        <p className="mt-0.5 text-caption leading-5 text-white/45">{hint}</p>
      </div>
      <input
        type="checkbox"
        checked={value}
        onChange={(e) => onChange(e.target.checked)}
        className="size-4 shrink-0 accent-[var(--accent)]"
      />
    </label>
  );
}

export function RecentRefreshSettingsCard({
  draft,
  effective,
  onChange,
}: {
  draft: ScrapeSetting;
  effective: EffectiveScrapeConfig | undefined;
  onChange: <K extends keyof ScrapeSetting>(key: K, value: ScrapeSetting[K]) => void;
}) {
  return (
    <section className="rounded-2xl border border-white/[0.08] bg-white/[0.03] p-5">
      <h4 className="mb-3 text-ui font-semibold text-[var(--text)]">定期刷新目录元数据</h4>
      <div className="space-y-4">
        <Toggle
          label="启用定期刷新目录元数据"
          hint="按间隔强制回源覆盖近期入库、未完结剧集与活跃订阅的元数据、分集、未锁定海报与 NFO；抓取失败则放弃并保留旧数据"
          value={draft.recent_refresh_enabled ?? effective?.recent_refresh_enabled ?? true}
          onChange={(v) => onChange("recent_refresh_enabled", v)}
        />
        <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
          <div>
            <label htmlFor="scrape-recent-refresh-interval-hours" className={LABEL_CLASS}>
              刷新间隔（小时，1–168）
            </label>
            <input
              id="scrape-recent-refresh-interval-hours"
              type="number"
              min={1}
              max={168}
              step={1}
              className={INPUT_CLASS}
              placeholder={String(effective?.recent_refresh_interval_hours ?? 24)}
              value={draft.recent_refresh_interval_hours ?? ""}
              onChange={(e) => {
                const raw = e.target.value.trim();
                onChange("recent_refresh_interval_hours", raw === "" ? null : Number(raw));
              }}
            />
          </div>
          <div>
            <label htmlFor="scrape-recent-refresh-days" className={LABEL_CLASS}>
              近期入库天数（0–365，0 为不按天数筛选）
            </label>
            <input
              id="scrape-recent-refresh-days"
              type="number"
              min={0}
              max={365}
              step={1}
              className={INPUT_CLASS}
              placeholder={String(effective?.recent_refresh_days ?? 14)}
              value={draft.recent_refresh_days ?? ""}
              onChange={(e) => {
                const raw = e.target.value.trim();
                onChange("recent_refresh_days", raw === "" ? null : Number(raw));
              }}
            />
          </div>
        </div>
        <Toggle
          label="包含未完结剧集"
          hint="同时刷新状态未完结且近 90 天内有活动或有活跃订阅的 TV 条目"
          value={draft.recent_refresh_ongoing_tv ?? effective?.recent_refresh_ongoing_tv ?? true}
          onChange={(v) => onChange("recent_refresh_ongoing_tv", v)}
        />
      </div>
    </section>
  );
}
