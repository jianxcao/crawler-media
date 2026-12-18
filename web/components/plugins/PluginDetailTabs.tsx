"use client";

import { useState } from "react";
import { Link, useLocation } from "react-router-dom";

import { Modal } from "@/components/modal";
import {
  type AuditEventView,
  type PluginDetailView as PluginDetailData,
  type PluginEventDeliveryView,
  type PluginGrantSpec,
  type PluginPermissionsView,
  type PluginTaskView,
  type UiDescriptorView,
  type UiTrustPreparationView,
  ensureOperationSucceeded,
  newIdempotencyKey,
  runPluginTask,
  updatePluginTask,
  waitOperationTerminal,
} from "@/lib/api/plugins";

import { usePluginTaskReceipts } from "./usePluginTaskReceipts";

export function PluginOverviewSection({
  pluginId,
  detail,
  uiDesc,
  uiAuthExpired,
  busyAction,
  onPrepareTrust,
  onRevokeTrust,
}: {
  pluginId: string;
  detail: PluginDetailData;
  uiDesc: UiDescriptorView | null;
  uiAuthExpired: boolean;
  busyAction: string | null;
  onPrepareTrust: () => void;
  onRevokeTrust: () => void;
}) {
  const location = useLocation();
  const loginNext =
    location.pathname + location.search || `/plugin-apps/${encodeURIComponent(pluginId)}`;
  return (
    <div className="grid gap-5 md:grid-cols-2">
      <section className="space-y-3 rounded-xl border border-white/10 bg-white/[0.03] p-5">
        <h2 className="text-body font-semibold text-[var(--text)]">运行时摘要</h2>
        <dl className="grid grid-cols-2 gap-3 text-caption">
          <div>
            <dt className="text-[var(--text-faint)]">生命周期</dt>
            <dd className="mt-0.5 font-medium text-[var(--text)]">{detail.lifecycle}</dd>
          </div>
          <div>
            <dt className="text-[var(--text-faint)]">健康状态</dt>
            <dd className="mt-0.5 font-medium text-[var(--text)]">{detail.health}</dd>
          </div>
          <div className="col-span-2">
            <dt className="text-[var(--text-faint)]">Package Hash</dt>
            <dd className="mt-0.5 break-all font-mono text-[11px] text-[var(--text-muted)]">
              {detail.package_hash}
            </dd>
          </div>
        </dl>
      </section>

      <section className="space-y-3 rounded-xl border border-white/10 bg-white/[0.03] p-5">
        <h2 className="text-body font-semibold text-[var(--text)]">UI 信任边界</h2>
        {uiAuthExpired ? (
          <div
            role="alert"
            className="space-y-2 rounded-lg border border-amber-400/30 bg-amber-400/10 p-3 text-caption"
          >
            <p className="font-medium text-[var(--text)]">
              Cookie 会话已失效或未建立（HTTP 401），无法校验插件前端界面。
            </p>
            <p className="text-[var(--text-muted)]">
              请重新登录以刷新同源浏览器 Cookie 后再查看或授权插件 UI。
            </p>
            <Link
              to={`/login?next=${encodeURIComponent(loginNext)}`}
              className="btn-accent inline-flex rounded-full px-3.5 py-1 text-caption font-semibold"
            >
              重新登录
            </Link>
          </div>
        ) : uiDesc ? (
          <div className="space-y-3 text-caption">
            <p className="text-[var(--text-muted)]">
              模式：{uiDesc.ui_mode} · 状态：
              <strong className={uiDesc.ui_trusted ? "text-emerald-300" : "text-amber-300"}>
                {uiDesc.ui_trusted ? "已信任" : "未信任"}
              </strong>
              （trust rev #{uiDesc.trust?.revision ?? 0}）
            </p>
            <p className="break-all font-mono text-[11px] text-[var(--text-faint)]">
              bundle_sha256: {uiDesc.bundle_sha256}
            </p>
            <div className="flex flex-wrap gap-2">
              {!uiDesc.ui_trusted ? (
                <button
                  type="button"
                  disabled={busyAction !== null}
                  onClick={onPrepareTrust}
                  className="btn-accent rounded-full px-4 py-1.5 text-caption font-semibold"
                >
                  授予 UI 信任…
                </button>
              ) : (
                <button
                  type="button"
                  disabled={busyAction !== null}
                  onClick={onRevokeTrust}
                  className="btn-glass btn-glass--danger px-3.5 py-1.5 text-caption font-medium"
                >
                  撤销 UI 信任
                </button>
              )}
            </div>
          </div>
        ) : (
          <p className="text-caption text-[var(--text-faint)]">
            纯 schema 模式插件（无前端联邦脚本需要信任）。
          </p>
        )}
      </section>
    </div>
  );
}

