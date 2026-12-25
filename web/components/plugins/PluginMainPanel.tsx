"use client";

import { useEffect, useState } from "react";
import { Link, useLocation } from "react-router-dom";

import { useConfirm, useToast } from "@/components/feedback";
import { PluginSurfaceHost } from "@/components/plugins/PluginSurfaceHost";
import type {
  PluginDetailView as PluginDetailData,
  UiDescriptorView,
} from "@/lib/api/plugins";
import { useTheme } from "@/lib/ui-prefs";

interface ShellActionItem {
  id: string;
  label: string;
  onSelect: () => void;
}

export function PluginMainPanel({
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
  const location = useLocation();
  const [shellActions, setShellActions] = useState<ShellActionItem[]>([]);
  const [shellTabs, setShellTabs] = useState<readonly ShellActionItem[]>([]);
  const [activeShellTabId, setActiveShellTabId] = useState<string | null>(null);
  const surfaceKey = primarySurface?.id ?? "";

  useEffect(() => {
    setShellActions([]);
    setShellTabs([]);
    setActiveShellTabId(null);
  }, [pluginId, surfaceKey]);

  const loginHref = `/login?next=${encodeURIComponent(location.pathname + location.search)}`;

  if (uiAuthExpired) {
    return (
      <div
        role="alert"
        className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-amber-400/30 bg-amber-400/10 p-5 text-sub text-amber-200"
      >
        <span>
          当前浏览器的插件界面 Cookie 会话已失效 (HTTP 401)，请刷新或重新登录管理员账号后再试。
        </span>
        <Link
          to={loginHref}
          className="btn-accent inline-flex shrink-0 rounded-full px-3.5 py-1.5 text-caption font-semibold"
        >
          重新登录
        </Link>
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
    <div className="space-y-4">
      {(shellTabs.length > 0 || shellActions.length > 0) && (
        <div className="flex flex-wrap items-center justify-between gap-3 border-b border-white/10 pb-3">
          {shellTabs.length > 0 ? (
            <div className="flex flex-wrap gap-2" role="tablist">
              {shellTabs.map((tabItem) => {
                const selected = (activeShellTabId ?? shellTabs[0]?.id) === tabItem.id;
                return (
                  <button
                    key={tabItem.id}
                    type="button"
                    role="tab"
                    aria-selected={selected}
                    onClick={() => {
                      setActiveShellTabId(tabItem.id);
                      tabItem.onSelect();
                    }}
                    className={`rounded-full px-3.5 py-1.5 text-sub font-medium transition ${
                      selected
                        ? "bg-[var(--accent)] text-[var(--accent-ink)]"
                        : "bg-white/[0.05] text-[var(--text-muted)] hover:bg-white/[0.09] hover:text-[var(--text)]"
                    }`}
                  >
                    {tabItem.label}
                  </button>
                );
              })}
            </div>
          ) : (
            <div />
          )}
          {shellActions.length > 0 && (
            <div className="flex flex-wrap items-center gap-2">
              {shellActions.map((act) => (
                <button
                  key={act.id}
                  type="button"
                  onClick={() => act.onSelect()}
                  className="btn-glass px-3.5 py-1.5 text-sub font-medium"
                >
                  {act.label}
                </button>
              ))}
            </div>
          )}
        </div>
      )}
      <PluginSurfaceHost
        pluginId={pluginId}
        surfaceId={primarySurface.id}
        expectedKind={primarySurface.kind}
        reloadKey={reloadKey}
        onRegisterActions={setShellActions}
        onRegisterTabs={setShellTabs}
        deps={{
          theme: theme.id,
          notifyToast: (msg) => (msg.level === "error" ? toast.error(msg.message) : toast.info(msg.message)),
          openConfirm: (c) => confirm({ title: c.title, description: c.message, confirmLabel: c.confirmLabel }),
        }}
      />
    </div>
  );
}
