"use client";

import { useMemo, useState } from "react";

import { parseProcessLogLine, type ProcessLogLevel } from "@/components/plugins/processLogFormat";

const LOG_LEVEL_BADGE: Record<ProcessLogLevel, string> = {
  ERROR: "border-rose-400/35 bg-rose-500/15 text-rose-300",
  WARN: "border-amber-400/35 bg-amber-500/15 text-amber-200",
  INFO: "border-sky-400/30 bg-sky-500/15 text-sky-200",
  DEBUG: "border-white/15 bg-white/[0.06] text-[var(--text-muted)]",
  TRACE: "border-white/10 bg-white/[0.04] text-[var(--text-faint)]",
};

export function ProcessLogViewer({
  lines,
  loading,
  onRefresh,
}: {
  lines: string[];
  loading: boolean;
  onRefresh: () => void;
}) {
  const [levelFilter, setLevelFilter] = useState<"ALL" | "INFO" | "WARN" | "ERROR">("ALL");
  const [query, setQuery] = useState("");
  const [copied, setCopied] = useState(false);

  const parsed = useMemo(() => lines.map(parseProcessLogLine), [lines]);
  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    return parsed.filter((entry) => {
      if (levelFilter !== "ALL" && entry.level !== levelFilter) return false;
      if (!q) return true;
      if (entry.message.toLowerCase().includes(q)) return true;
      if (entry.raw.toLowerCase().includes(q)) return true;
      return entry.fields.some(
        (f) => f.key.toLowerCase().includes(q) || f.value.toLowerCase().includes(q),
      );
    });
  }, [parsed, levelFilter, query]);

  const handleCopy = async () => {
    const text = filtered.map((e) => e.raw).join("\n");
    if (!text) return;
    try {
      await navigator.clipboard.writeText(text);
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1600);
    } catch {
      // Clipboard may be unavailable outside secure context.
    }
  };

  return (
    <div className="space-y-2.5 rounded-xl border border-white/10 bg-[#0b0f17]/85 p-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-1.5">
          {(
            [
              { id: "ALL", label: "全部" },
              { id: "INFO", label: "INFO" },
              { id: "WARN", label: "WARN" },
              { id: "ERROR", label: "ERROR" },
            ] as const
          ).map((item) => (
            <button
              key={item.id}
              type="button"
              onClick={() => setLevelFilter(item.id)}
              className={`rounded-full px-2.5 py-0.5 text-[11px] font-medium transition ${
                levelFilter === item.id
                  ? "border border-sky-400/40 bg-sky-500/25 text-sky-200"
                  : "border border-white/10 bg-white/[0.04] text-[var(--text-muted)] hover:text-[var(--text)]"
              }`}
            >
              {item.label}
            </button>
          ))}
          <span className="ml-1 text-[11px] text-[var(--text-faint)]">
            {filtered.length} / {parsed.length} 行
          </span>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <input
            type="search"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder="过滤日志关键词…"
            aria-label="过滤日志关键词"
            className="w-44 rounded-lg border border-white/12 bg-black/40 px-2.5 py-1 text-[12px] text-[var(--text)] placeholder:text-[var(--text-faint)] focus:border-sky-400/40 focus:outline-none"
          />
          <button
            type="button"
            disabled={loading}
            onClick={onRefresh}
            className="btn-glass px-2.5 py-1 text-[11px] disabled:opacity-50"
          >
            {loading ? "刷新中…" : "刷新日志"}
          </button>
          <button
            type="button"
            disabled={filtered.length === 0}
            onClick={() => void handleCopy()}
            className="btn-glass px-2.5 py-1 text-[11px] disabled:opacity-50"
          >
            {copied ? "已复制" : "复制"}
          </button>
        </div>
      </div>

      <div className="max-h-[48vh] min-h-[220px] divide-y divide-white/[0.05] overflow-auto rounded-lg border border-white/[0.07] bg-black/45 font-mono text-[12px] scroll-thin">
        {filtered.length === 0 ? (
          <div className="flex h-[180px] items-center justify-center text-caption text-[var(--text-faint)]">
            {parsed.length === 0 ? "（暂无日志输出）" : "（没有匹配的日志行）"}
          </div>
        ) : (
          filtered.map((entry, idx) => (
            <div
              key={`${idx}-${entry.timestamp ?? "plain"}`}
              className="flex flex-wrap items-baseline gap-x-2.5 gap-y-1 px-3 py-2 leading-relaxed hover:bg-white/[0.03]"
            >
              {entry.localTime && (
                <span
                  title={entry.timestamp ?? undefined}
                  className="shrink-0 text-[11px] tabular-nums text-[var(--text-faint)]"
                >
                  {entry.localTime}
                </span>
              )}
              {entry.stream === "stderr" && (
                <span className="shrink-0 rounded border border-rose-400/35 bg-rose-500/15 px-1.5 py-0.2 text-[10px] font-semibold text-rose-300">
                  stderr
                </span>
              )}
              {entry.level && (
                <span
                  className={`shrink-0 rounded border px-1.5 py-0.2 text-[10px] font-semibold tracking-wide ${LOG_LEVEL_BADGE[entry.level]}`}
                >
                  {entry.level}
                </span>
              )}
              <span className="min-w-0 break-words font-sans text-[12.5px] text-[var(--text)]">
                {entry.message || "—"}
              </span>
              {entry.fields.length > 0 && (
                <span className="flex flex-wrap items-center gap-1.5">
                  {entry.fields.map((field, fidx) => (
                    <span
                      key={`${field.key}-${fidx}`}
                      className="inline-flex max-w-full items-baseline gap-1 break-all rounded-md border border-white/[0.08] bg-white/[0.04] px-1.5 py-0.5 text-[11px]"
                    >
                      <span className="text-[var(--text-faint)]">{field.key}</span>
                      <span className="text-sky-200/90">{field.value}</span>
                    </span>
                  ))}
                </span>
              )}
            </div>
          ))
        )}
      </div>
    </div>
  );
}
