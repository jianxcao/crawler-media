"use client";

import { useCallback, useEffect, useState } from "react";

import {
  getProcessPluginLogs,
  getProcessPluginStatus,
  grantProcessPluginTrust,
  type ProcessPluginStatusResponse,
  restartProcessPlugin,
  revokeProcessPluginTrust,
} from "@/lib/api/plugins";

const PROCESS_BADGE: Record<string, { text: string; cls: string }> = {
  ready: { text: "运行中", cls: "border-emerald-400/30 bg-emerald-400/15 text-emerald-300" },
  starting: { text: "启动中", cls: "border-amber-400/30 bg-amber-400/15 text-amber-200" },
  backoff: { text: "退避重启中", cls: "border-amber-400/30 bg-amber-400/15 text-amber-200" },
  degraded: { text: "熔断降级", cls: "border-[var(--danger)]/30 bg-[var(--danger)]/15 text-[var(--danger)]" },
  stopped: { text: "已停止", cls: "border-white/15 bg-white/[0.06] text-[var(--text-muted)]" },
};

export function PluginProcessPanel({
  pluginId,
  writableDirSlots,
}: {
  pluginId: string;
  writableDirSlots?: string[];
}) {
  const [info, setInfo] = useState<ProcessPluginStatusResponse | null>(null);
  const [logs, setLogs] = useState<string[] | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      setError(null);
      setInfo(await getProcessPluginStatus(pluginId));
    } catch (err) {
      setError((err as Error).message || "无法读取子进程状态");
    }
  }, [pluginId]);

  useEffect(() => {
    void load();
  }, [load]);

  const handleTrustToggle = async () => {
    if (!info?.trust) return;
    setBusy("trust");
    setError(null);
    try {
      if (info.trust.trusted) {
        await revokeProcessPluginTrust(pluginId, info.trust.trust_revision);
      } else {
        await grantProcessPluginTrust(pluginId, info.trust.trust_revision);
      }
      await load();
    } catch (err) {
      setError((err as Error).message || "更新进程执行信任失败");
    } finally {
      setBusy(null);
    }
  };

  const handleRestart = async () => {
    setBusy("restart");
    setError(null);
    try {
      await restartProcessPlugin(pluginId);
      await load();
    } catch (err) {
      setError((err as Error).message || "重启子进程失败");
    } finally {
      setBusy(null);
    }
  };

  const handleToggleLogs = async () => {
    if (logs !== null) {
      setLogs(null);
      return;
    }
    setBusy("logs");
    setError(null);
    try {
      setLogs((await getProcessPluginLogs(pluginId, 200)).lines);
    } catch (err) {
      setError((err as Error).message || "读取日志失败");
    } finally {
      setBusy(null);
    }
  };

  const statusBadge = PROCESS_BADGE[info?.status.state ?? "stopped"] ?? PROCESS_BADGE.stopped;

  return (
    <section className="space-y-4 rounded-xl border border-amber-400/25 bg-amber-400/[0.04] p-5">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          <h2 className="text-body font-semibold text-[var(--text)]">独立进程运行时</h2>
          <span className={`rounded-full border px-2.5 py-0.5 text-micro font-medium ${statusBadge.cls}`}>
            {statusBadge.text}
          </span>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <button type="button" disabled={busy !== null} onClick={() => void load()} className="btn-glass px-3 py-1 text-caption">
            刷新
          </button>
          <button
            type="button"
            disabled={busy !== null || info?.status.state === "stopped"}
            onClick={() => void handleRestart()}
            className="btn-glass px-3 py-1 text-caption disabled:opacity-50"
          >
            {busy === "restart" ? "重启中…" : "重启进程"}
          </button>
          <button type="button" disabled={busy !== null} onClick={() => void handleToggleLogs()} className="btn-glass px-3 py-1 text-caption">
            {logs !== null ? "收起日志" : "查看日志"}
          </button>
        </div>
      </div>

      <p className="rounded-lg border border-amber-400/30 bg-amber-400/10 px-3 py-2 text-caption text-amber-100">
        该插件以原生独立进程运行（与宿主共享 UID / GID / 附加组 / umask，不在 Wasmtime 沙箱内）。仅在确认来源与二进制摘要可信后再授予执行信任。
      </p>

      {error && (
        <p role="alert" className="text-caption text-[var(--danger)]">{error}</p>
      )}

      {info && (
        <div className="grid gap-4 md:grid-cols-2 text-caption">
          <dl className="space-y-1.5 rounded-lg border border-white/10 bg-white/[0.03] p-3.5">
            <div>
              <dt className="inline text-[var(--text-faint)]">PID：</dt>
              <dd className="inline font-mono text-[var(--text)]">{info.status.pid ?? "-"}</dd>
            </div>
            <div>
              <dt className="inline text-[var(--text-faint)]">平台：</dt>
              <dd className="inline font-mono text-[var(--text)]">{info.status.platform ?? "-"}</dd>
            </div>
            <div>
              <dt className="inline text-[var(--text-faint)]">重启次数：</dt>
              <dd className="inline font-mono text-[var(--text)]">{info.status.restart_count}</dd>
            </div>
            {info.status.last_error && (
              <div className="text-[var(--danger)]">最近错误：{info.status.last_error}</div>
            )}
            {writableDirSlots && writableDirSlots.length > 0 && (
              <div className="pt-1 text-[var(--text-muted)]">
                可写目录槽位：<span className="font-mono">{writableDirSlots.join(", ")}</span>（在「配置」页绑定）
              </div>
            )}
          </dl>

          {info.trust && (
            <div className="space-y-2 rounded-lg border border-white/10 bg-white/[0.03] p-3.5">
              <div className="flex items-center justify-between gap-2">
                <span>执行信任状态</span>
                <strong className={info.trust.trusted ? "text-emerald-300" : "text-amber-300"}>
                  {info.trust.trusted ? "已信任" : "未信任"}
                </strong>
              </div>
              <p className="break-all font-mono text-[11px] text-[var(--text-muted)]">
                binary: {info.trust.binary_path} ({info.trust.platform})
              </p>
              <p className="break-all font-mono text-[11px] text-[var(--text-faint)]">
                sha256: {info.trust.binary_sha256}
              </p>
              <button
                type="button"
                disabled={busy !== null}
                onClick={() => void handleTrustToggle()}
                className={
                  info.trust.trusted
                    ? "btn-glass btn-glass--danger px-3.5 py-1.5 text-caption font-medium"
                    : "btn-accent rounded-full px-4 py-1.5 text-caption font-semibold"
                }
              >
                {busy === "trust" ? "处理中…" : info.trust.trusted ? "撤销执行信任" : "授予执行信任"}
              </button>
            </div>
          )}
        </div>
      )}

      {logs !== null && (
        <pre className="max-h-64 overflow-auto rounded-lg border border-white/10 bg-black/50 p-3 font-mono text-[11px] leading-relaxed text-[var(--text-muted)] scroll-thin">
          {logs.length ? logs.join("\n") : "（暂无日志输出）"}
        </pre>
      )}
    </section>
  );
}
