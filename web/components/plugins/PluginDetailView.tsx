"use client";

import { useCallback, useEffect, useRef, useState } from "react";
import { Link, useLocation, useSearchParams } from "react-router-dom";

import { Modal } from "@/components/modal";
import { PluginConfigHost } from "@/components/plugins/PluginConfigHost";
import {
  PluginAuditTab,
  PluginOverviewSection,
  PluginPermissionsTab,
  PluginTasksTab,
  TrustGrantModal,
} from "@/components/plugins/PluginDetailTabs";
import { PluginMainPanel } from "@/components/plugins/PluginMainPanel";
import { PluginProcessBanner, PluginProcessPanel } from "@/components/plugins/PluginProcessPanel";
import { useRepositoryReview } from "@/components/plugins/useRepositoryReview";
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
  type PluginDetailView as PluginDetailData,
  type PluginEventDeliveryView,
  type PluginMarketUpdateInfo,
  type PluginPermissionsView,
  type PluginTaskView,
  type UiDescriptorView,
  type UiTrustPreparationView,
} from "@/lib/api/plugins";
import { readLiveTasks } from "@/lib/api/plugin-workflows";
import { HttpError } from "@/lib/http";
import { evictPluginFederationCache } from "@/lib/plugins/federation-loader";
import { useOptionalSession } from "@/lib/session";

type DetailTab = "main" | "config" | "overview" | "page" | "permissions" | "tasks" | "audit";
type AdvancedTab = "overview" | "permissions" | "tasks" | "audit";

