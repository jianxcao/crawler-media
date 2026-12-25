"use client";

import { type FormEvent, useCallback, useEffect, useState } from "react";

import { Modal } from "@/components/modal";
import {
  getProcessPluginLogs,
  getProcessPluginStatus,
  grantProcessPluginTrust,
  notifyPluginsChanged,
  type ProcessPluginStatusResponse,
  reauthPluginAdmin,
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
  onChanged,
}: {
  pluginId: string;
  writableDirSlots?: string[];
  onChanged?: () => void;
}) {
  const [info, setInfo] = useState<ProcessPluginStatusResponse | null>(null);
  const [logs, setLogs] = useState<string[] | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [grantOpen, setGrantOpen] = useState(false);
  const [password, setPassword] = useState("");
  const [grantError, setGrantError] = useState<string | null>(null);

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

  const handleTrustClick = async () => {
    if (!info?.trust) return;
    if (!info.trust.trusted) {
      setPassword("");
      setGrantError(null);
      setGrantOpen(true);
      return;
    }
    setBusy("trust");
    setError(null);
    try {
      await revokeProcessPluginTrust(pluginId, info.trust.trust_revision);
      await load();
      notifyPluginsChanged();
      onChanged?.();
    } catch (err) {
      setError((err as Error).message || "撤销进程执行信任失败");
    } finally {
      setBusy(null);
    }
  };

  const handleConfirmGrant = async (e: FormEvent) => {
    e.preventDefault();
    if (!info?.trust) return;
    if (!password) {
      setGrantError("请输入管理员密码");
      return;
    }
    setBusy("trust");
    setGrantError(null);
    setError(null);
    try {
      const reauth = await reauthPluginAdmin(password, "plugin-process-trust");
      await grantProcessPluginTrust(pluginId, {
        expected_revision: info.trust.trust_revision,
        reauth_token: reauth.reauth_token,
        package_sha256: info.trust.package_sha256,
        binary_sha256: info.trust.binary_sha256,
      });
      setGrantOpen(false);
      setPassword("");
      await load();
      notifyPluginsChanged();
      onChanged?.();
    } catch (err) {
      setGrantError((err as Error).message || "授予进程执行信任失败");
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
                onClick={() => void handleTrustClick()}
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

      {grantOpen && info?.trust && (
        <Modal
          open
          onClose={() => {
            if (busy !== "trust") setGrantOpen(false);
          }}
          label="确认授予独立进程执行信任"
          width="md"
        >
          <form onSubmit={(e) => void handleConfirmGrant(e)} className="space-y-4 p-6">
            <h3 className="text-title font-bold text-[var(--text)]">确认授予独立进程执行信任</h3>
            <p className="rounded-lg border border-amber-400/30 bg-amber-400/10 px-3 py-2 text-caption text-amber-100">
              此操作将允许该原生二进制以宿主 UID / GID / 附加组 / umask 直接运行（不在 Wasmtime 沙箱内）。请核对以下摘要：
            </p>
            <dl className="space-y-1.5 break-all rounded-lg border border-white/10 bg-white/[0.03] p-3 font-mono text-[11px] text-[var(--text-muted)]">
              <div><dt className="inline text-[var(--text-faint)]">平台：</dt><dd className="inline">{info.trust.platform}</dd></div>
              <div><dt className="inline text-[var(--text-faint)]">包摘要：</dt><dd className="inline">{info.trust.package_sha256}</dd></div>
              <div><dt className="inline text-[var(--text-faint)]">二进制摘要：</dt><dd className="inline">{info.trust.binary_sha256}</dd></div>
            </dl>
            <label className="block space-y-1.5 text-caption">
              <span className="text-[var(--text-muted)]">管理员密码</span>
              <input
                type="password"
                autoComplete="current-password"
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                className="w-full rounded-lg border border-white/15 bg-black/30 px-3 py-2 text-sub text-[var(--text)]"
                placeholder="输入当前管理员密码以确认授权"
              />
            </label>
            {grantError && (
              <p role="alert" className="text-caption text-[var(--danger)]">{grantError}</p>
            )}
            <div className="flex justify-end gap-2">
              <button
                type="button"
                disabled={busy === "trust"}
                onClick={() => setGrantOpen(false)}
                className="btn-glass px-3.5 py-1.5 text-caption"
              >
                取消
              </button>
              <button
                type="submit"
                disabled={busy === "trust"}
                className="btn-accent rounded-full px-4 py-1.5 text-caption font-semibold disabled:opacity-50"
              >
                {busy === "trust" ? "验证中…" : "确认授予"}
              </button>
            </div>
          </form>
        </Modal>
      )}
    </section>
  );
}