export function TrustGrantModal({
  trustPrep,
  reauthPassword,
  trustBusy,
  onPasswordChange,
  onClose,
  onConfirm,
}: {
  trustPrep: UiTrustPreparationView;
  reauthPassword: string;
  trustBusy: boolean;
  onPasswordChange: (pw: string) => void;
  onClose: () => void;
  onConfirm: (e: React.FormEvent) => void;
}) {
  return (
    <Modal open topmost onClose={trustBusy ? () => {} : onClose} label="授予插件 UI 信任" width="lg">
      <form onSubmit={onConfirm} className="space-y-4 p-6">
        <h2 className="text-title font-bold text-[var(--text)]">确认授予 UI 信任</h2>
        <p className="text-sub text-[var(--text-muted)]">
          受信任后，插件前端脚本将以当前管理员的权限运行。请核对插件包和前端资源的摘要：
        </p>
        <div className="space-y-2 rounded-xl border border-white/10 bg-white/[0.03] p-3 text-caption">
          <p>
            插件：{trustPrep.plugin_id} (remote: {trustPrep.remote_name})
          </p>
          <p className="break-all font-mono text-[11px]">package_sha256: {trustPrep.package_sha256}</p>
          <p className="break-all font-mono text-[11px]">bundle_sha256: {trustPrep.bundle_sha256}</p>
          <p>能力：{trustPrep.capabilities.join(", ") || "无"}</p>
          <p>入口：{trustPrep.surfaces.map((s) => `${s.kind}:${s.id}`).join(", ")}</p>
        </div>
        <div>
          <label
            htmlFor="ui-trust-password"
            className="mb-1 block text-caption font-medium text-[var(--text-muted)]"
          >
            管理员密码二次验证
          </label>
          <input
            id="ui-trust-password"
            type="password"
            required
            value={reauthPassword}
            onChange={(e) => onPasswordChange(e.target.value)}
            className="w-full rounded-lg border border-white/10 bg-white/[0.06] px-3 py-2 text-ui text-[var(--text)]"
          />
        </div>
        <div className="flex justify-end gap-2">
          <button type="button" disabled={trustBusy} onClick={onClose} className="btn-glass px-4 py-2 text-sub">
            取消
          </button>
          <button
            type="submit"
            disabled={trustBusy || !reauthPassword}
            className="btn-accent rounded-full px-4 py-2 text-sub font-semibold disabled:opacity-50"
          >
            {trustBusy ? "验证中…" : "确认信任此版本的界面"}
          </button>
        </div>
      </form>
    </Modal>
  );
}

export function PluginPermissionsTab({
  perms,
  pluginEditable = true,
  busyAction,
  onGrantAll,
  onRevokeGrant,
}: {
  perms: PluginPermissionsView;
  pluginEditable?: boolean;
  busyAction: string | null;
  onGrantAll: () => void;
  onRevokeGrant: (grant: PluginGrantSpec) => void;
}) {
  const canGrantAll =
    pluginEditable && busyAction === null && perms.required_capabilities.length > 0;
  return (
    <div className="space-y-4 rounded-xl border border-white/10 bg-white/[0.03] p-5">
      <div className="flex items-center justify-between gap-2">
        <h2 className="text-body font-semibold text-[var(--text)]">能力授予</h2>
        <button
          type="button"
          disabled={!canGrantAll}
          onClick={onGrantAll}
          className="btn-glass px-3 py-1.5 text-caption font-medium disabled:opacity-50"
        >
          同步授予全部声明能力
        </button>
      </div>
      {!pluginEditable && (
        <div className="rounded-lg border border-amber-400/20 bg-amber-400/[0.06] px-3.5 py-2 text-caption text-amber-200">
          请先停用插件并等待排空完成后再同步授予能力。
        </div>
      )}
      <div className="space-y-2">
        {perms.effective_grants.map((g, idx) => (
          <div
            key={`${g.capability}-${idx}`}
            className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-white/10 bg-white/[0.02] px-3.5 py-2.5 text-caption"
          >
            <div>
              <span className="font-mono font-medium text-[var(--text)]">{g.capability}</span>
              <span className="ml-2 text-[var(--text-faint)]">
                {typeof g.scope === "string" ? g.scope : JSON.stringify(g.scope)} · {g.status}
              </span>
            </div>
            {g.status === "granted" ? (
              <button
                type="button"
                disabled={busyAction !== null}
                onClick={() =>
                  onRevokeGrant({
                    capability: g.capability,
                    scope: g.scope,
                    sensitive: g.sensitive,
                  })
                }
                className="text-caption text-[var(--danger)] hover:underline disabled:opacity-50"
              >
                撤销
              </button>
            ) : (
              <span className="text-caption text-[var(--text-faint)]">已撤销</span>
            )}
          </div>
        ))}
      </div>
    </div>
  );
}