const STATUS_LABEL: Record<string, { text: string; cls: string }> = {
  enabled: { text: "运行中", cls: "border-emerald-400/30 bg-emerald-400/15 text-emerald-300" },
  disabled: { text: "已停用", cls: "border-white/15 bg-white/[0.06] text-[var(--text-muted)]" },
  "installed-disabled": { text: "已停用", cls: "border-white/15 bg-white/[0.06] text-[var(--text-muted)]" },
  failed: { text: "异常", cls: "border-[var(--danger)]/30 bg-[var(--danger)]/15 text-[var(--danger)]" },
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
          {detail.runtime === "process" && (
            <span className="rounded-full border border-sky-400/30 bg-sky-400/15 px-2.5 py-0.5 text-micro font-medium text-sky-200">
              独立进程
            </span>
          )}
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
            className="btn-glass btn-glass--danger px-3.5 py-1.5 text-sub font-medium disabled:opacity-50"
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

function taskSnapshotKey(tasks: PluginTaskView[]): string {
  return JSON.stringify(
    [...tasks]
      .sort((a, b) => a.id.localeCompare(b.id))
      .map((t) => [t.id, t.binding_id, t.definition_revision]),
  );
}

function usePluginDetailLoader(pluginId: string) {
  const sessionCtx = useOptionalSession();
  const sessionUserId = sessionCtx?.session.id ?? null;
  const [detail, setDetail] = useState<PluginDetailData | null>(null);
  const [detailReloadKey, setDetailReloadKey] = useState("");
  const [uiDesc, setUiDesc] = useState<UiDescriptorView | null>(null);
  const [uiAuthExpired, setUiAuthExpired] = useState(false);
  const [perms, setPerms] = useState<PluginPermissionsView | null>(null);
  const [tasks, setTasks] = useState<PluginTaskView[]>([]);
  const [tasksVersionKey, setTasksVersionKey] = useState("");
  const [taskError, setTaskError] = useState<string | null>(null);
  const [tasksLoading, setTasksLoading] = useState(true);
  const [audit, setAudit] = useState<AuditEventView[]>([]);
  const [events, setEvents] = useState<PluginEventDeliveryView[]>([]);
  const [marketUpdate, setMarketUpdate] = useState<PluginMarketUpdateInfo | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  const reqSeqRef = useRef(0);
  const loadedPluginRef = useRef<string | null>(null);
  const tasksRequest = useRef<AbortController | null>(null);

  const loadTasks = useCallback(async () => {
    tasksRequest.current?.abort();
    const request = new AbortController();
    tasksRequest.current = request;
    setTasksLoading(true);
    setTaskError(null);
    try {
      const all = await readLiveTasks(pluginId, request.signal);
      if (!request.signal.aborted) {
        const nextTasks = [...all.values()];
        setTasks(nextTasks);
        setTasksVersionKey(taskSnapshotKey(nextTasks));
      }
    } catch (err) {
      if (!request.signal.aborted) {
        setTasks([]);
        setTaskError(err instanceof Error ? err.message : "读取插件任务失败");
      }
    } finally {
      if (!request.signal.aborted) setTasksLoading(false);
    }
  }, [pluginId]);

  const loadAll = useCallback(async () => {
    const taskLoad = loadTasks();
    const seq = ++reqSeqRef.current;
    if (loadedPluginRef.current !== pluginId) {
      setLoading(true);
    }
    setError(null);
    let saw401 = false;
    try {
      const [det, ui, perm, auditPage, evItems] = await Promise.all([
        getPluginDetail(pluginId),
        fetchPluginUiDescriptor(pluginId).catch((err: unknown) => {
          if (isUnauthorizedError(err)) saw401 = true;
          return null;
        }),
        getPluginPermissions(pluginId).catch(() => null),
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
      setDetailReloadKey(
        `${det.revision}:${det.lifecycle}:${det.enabled ? 1 : 0}:${det.active_operation_id ?? ""}`,
      );
      setUiDesc(effectiveUi);
      setUiAuthExpired(saw401);
      setPerms(perm);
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
    await taskLoad;
  }, [loadTasks, pluginId, sessionUserId]);

  useEffect(() => {
    void loadAll();
    return () => {
      reqSeqRef.current += 1;
      tasksRequest.current?.abort();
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

  const applyDetail = useCallback(
    (nextDetail: PluginDetailData) => {
      if (loadedPluginRef.current === pluginId && nextDetail.id === pluginId) {
        setDetail(nextDetail);
      }
    },
    [pluginId],
  );

  return {
    detail, detailReloadKey, applyDetail, uiDesc, uiAuthExpired, perms, tasks, tasksVersionKey, taskError, tasksLoading, loadTasks,
    audit, events, marketUpdate, loading, error, loadAll,
  };
}

interface PluginDetailProps { pluginId: string; preferredSurfaceId?: string }

export function PluginDetailView(props: PluginDetailProps) {
  return <PluginDetailPane key={props.pluginId} {...props} />;
}

function PluginDetailPane({ pluginId, preferredSurfaceId }: PluginDetailProps) {
  const location = useLocation();
  const [searchParams, setSearchParams] = useSearchParams();
  const explicitTab = searchParams.get("tab") as DetailTab | null;
  const state = usePluginDetailLoader(pluginId);
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [trustPrep, setTrustPrep] = useState<UiTrustPreparationView | null>(null);
  const [reauthPassword, setReauthPassword] = useState("");
  const [trustBusy, setTrustBusy] = useState(false);
  const review = useRepositoryReview(state.loadAll, pluginId);
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [advancedTab, setAdvancedTab] = useState<AdvancedTab>("overview");
  const actions = usePluginDetailActions({
    pluginId, detail: state.detail, uiDesc: state.uiDesc, perms: state.perms,
    trustPrep, reauthPassword, setBusyAction, setTrustPrep, setReauthPassword,
    setTrustBusy,
    loadAll: state.loadAll,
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
        <div role="alert" className="rounded-xl border border-[var(--danger)]/30 bg-[var(--danger)]/10 p-4 text-sub text-[var(--danger)]">
          {state.error ?? "插件不存在"}
        </div>
      </div>
    );
  }

  const requestedSurfaceId = preferredSurfaceId ?? searchParams.get("view") ?? undefined;
  const primarySurface = pickPrimarySurface(state.uiDesc, requestedSurfaceId);
  const hasMainSurface = primarySurface !== null;
  const effectiveTab: DetailTab = explicitTab ?? (state.detail.enabled && hasMainSurface ? "main" : "config");
  const isDirectAdvancedTab = effectiveTab === "overview" || effectiveTab === "permissions" || effectiveTab === "tasks" || effectiveTab === "audit";
  const trustRevision = state.uiDesc?.trust?.revision ?? 0;
  const reloadKey = `${state.detail.revision}:${state.detail.lifecycle}:${state.detail.enabled ? 1 : 0}:${state.detail.active_operation_id ?? ""}:${trustRevision}`;
  const configReloadKey = `${state.detailReloadKey}:${trustRevision}:${state.tasksVersionKey}`;
  const pluginEditable = isPluginConfigEditable(state.detail);

  function renderAdvancedSection(section: AdvancedTab) {
    if (!state.detail) return null;
    if (section === "overview") {
      return (
        <div className="space-y-4">
          <PluginOverviewSection
            pluginId={pluginId} detail={state.detail} uiDesc={state.uiDesc} uiAuthExpired={state.uiAuthExpired}
            busyAction={busyAction} onPrepareTrust={() => void actions.handlePrepareTrust()} onRevokeTrust={() => void actions.handleRevokeTrust()}
          />
          {state.detail.runtime === "process" && (
            <PluginProcessPanel
              pluginId={pluginId}
              pluginEnabled={state.detail.enabled}
              refreshKey={reloadKey}
              writableDirSlots={state.detail.writable_dir_slots}
              onChanged={() => void state.loadAll()}
            />
          )}
        </div>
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
      if (state.taskError) return (
        <div role="alert" className="space-y-2 rounded-xl border border-[var(--danger)]/30 p-4 text-caption">
          <p>读取插件任务失败：{state.taskError}</p>
          <button type="button" onClick={() => void state.loadTasks()} className="btn-glass px-3 py-1.5">重试读取任务</button>
        </div>
      );
      if (state.tasksLoading) return <p role="status" className="text-caption">正在读取插件任务…</p>;
      return (
        <PluginTasksTab
          pluginId={pluginId} tasks={state.tasks}
          busyAction={busyAction} onToggleTask={(task) => void actions.handleToggleTask(task)}
          onRunTask={actions.handleRunTask}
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
          busyAction={review.busyPluginId ? "upgrade" : busyAction}
          onRunLifecycle={(act) => void actions.runLifecycle(act)}
          onUpgrade={() => {
            if (state.marketUpdate?.entry.id === pluginId) {
              void review.prepare({ ...state.marketUpdate, mode: "upgrade" });
            }
          }}
          onOpenAdvanced={() => {
            setAdvancedTab("overview");
            setAdvancedOpen(true);
          }}
        />

        {state.detail.lifecycle === "failed" && state.detail.failure_reason && (
          <div role="alert" className="rounded-xl border border-[var(--danger)]/30 bg-[var(--danger)]/10 px-4 py-3 text-sub text-[var(--danger)]">
            {state.detail.failure_reason}
          </div>
        )}

        {state.uiAuthExpired &&
          effectiveTab !== "main" &&
          effectiveTab !== "page" &&
          effectiveTab !== "overview" && (
          <div
            role="alert"
            className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-amber-400/30 bg-amber-400/10 px-4 py-3 text-sub text-amber-200"
          >
            <span>当前浏览器的插件界面 Cookie 会话已失效 (HTTP 401)，请刷新或重新登录管理员账号。</span>
            <Link
              to={`/login?next=${encodeURIComponent(location.pathname + location.search)}`}
              className="btn-accent inline-flex shrink-0 rounded-full px-3.5 py-1 text-caption font-semibold"
            >
              重新登录
            </Link>
          </div>
        )}

        {state.detail.runtime === "process" && (
          <PluginProcessBanner
            pluginId={pluginId}
            pluginEnabled={state.detail.enabled}
            refreshKey={reloadKey}
            onChanged={() => void state.loadAll()}
            onOpenAdvanced={() => {
              setAdvancedTab("overview");
              setAdvancedOpen(true);
            }}
          />
        )}

        {(hasMainSurface || isDirectAdvancedTab) && (
          <div className="flex flex-wrap items-center gap-2 border-b border-white/10 pb-3">
            {hasMainSurface && (
              <button
                type="button"
                onClick={() => selectTab("main")}
                className={`rounded-full px-4 py-1.5 text-sub font-medium transition ${
                  effectiveTab === "main" || effectiveTab === "page"
                    ? "bg-[var(--accent)] text-[var(--accent-ink)]"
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
                  ? "bg-[var(--accent)] text-[var(--accent-ink)]"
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
            reloadKey={configReloadKey}
            pluginRunning={state.detail.enabled}
            credentialBound={state.detail.credential_bound}
            onDetailSnapshot={state.applyDetail}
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
        <Modal open onClose={() => setAdvancedOpen(false)} label={`${state.detail.name} 高级管理`} width="4xl">
          <div className="max-h-[86vh] space-y-4 overflow-y-auto p-6 scroll-thin">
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
                      ? "bg-[var(--accent)] text-[var(--accent-ink)]"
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

      {review.dialog}
    </div>
  );
}
