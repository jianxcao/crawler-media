"use client";

import { type FormEvent, useCallback, useEffect, useState } from "react";

import { Modal } from "@/components/modal";
import { ProcessLogViewer } from "@/components/plugins/ProcessLogViewer";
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

function ProcessTrustModal({
  info,
  password,
  grantError,
  busy,
  onPasswordChange,
  onClose,
  onSubmit,
}: {
  info: ProcessPluginStatusResponse;
  password: string;
  grantError: string | null;
  busy: boolean;
  onPasswordChange: (val: string) => void;
  onClose: () => void;
  onSubmit: (e: FormEvent) => void;
}) {
  if (!info.trust) return null;
  return (
    <Modal
      open
      onClose={() => {
        if (!busy) onClose();
      }}
      label="确认授予独立进程执行信任"
      width="md"
    >
      <form onSubmit={onSubmit} className="space-y-4 p-6">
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
            onChange={(e) => onPasswordChange(e.target.value)}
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
            disabled={busy}
            onClick={onClose}
            className="btn-glass px-3.5 py-1.5 text-caption"
          >
            取消
          </button>
          <button
            type="submit"
            disabled={busy}
            className="btn-accent rounded-full px-4 py-1.5 text-caption font-semibold disabled:opacity-50"
          >
            {busy ? "验证中…" : "确认授予"}
          </button>
        </div>
      </form>
    </Modal>
  );
}

/**
 * Compact single-row status banner rendered on the plugin main page ONLY when
 * action is required (untrusted binary, or enabled plugin whose process is down).
 * Renders nothing when the process is trusted and healthy.
 */
export function PluginProcessBanner({
  pluginId,
  pluginEnabled,
  refreshKey,
  onChanged,
  onOpenAdvanced,
}: {
  pluginId: string;
  pluginEnabled: boolean;
  refreshKey?: string;
  onChanged?: () => void;
  onOpenAdvanced: () => void;
}) {
  const [info, setInfo] = useState<ProcessPluginStatusResponse | null>(null);
  const [busy, setBusy] = useState<"trust" | "restart" | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [grantOpen, setGrantOpen] = useState(false);
  const [password, setPassword] = useState("");
  const [grantError, setGrantError] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      setError(null);
      setInfo(await getProcessPluginStatus(pluginId));
    } catch {
      // Keep main workspace uncluttered; details are accessible in Advanced.
    }
  }, [pluginId]);

  useEffect(() => {
    void load();
  }, [load, refreshKey]);

  const handleConfirmGrant = async (e: FormEvent) => {
    e.preventDefault();
    if (!info?.trust) return;
    if (!password) {
      setGrantError("请输入管理员密码");
      return;
    }
    setBusy("trust");
    setGrantError(null);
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
      onChanged?.();
    } catch (err) {
      setError((err as Error).message || "重新拉起子进程失败");
    } finally {
      setBusy(null);
    }
  };

  if (!info) return null;

  const isUntrusted = info.trust !== null && !info.trust.trusted;
  const isDown =
    pluginEnabled &&
    !isUntrusted &&
    (info.status.state === "stopped" || info.status.state === "degraded");

  if (!isUntrusted && !isDown) return null;

  return (
    <>
      <div
        role="alert"
        className={`flex flex-wrap items-center justify-between gap-3 rounded-xl border px-4 py-2.5 text-caption ${
          info.status.state === "degraded"
            ? "border-[var(--danger)]/30 bg-[var(--danger)]/10 text-[var(--danger)]"
            : "border-amber-400/30 bg-amber-400/10 text-amber-100"
        }`}
      >
        <div className="min-w-0 flex-1">
          {isUntrusted
            ? "独立进程尚未授予执行信任，启用前需管理员确认。"
            : info.status.state === "degraded"
              ? `独立进程已熔断降级${info.status.last_error ? `：${info.status.last_error}` : "。"}`
              : "独立进程当前未运行，可尝试重新拉起或查看日志。"}
          {error && <span className="ml-2 text-[var(--danger)]">{error}</span>}
        </div>
        <div className="flex shrink-0 items-center gap-2">
          {isUntrusted ? (
            <button
              type="button"
              disabled={busy !== null}
              onClick={() => {
                setPassword("");
                setGrantError(null);
                setGrantOpen(true);
              }}
              className="btn-accent rounded-full px-3.5 py-1 text-caption font-semibold disabled:opacity-50"
            >
              授予执行信任
            </button>
          ) : (
            <>
              <button
                type="button"
                disabled={busy !== null}
                onClick={() => void handleRestart()}
                className="btn-accent rounded-full px-3.5 py-1 text-caption font-semibold disabled:opacity-50"
              >
                {busy === "restart" ? "拉起中…" : "重新拉起"}
              </button>
              <button
                type="button"
                onClick={onOpenAdvanced}
                className="btn-glass px-3 py-1 text-caption"
              >
                查看日志
              </button>
            </>
          )}
        </div>
      </div>

      {grantOpen && info.trust && (
        <ProcessTrustModal
          info={info}
          password={password}
          grantError={grantError}
          busy={busy === "trust"}
          onPasswordChange={setPassword}
          onClose={() => setGrantOpen(false)}
          onSubmit={(e) => void handleConfirmGrant(e)}
        />
      )}
    </>
  );
}

export function PluginProcessPanel({
  pluginId,
  pluginEnabled,
  refreshKey,
  writableDirSlots,
  onChanged,
}: {
  pluginId: string;
  pluginEnabled?: boolean;
  refreshKey?: string;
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
  }, [load, refreshKey]);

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

  const refreshLogs = async () => {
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

  const handleToggleLogs = async () => {
    if (logs !== null) {
      setLogs(null);
      return;
    }
    await refreshLogs();
  };

  const statusBadge = PROCESS_BADGE[info?.status.state ?? "stopped"] ?? PROCESS_BADGE.stopped;
  const isDown = info?.status.state === "stopped" || info?.status.state === "degraded";
  const canRestart = Boolean(info?.trust?.trusted) && pluginEnabled !== false;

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
            disabled={busy !== null || !canRestart}
            onClick={() => void handleRestart()}
            className="btn-glass px-3 py-1 text-caption disabled:opacity-50"
          >
            {busy === "restart" ? (isDown ? "拉起中…" : "重启中…") : isDown ? "重新拉起" : "重启进程"}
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
        <ProcessLogViewer
          lines={logs}
          loading={busy === "logs"}
          onRefresh={() => void refreshLogs()}
        />
      )}

      {grantOpen && info?.trust && (
        <ProcessTrustModal
          info={info}
          password={password}
          grantError={grantError}
          busy={busy === "trust"}
          onPasswordChange={setPassword}
          onClose={() => setGrantOpen(false)}
          onSubmit={(e) => void handleConfirmGrant(e)}
        />
      )}
    </section>
  );
}
