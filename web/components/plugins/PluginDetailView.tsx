"use client";

import { useCallback, useEffect, useRef, useState } from "react";
import { Link, useSearchParams } from "react-router-dom";

import { useConfirm, useToast } from "@/components/feedback";
import { Modal } from "@/components/modal";
import { PluginConfigHost } from "@/components/plugins/PluginConfigHost";
import {
  PluginAuditTab,
  PluginOverviewSection,
  PluginPermissionsTab,
  PluginTasksTab,
  TrustGrantModal,
} from "@/components/plugins/PluginDetailTabs";
import { PluginSurfaceHost } from "@/components/plugins/PluginSurfaceHost";
import { usePluginDetailActions } from "@/components/plugins/usePluginDetailActions";
import {
  type AuditEventView,
  fetchPluginUiDescriptor,
  getPluginDetail,
  getPluginPermissions,
  isPluginConfigEditable,
  listMarketUpdates,
  listPluginAudit,
  listPluginEvents,
  listPluginTasks,
  type PluginDetailView as PluginDetailData,
  type PluginEventDeliveryView,
  type PluginMarketUpdateInfo,
  type PluginPermissionsView,
  type PluginTaskView,
  type TaskReceiptView,
  type UiDescriptorView,
  type UiTrustPreparationView,
} from "@/lib/api/plugins";
import { HttpError } from "@/lib/http";
import { evictPluginFederationCache } from "@/lib/plugins/federation-loader";
import { useOptionalSession } from "@/lib/session";
import { useTheme } from "@/lib/ui-prefs";

type DetailTab = "main" | "config" | "overview" | "page" | "permissions" | "tasks" | "audit";
type AdvancedTab = "overview" | "permissions" | "tasks" | "audit";

const STATUS_LABEL: Record<string, { text: string; cls: string }> = {
  enabled: { text: "运行中", cls: "border-emerald-400/30 bg-emerald-400/15 text-emerald-300" },
  disabled: { text: "已停用", cls: "border-white/15 bg-white/[0.06] text-[var(--text-muted)]" },
  "installed-disabled": { text: "已停用", cls: "border-white/15 bg-white/[0.06] text-[var(--text-muted)]" },
  failed: { text: "异常", cls: "border-[#ff6b6b]/30 bg-[#ff6b6b]/15 text-[#ff6b6b]" },
  draining: { text: "处理中", cls: "border-amber-400/30 bg-amber-400/15 text-amber-300" },
  enabling: { text: "启动中", cls: "border-amber-400/30 bg-amber-400/15 text-amber-300" },
};

function isUnauthorizedError(err: unknown): boolean {
  if (err instanceof HttpError && err.status === 401) return true;
  return Boolean(err && typeof err === "object" && (err as { status?: unknown }).status === 401);
}

function pickPrimarySurface(
  uiDesc: UiDescriptorView | null,
  preferredSurfaceId?: string,
): UiDescriptorView["surfaces"][number] | null {
  if (!uiDesc) return null;
  if (preferredSurfaceId) {
    const preferred = uiDesc.surfaces.find(
      (s) => s.id === preferredSurfaceId && s.kind !== "config",
    );
    if (preferred) return preferred;
  }
  return (
    uiDesc.surfaces.find((s) => s.kind === "page") ??
    uiDesc.surfaces.find((s) => s.kind === "app") ??
    uiDesc.surfaces.find((s) => s.kind === "dashboard") ??
    null
  );
}