async function runDefaultTaskAction(
  pluginId: string,
  task: PluginTaskView,
  kind: "toggle" | "run",
  onTasksChanged?: () => void,
) {
  if (kind === "toggle") {
    const op = await updatePluginTask(
      pluginId,
      task.id,
      {
        enabled: !task.enabled,
        schedule: { interval_secs: task.schedule.interval_secs },
        config: task.config ?? {},
      },
      task.definition_revision,
      newIdempotencyKey(),
    );
    ensureOperationSucceeded(await waitOperationTerminal(op));
    onTasksChanged?.();
    return;
  }
  if (!task.enabled) return;
  const runOp = await runPluginTask(pluginId, task.id, {}, task.definition_revision, newIdempotencyKey());
  ensureOperationSucceeded(await waitOperationTerminal(runOp));
  onTasksChanged?.();
}

export function PluginTasksTab({
  pluginId,
  tasks,
  busyAction,
  onRunTask,
  onToggleTask,
  onTasksChanged,
}: {
  pluginId: string;
  tasks: PluginTaskView[];
  busyAction: string | null;
  onRunTask?: (task: PluginTaskView) => Promise<boolean>;
  onToggleTask?: (task: PluginTaskView) => void;
  onTasksChanged?: () => void;
}) {
  const { pages, load: loadReceipts } = usePluginTaskReceipts(pluginId);
  const [localBusy, setLocalBusy] = useState<string | null>(null);
  const [taskError, setTaskError] = useState<string | null>(null);
  const isBusy = busyAction !== null || localBusy !== null;

  async function trigger(task: PluginTaskView, kind: "toggle" | "run") {
    setTaskError(null);
    if (kind === "toggle" && onToggleTask) return onToggleTask(task);
    if (kind === "run" && onRunTask) {
      if (await onRunTask(task)) await loadReceipts(task);
      return;
    }
    setLocalBusy(`${kind}:${task.id}`);
    try {
      await runDefaultTaskAction(pluginId, task, kind, onTasksChanged);
      if (kind === "run" && task.enabled) await loadReceipts(task);
    } catch (e) {
      setTaskError(e instanceof Error ? e.message : "执行任务操作失败");
    } finally {
      setLocalBusy(null);
    }
  }

  return (
    <div className="space-y-4">
      {taskError && (
        <div
          role="alert"
          className="rounded-xl border border-[var(--danger)]/30 bg-[var(--danger)]/10 px-4 py-3 text-caption text-[var(--danger)]"
        >
          {taskError}
        </div>
      )}
      {tasks.map((task) => {
        const receiptPage = pages[task.binding_id];
        const receipts = receiptPage?.items ?? [];
        return (
          <div key={task.id} className="space-y-3 rounded-xl border border-white/10 bg-white/[0.03] p-5">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div>
                <h3 className="text-body font-semibold text-[var(--text)]">{task.id}</h3>
                <p className="text-caption text-[var(--text-faint)]">
                  状态: {task.enabled ? "已启用" : "已停用"} · interval: {task.schedule.interval_secs ?? "-"}s · rev #{task.definition_revision}
                </p>
              </div>
              <div className="flex flex-wrap items-center gap-2">
                <button
                  type="button"
                  disabled={isBusy}
                  onClick={() => void trigger(task, "toggle")}
                  className="btn-glass px-3 py-1.5 text-caption font-medium"
                >
                  {task.enabled ? "停用" : "启用"}
                </button>
                <button
                  type="button"
                  disabled={receiptPage?.loading}
                  onClick={() => void loadReceipts(task)}
                  className="btn-glass px-3 py-1.5 text-caption"
                >
                  查看回执
                </button>
                <button
                  type="button"
                  disabled={isBusy || !task.enabled}
                  title={task.enabled ? undefined : "任务已停用，请先启用再运行"}
                  onClick={() => void trigger(task, "run")}
                  className="btn-accent rounded-full px-3.5 py-1.5 text-caption font-semibold"
                >
                  立即运行
                </button>
              </div>
            </div>
            {receiptPage?.error && <p role="alert" className="text-caption text-[var(--danger)]">{receiptPage.error}</p>}
            {receipts.length > 0 && (
              <div className="space-y-1 border-t border-white/10 pt-2 text-caption text-[var(--text-muted)]">
                {receipts.map((r) => (
                  <div key={r.operation_id} className="flex justify-between gap-3">
                    <span>
                      <span>
                        {r.state === "succeeded" && r.phase === "dispatched"
                          ? "已派发（不代表任务已完成）"
                          : r.state === "succeeded" && r.phase === "task-updated"
                            ? "任务设置已保存"
                            : `${r.state} (${r.phase})`}
                      </span>
                      {r.job_id && (
                        <span className="block break-all text-[var(--text-faint)]">Job ID: {r.job_id}</span>
                      )}
                    </span>
                    <span className="text-[var(--text-faint)]">{r.observed_at}</span>
                  </div>
                ))}
                {receiptPage?.cursor && (
                  <button type="button" disabled={receiptPage.loading} onClick={() => void loadReceipts(task, true)}
                    className="btn-glass mt-2 px-3 py-1.5 text-caption">
                    加载更早回执
                  </button>
                )}
              </div>
            )}
          </div>
        );
      })}
    </div>
  );
}

