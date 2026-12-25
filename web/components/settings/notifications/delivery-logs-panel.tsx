"use client";

import { FilterMenu } from "@/components/filter-menu";
import { RefreshIcon } from "@/components/icons";
import {
  CATEGORY_LABEL_MAP,
  NOTIFICATION_CATEGORIES,
  type DeliveryLogFilter,
  type NotificationCategory,
  type NotificationChannel,
  type NotificationDeliveryLog,
  type NotificationDeliveryStatus,
} from "@/lib/api/notifications";

const STATUS_STYLE: Record<NotificationDeliveryStatus, { label: string; cls: string }> = {
  delivered: { label: "已送达", cls: "bg-emerald-500/15 text-emerald-300 border-emerald-400/25" },
  failed: { label: "失败", cls: "bg-rose-500/15 text-rose-300 border-rose-400/25" },
  unknown: { label: "未知", cls: "bg-amber-500/15 text-amber-300 border-amber-400/25" },
  dropped: { label: "已丢弃", cls: "bg-white/10 text-white/60 border-white/15" },
};

function formatTime(epochMsOrSecs: number): string {
  const ms = epochMsOrSecs > 10_000_000_000 ? epochMsOrSecs : epochMsOrSecs * 1000;
  if (!Number.isFinite(ms) || ms <= 0) return "—";
  return new Date(ms).toLocaleString("zh-CN", {
    hour12: false,
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

export interface DeliveryLogsPanelProps {
  logs: NotificationDeliveryLog[];
  channels: NotificationChannel[];
  filter: DeliveryLogFilter;
  loading: boolean;
  onFilterChange: (next: DeliveryLogFilter) => void;
  onRefresh: () => void;
}

export function DeliveryLogsPanel({
  logs,
  channels,
  filter,
  loading,
  onFilterChange,
  onRefresh,
}: DeliveryLogsPanelProps) {
  const channelName = (id: string) => channels.find((c) => c.id === id)?.name ?? id.slice(0, 8);

  return (
    <section className="css-glass !rounded-2xl p-5">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h3 className="text-sub font-semibold text-[var(--text)]">近期投递记录</h3>
          <p className="mt-0.5 text-caption text-[var(--text-faint)]">
            错误信息已自动脱敏（隐藏 token、secret 与 webhook key）
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <FilterMenu<string>
            label="渠道"
            ariaLabel="按渠道筛选投递记录"
            value={filter.channel_id ?? ""}
            options={[
              { value: "", label: "全部" },
              ...channels.map((ch) => ({ value: ch.id, label: ch.name })),
            ]}
            onChange={(val) => onFilterChange({ ...filter, channel_id: val })}
          />
          <FilterMenu<string>
            label="分类"
            ariaLabel="按分类筛选投递记录"
            value={filter.category ?? ""}
            options={[
              { value: "", label: "全部" },
              ...NOTIFICATION_CATEGORIES.map((cat) => ({ value: cat.id, label: cat.label })),
            ]}
            onChange={(val) =>
              onFilterChange({
                ...filter,
                category: val as NotificationCategory | "",
              })
            }
          />
          <FilterMenu<string>
            label="状态"
            ariaLabel="按状态筛选投递记录"
            value={filter.status ?? ""}
            options={[
              { value: "", label: "全部" },
              { value: "delivered", label: "已送达" },
              { value: "failed", label: "失败" },
              { value: "unknown", label: "未知" },
              { value: "dropped", label: "已丢弃" },
            ]}
            onChange={(val) =>
              onFilterChange({
                ...filter,
                status: val as NotificationDeliveryStatus | "",
              })
            }
          />
          <button
            type="button"
            disabled={loading}
            onClick={onRefresh}
            className="btn-glass btn-glass--muted px-3 py-1.5 text-caption font-medium"
          >
            <RefreshIcon className="size-3.5" />
            <span>{loading ? "刷新中…" : "刷新"}</span>
          </button>
        </div>
      </div>

      <div className="mt-4 overflow-x-auto">
        {logs.length === 0 ? (
          <p className="rounded-xl border border-white/[0.06] bg-white/[0.02] px-4 py-8 text-center text-caption text-[var(--text-faint)]">
            {loading ? "正在加载投递记录…" : "暂无符合条件的投递记录"}
          </p>
        ) : (
          <table className="w-full min-w-[680px] border-collapse text-left text-caption">
            <thead>
              <tr className="border-b border-white/[0.08] text-[var(--text-faint)]">
                <th className="py-2 pr-3 font-medium">时间</th>
                <th className="py-2 pr-3 font-medium">渠道</th>
                <th className="py-2 pr-3 font-medium">分类</th>
                <th className="py-2 pr-3 font-medium">标题</th>
                <th className="py-2 pr-3 font-medium">状态</th>
                <th className="py-2 pr-3 font-medium">尝试</th>
                <th className="py-2 font-medium">错误摘要</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-white/[0.05]">
              {logs.map((row) => {
                const st = STATUS_STYLE[row.status];
                return (
                  <tr key={row.id} className="align-top text-[var(--text-muted)]">
                    <td className="whitespace-nowrap py-2.5 pr-3 font-mono text-[11px]">
                      {formatTime(row.created_at)}
                    </td>
                    <td className="whitespace-nowrap py-2.5 pr-3 text-[var(--text)]">
                      {channelName(row.channel_id)}
                    </td>
                    <td className="whitespace-nowrap py-2.5 pr-3">
                      <span className="rounded-md border border-white/[0.08] bg-white/[0.04] px-2 py-0.5 text-[11px]">
                        {CATEGORY_LABEL_MAP[row.category] ?? row.category}
                      </span>
                    </td>
                    <td className="max-w-[220px] truncate py-2.5 pr-3 text-[var(--text)]">
                      {row.title}
                    </td>
                    <td className="whitespace-nowrap py-2.5 pr-3">
                      <span className={`rounded-full border px-2 py-0.5 text-[11px] font-medium ${st.cls}`}>
                        {st.label}
                      </span>
                    </td>
                    <td className="whitespace-nowrap py-2.5 pr-3 font-mono">{row.attempts}</td>
                    <td className="max-w-[280px] break-words py-2.5 text-[11px] text-[var(--danger)]">
                      {row.error_message || <span className="text-[var(--text-faint)]">—</span>}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        )}
      </div>
    </section>
  );
}