function PluginPageHeader({
  detail,
  marketUpdate,
  busyAction,
  onRunLifecycle,
  onUpgrade,
  onOpenAdvanced,
}: {
  detail: PluginDetailData;
  marketUpdate: PluginMarketUpdateInfo | null;
  busyAction: string | null;
  onRunLifecycle: (action: "enable" | "disable" | "uninstall") => void;
  onUpgrade: () => void;
  onOpenAdvanced: () => void;
}) {
  const status = STATUS_LABEL[detail.lifecycle] ?? STATUS_LABEL.disabled;
  return (
    <div className="flex flex-wrap items-center justify-between gap-4">
      <div className="space-y-1">
        <div className="flex items-center gap-2 text-caption text-[var(--text-faint)]">
          <Link to="/settings/plugins" className="hover:text-[var(--text)]">
            插件管理
          </Link>
        </div>
        <div className="flex flex-wrap items-center gap-2.5">
          <h1 className="text-[22px] font-semibold text-[var(--text)]">{detail.name}</h1>
          <span className="rounded-full border border-white/10 bg-white/[0.05] px-2.5 py-0.5 text-micro text-[var(--text-muted)]">
            v{detail.version}
          </span>
          <span className={`rounded-full border px-2.5 py-0.5 text-micro font-medium ${status.cls}`}>
            {status.text}
          </span>
        </div>
      </div>

      <div className="flex flex-wrap items-center gap-2">
        {marketUpdate && (
          <button
            type="button"
            disabled={busyAction !== null}
            onClick={onUpgrade}
            className="btn-glass border-amber-400/35 bg-amber-400/15 px-3.5 py-1.5 text-sub font-medium text-amber-200 disabled:opacity-50"
          >
            {busyAction === "upgrade" ? "更新中…" : `更新到 v${marketUpdate.entry.version}`}
          </button>
        )}
        <button
          type="button"
          disabled={busyAction !== null}
          onClick={() => onRunLifecycle(detail.enabled ? "disable" : "enable")}
          className="btn-accent rounded-full px-4 py-1.5 text-sub font-semibold disabled:opacity-50"
        >
          {busyAction === "enable"
            ? "启动中…"
            : busyAction === "disable"
              ? "停用中…"
              : detail.enabled
                ? "停用"
                : "启动"}
        </button>
        {detail.source !== "builtin" && (
          <button
            type="button"
            disabled={busyAction !== null}
            onClick={() => onRunLifecycle("uninstall")}
            className="btn-glass px-3.5 py-1.5 text-sub font-medium text-[#ff6b6b] disabled:opacity-50"
          >
            卸载
          </button>
        )}
        <button
          type="button"
          onClick={onOpenAdvanced}
          className="btn-glass px-3 py-1.5 text-sub font-medium text-[var(--text-muted)]"
        >
          高级
        </button>
      </div>
    </div>
  );
}

function PluginMainPanel({
  pluginId,
  detail,
  uiDesc,
  uiAuthExpired,
  primarySurface,
  reloadKey,
  busyAction,
  onGoConfig,
  onStart,
  onPrepareTrust,
}: {
  pluginId: string;
  detail: PluginDetailData;
  uiDesc: UiDescriptorView | null;
  uiAuthExpired: boolean;
  primarySurface: UiDescriptorView["surfaces"][number] | null;
  reloadKey: string;
  busyAction: string | null;
  onGoConfig: () => void;
  onStart: () => void;
  onPrepareTrust: () => void;
}) {
  const toast = useToast();
  const confirm = useConfirm();
  const theme = useTheme();

  if (uiAuthExpired) {
    return (
      <div role="alert" className="rounded-xl border border-amber-400/30 bg-amber-400/10 p-5 text-sub text-amber-200">
        当前浏览器的插件界面 Cookie 会话已失效 (HTTP 401)，请刷新或重新登录管理员账号后再试。
      </div>
    );
  }

  if (!detail.enabled) {
    return (
      <div className="css-glass flex flex-col items-center justify-center gap-4 px-6 py-12 text-center">
        <div className="space-y-1">
          <h2 className="text-body font-semibold text-[var(--text)]">「{detail.name}」当前未启动</h2>
          <p className="text-sub text-[var(--text-muted)]">
            请先完成配置，然后点击启动，插件及定时任务会自动开始运行。
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2.5">
          <button type="button" onClick={onGoConfig} className="btn-glass px-4 py-2 text-sub font-medium">
            前往配置
          </button>
          <button
            type="button"
            disabled={busyAction !== null}
            onClick={onStart}
            className="btn-accent rounded-full px-5 py-2 text-sub font-semibold disabled:opacity-50"
          >
            {busyAction === "enable" ? "启动中…" : "启动插件"}
          </button>
        </div>
      </div>
    );
  }

  if (uiDesc && !uiDesc.ui_trusted) {
    return (
      <div className="css-glass flex flex-wrap items-center justify-between gap-4 p-6">
        <div className="space-y-1">
          <h2 className="text-body font-semibold text-[var(--text)]">需要信任该插件界面</h2>
          <p className="text-sub text-[var(--text-muted)]">
            该插件界面尚未确认信任，首次打开前需要管理员确认。
          </p>
        </div>
        <button
          type="button"
          disabled={busyAction !== null}
          onClick={onPrepareTrust}
          className="btn-accent rounded-full px-4 py-2 text-sub font-semibold disabled:opacity-50"
        >
          授予 UI 信任
        </button>
      </div>
    );
  }

  if (!primarySurface) {
    return (
      <div className="css-glass p-6 text-sub text-[var(--text-muted)]">
        该插件正在后台运行，可在「配置」页调整参数。
      </div>
    );
  }

  return (
    <PluginSurfaceHost
      pluginId={pluginId}
      surfaceId={primarySurface.id}
      expectedKind={primarySurface.kind}
      reloadKey={reloadKey}
      deps={{
        theme: theme.id,
        notifyToast: (msg) => (msg.level === "error" ? toast.error(msg.message) : toast.info(msg.message)),
        openConfirm: (c) => confirm({ title: c.title, description: c.message, confirmLabel: c.confirmLabel }),
      }}
    />
  );
}