export function PluginAuditTab({
  events,
  audit,
  busyAction,
  onRequeueEvent,
}: {
  events: PluginEventDeliveryView[];
  audit: AuditEventView[];
  busyAction: string | null;
  onRequeueEvent: (eventId: string) => void;
}) {
  return (
    <div className="space-y-6">
      <section className="space-y-3 rounded-xl border border-white/10 bg-white/[0.03] p-5">
        <h2 className="text-body font-semibold text-[var(--text)]">Outbox 事件投递</h2>
        {events.length === 0 ? (
          <p className="text-caption text-[var(--text-faint)]">暂无事件投递记录。</p>
        ) : (
          <div className="space-y-2">
            {events.map((ev) => (
              <div
                key={ev.event_id}
                className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-white/10 bg-white/[0.02] px-3.5 py-2.5 text-caption"
              >
                <div>
                  <span className="font-medium text-[var(--text)]">
                    {ev.event_kind.startsWith(`${ev.event_domain}.`)
                      ? ev.event_kind
                      : `${ev.event_domain}.${ev.event_kind}`}
                  </span>
                  <span className="ml-2 text-[var(--text-muted)]">
                    status: {ev.status} · attempts: {ev.attempt_count}
                  </span>
                  {ev.last_error && <p className="text-[var(--danger)]">{ev.last_error}</p>}
                </div>
                {(ev.status === "dead_letter" || ev.status === "failed") && (
                  <button
                    type="button"
                    disabled={busyAction !== null}
                    onClick={() => onRequeueEvent(ev.event_id)}
                    className="btn-glass px-3 py-1 text-caption font-medium"
                  >
                    重新入队
                  </button>
                )}
              </div>
            ))}
          </div>
        )}
      </section>

      <section className="space-y-3 rounded-xl border border-white/10 bg-white/[0.03] p-5">
        <h2 className="text-body font-semibold text-[var(--text)]">管理审计日志</h2>
        <div className="space-y-2">
          {audit.map((item) => (
            <div
              key={item.operation_id}
              className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-white/10 bg-white/[0.02] px-3.5 py-2 text-caption"
            >
              <div>
                <span className="font-medium text-[var(--text)]">{item.action}</span>
                <span className="ml-2 text-[var(--text-muted)]">
                  {item.state} ({item.phase})
                </span>
              </div>
              <span className="text-[var(--text-faint)]">{item.created_at}</span>
            </div>
          ))}
        </div>
      </section>
    </div>
  );
}