function usePluginDetailLoader(pluginId: string) {
  const sessionCtx = useOptionalSession();
  const sessionUserId = sessionCtx?.session.id ?? null;
  const [detail, setDetail] = useState<PluginDetailData | null>(null);
  const [uiDesc, setUiDesc] = useState<UiDescriptorView | null>(null);
  const [uiAuthExpired, setUiAuthExpired] = useState(false);
  const [perms, setPerms] = useState<PluginPermissionsView | null>(null);
  const [tasks, setTasks] = useState<PluginTaskView[]>([]);
  const [receiptsByTask, setReceiptsByTask] = useState<Record<string, TaskReceiptView[]>>({});
  const [audit, setAudit] = useState<AuditEventView[]>([]);
  const [events, setEvents] = useState<PluginEventDeliveryView[]>([]);
  const [marketUpdate, setMarketUpdate] = useState<PluginMarketUpdateInfo | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  const reqSeqRef = useRef(0);
  const loadedPluginRef = useRef<string | null>(null);

  const loadAll = useCallback(async () => {
    const seq = ++reqSeqRef.current;
    if (loadedPluginRef.current !== pluginId) {
      setLoading(true);
    }
    setError(null);
    let saw401 = false;
    try {
      const [det, ui, perm, taskPage, auditPage, evItems] = await Promise.all([
        getPluginDetail(pluginId),
        fetchPluginUiDescriptor(pluginId).catch((err: unknown) => {
          if (isUnauthorizedError(err)) saw401 = true;
          return null;
        }),
        getPluginPermissions(pluginId).catch(() => null),
        listPluginTasks(pluginId).catch(() => ({ items: [], next_cursor: null })),
        listPluginAudit(pluginId).catch(() => ({ items: [], next_cursor: null })),
        listPluginEvents(pluginId).catch(() => []),
      ]);
      if (seq !== reqSeqRef.current) return;
      loadedPluginRef.current = pluginId;
      const subjectMismatch = Boolean(
        ui && sessionUserId !== null && ui.subject_user_id !== sessionUserId,
      );
      const effectiveUi = subjectMismatch ? null : ui;
      const retainFederation = Boolean(
        effectiveUi &&
          effectiveUi.ui_trusted &&
          effectiveUi.ui_assets_present !== false &&
          effectiveUi.entry_url &&
          effectiveUi.surfaces.some((s) => s.mountable),
      );
      if (!retainFederation) {
        evictPluginFederationCache(pluginId);
      }
      setDetail(det);
      setUiDesc(effectiveUi);
      setUiAuthExpired(saw401);
      setPerms(perm);
      setTasks(taskPage.items);
      setAudit(auditPage.items);
      setEvents(evItems);
    } catch (err) {
      if (seq !== reqSeqRef.current) return;
      setError((err as Error).message || "读取插件详情失败");
    } finally {
      if (seq === reqSeqRef.current) {
        setLoading(false);
      }
    }
  }, [pluginId, sessionUserId]);

  useEffect(() => {
    void loadAll();
    return () => {
      reqSeqRef.current += 1;
    };
  }, [loadAll]);

  const detailVersion = detail?.version ?? null;
  useEffect(() => {
    setMarketUpdate(null);
    if (!detailVersion) {
      return;
    }
    const ac = new AbortController();
    listMarketUpdates(ac.signal)
      .then((map) => {
        if (!ac.signal.aborted) {
          setMarketUpdate(map.get(pluginId) ?? null);
        }
      })
      .catch(() => {
        if (!ac.signal.aborted) setMarketUpdate(null);
      });
    return () => ac.abort();
  }, [pluginId, detailVersion]);

  return {
    detail, uiDesc, uiAuthExpired, perms, tasks, receiptsByTask, setReceiptsByTask,
    audit, events, marketUpdate, loading, error, loadAll,
  };
}

export function PluginDetailView({
  pluginId,
  preferredSurfaceId,
}: {
  pluginId: string;
  preferredSurfaceId?: string;
}) {
  const [searchParams, setSearchParams] = useSearchParams();
  const explicitTab = searchParams.get("tab") as DetailTab | null;
  const state = usePluginDetailLoader(pluginId);
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [trustPrep, setTrustPrep] = useState<UiTrustPreparationView | null>(null);
  const [reauthPassword, setReauthPassword] = useState("");
  const [trustBusy, setTrustBusy] = useState(false);
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [advancedTab, setAdvancedTab] = useState<AdvancedTab>("overview");
  const actions = usePluginDetailActions({
    pluginId, detail: state.detail, uiDesc: state.uiDesc, perms: state.perms,
    trustPrep, reauthPassword, setBusyAction, setTrustPrep, setReauthPassword,
    setTrustBusy, setReceiptsByTask: state.setReceiptsByTask, loadAll: state.loadAll,
  });

  function selectTab(nextTab: DetailTab) {
    const next = new URLSearchParams(searchParams);
    next.set("tab", nextTab);
    next.delete("view");
    setSearchParams(next, { replace: true });
  }

  if (state.loading) {
    return <div className="mx-auto max-w-6xl p-8 text-sub text-[var(--text-muted)]">正在加载插件…</div>;
  }
  if (state.error || !state.detail) {
    return (
      <div className="mx-auto max-w-6xl space-y-4 p-8">
        <Link to="/settings/plugins" className="btn-glass inline-flex px-3.5 py-1.5 text-sub">
          返回插件管理
        </Link>
        <div role="alert" className="rounded-xl border border-[#ff6b6b]/30 bg-[#ff6b6b]/10 p-4 text-sub text-[#ff6b6b]">
          {state.error ?? "插件不存在"}
        </div>
      </div>
    );
  }

  const primarySurface = pickPrimarySurface(state.uiDesc, preferredSurfaceId);
  const hasMainSurface = primarySurface !== null;
  const effectiveTab: DetailTab = explicitTab ?? (state.detail.enabled && hasMainSurface ? "main" : "config");
  const isDirectAdvancedTab = effectiveTab === "overview" || effectiveTab === "permissions" || effectiveTab === "tasks" || effectiveTab === "audit";
  const reloadKey = `${state.detail.revision}:${state.detail.lifecycle}:${state.detail.enabled ? 1 : 0}:${state.detail.active_operation_id ?? ""}:${state.uiDesc?.trust?.revision ?? 0}`;
  const pluginEditable = isPluginConfigEditable(state.detail);

  function renderAdvancedSection(section: AdvancedTab) {
    if (!state.detail) return null;
    if (section === "overview") {
      return (
        <PluginOverviewSection
          pluginId={pluginId} detail={state.detail} uiDesc={state.uiDesc} uiAuthExpired={state.uiAuthExpired}
          busyAction={busyAction} onPrepareTrust={() => void actions.handlePrepareTrust()} onRevokeTrust={() => void actions.handleRevokeTrust()}
        />
      );
    }
    if (section === "permissions") {
      if (!state.perms) {
        return (
          <div className="rounded-xl border border-white/10 bg-white/[0.03] p-5 text-sub text-[var(--text-muted)]">
            无法加载插件权限信息，请稍后刷新重试。
          </div>
        );
      }
      return (
        <PluginPermissionsTab
          perms={state.perms} pluginEditable={pluginEditable} busyAction={busyAction}
          onGrantAll={() => void actions.handleGrantMissingPerms()} onRevokeGrant={(g) => void actions.handleRevokeSingleGrant(g)}
        />
      );
    }
    if (section === "tasks") {
      return (
        <PluginTasksTab
          pluginId={pluginId} tasks={state.tasks} receiptsByTask={state.receiptsByTask}
          onReceiptsLoaded={(taskId, items) => state.setReceiptsByTask((prev) => ({ ...prev, [taskId]: items }))}
          busyAction={busyAction} onToggleTask={(task) => void actions.handleToggleTask(task)}
          onRunTask={(task) => void actions.handleRunTask(task)} onTasksChanged={() => void state.loadAll()}
        />
      );
    }
    return <PluginAuditTab events={state.events} audit={state.audit} busyAction={busyAction} onRequeueEvent={(eventId) => void actions.handleRequeueEvent(eventId)} />;
  }

  return (
    <div className="scroll-thin scroll-safe h-full overflow-y-auto">
      <div className="mx-auto max-w-6xl space-y-5 px-6 pb-20 pt-8 max-md:px-4">
        <PluginPageHeader
          detail={state.detail}
          marketUpdate={state.marketUpdate}
          busyAction={busyAction}
          onRunLifecycle={(act) => void actions.runLifecycle(act)}
          onUpgrade={() => {
            if (state.marketUpdate) {
              void actions.handleOneClickUpgrade(state.marketUpdate.repoId, state.marketUpdate.entry);
            }
          }}
          onOpenAdvanced={() => {
            setAdvancedTab("overview");
            setAdvancedOpen(true);
          }}
        />

        {state.detail.lifecycle === "failed" && state.detail.failure_reason && (
          <div role="alert" className="rounded-xl border border-[#ff6b6b]/30 bg-[#ff6b6b]/10 px-4 py-3 text-sub text-[#ff6b6b]">
            {state.detail.failure_reason}
          </div>
        )}

        {state.uiAuthExpired &&
          effectiveTab !== "main" &&
          effectiveTab !== "page" &&
          effectiveTab !== "overview" && (
          <div role="alert" className="rounded-xl border border-amber-400/30 bg-amber-400/10 px-4 py-3 text-sub text-amber-200">
            当前浏览器的插件界面 Cookie 会话已失效 (HTTP 401)，请刷新或重新登录管理员账号。
          </div>
        )}

        {(hasMainSurface || isDirectAdvancedTab) && (
          <div className="flex flex-wrap items-center gap-2 border-b border-white/10 pb-3">
            {hasMainSurface && (
              <button
                type="button"
                onClick={() => selectTab("main")}
                className={`rounded-full px-4 py-1.5 text-sub font-medium transition ${
                  effectiveTab === "main" || effectiveTab === "page"
                    ? "bg-[var(--accent)] text-white"
                    : "bg-white/[0.05] text-[var(--text-muted)] hover:bg-white/[0.09] hover:text-[var(--text)]"
                }`}
              >
                主页
              </button>
            )}
            <button
              type="button"
              onClick={() => selectTab("config")}
              className={`rounded-full px-4 py-1.5 text-sub font-medium transition ${
                effectiveTab === "config"
                  ? "bg-[var(--accent)] text-white"
                  : "bg-white/[0.05] text-[var(--text-muted)] hover:bg-white/[0.09] hover:text-[var(--text)]"
              }`}
            >
              配置
            </button>
          </div>
        )}

        {effectiveTab === "config" ? (
          <PluginConfigHost
            pluginId={pluginId}
            reloadKey={reloadKey}
            pluginRunning={state.detail.enabled}
            credentialBound={state.detail.credential_bound}
            onSaved={() => void state.loadAll()}
          />
        ) : isDirectAdvancedTab ? (
          renderAdvancedSection(effectiveTab)
        ) : (
          <PluginMainPanel
            pluginId={pluginId}
            detail={state.detail}
            uiDesc={state.uiDesc}
            uiAuthExpired={state.uiAuthExpired}
            primarySurface={primarySurface}
            reloadKey={reloadKey}
            busyAction={busyAction}
            onGoConfig={() => selectTab("config")}
            onStart={() => void actions.runLifecycle("enable")}
            onPrepareTrust={() => void actions.handlePrepareTrust()}
          />
        )}
      </div>

      {advancedOpen && (
        <Modal open onClose={() => setAdvancedOpen(false)} label={`${state.detail.name} 高级管理`} width="lg">
          <div className="max-h-[82vh] space-y-4 overflow-y-auto p-6 scroll-thin">
            <div className="flex items-center justify-between gap-2">
              <h2 className="text-title font-bold text-[var(--text)]">{state.detail.name} · 高级管理</h2>
              <button type="button" onClick={() => setAdvancedOpen(false)} className="btn-glass px-3 py-1 text-caption">
                关闭
              </button>
            </div>
            <div className="flex flex-wrap gap-1.5 border-b border-white/10 pb-3">
              {(
                [
                  { id: "overview", label: "状态与信任" },
                  { id: "tasks", label: `定时任务 (${state.tasks.length})` },
                  { id: "permissions", label: "权限与能力" },
                  { id: "audit", label: "审计与事件" },
                ] as const
              ).map((item) => (
                <button
                  key={item.id}
                  type="button"
                  onClick={() => setAdvancedTab(item.id)}
                  className={`rounded-full px-3.5 py-1 text-caption font-medium transition ${
                    advancedTab === item.id
                      ? "bg-[var(--accent)] text-white"
                      : "bg-white/[0.06] text-[var(--text-muted)] hover:text-[var(--text)]"
                  }`}
                >
                  {item.label}
                </button>
              ))}
            </div>
            {renderAdvancedSection(advancedTab)}
          </div>
        </Modal>
      )}

      {trustPrep && (
        <TrustGrantModal
          trustPrep={trustPrep}
          reauthPassword={reauthPassword}
          trustBusy={trustBusy}
          onPasswordChange={setReauthPassword}
          onClose={() => setTrustPrep(null)}
          onConfirm={(e) => void actions.handleConfirmTrust(e)}
        />
      )}
    </div>
  );
}
