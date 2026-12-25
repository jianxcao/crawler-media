"use client";

import { useCallback, useEffect, useRef, useState } from "react";

import { CopyButton } from "@/components/copy-button";
import { useConfirm, useToast } from "@/components/feedback";
import {
  BellIcon,
  ChatIcon,
  PencilIcon,
  PlusIcon,
  SendIcon,
  TrashIcon,
} from "@/components/icons";
import {
  CATEGORY_LABEL_MAP,
  type ChannelKindDescriptor,
  type CreateNotificationChannelPayload,
  type DefaultNotificationImageMode,
  type DeliveryLogFilter,
  type NotificationChannel,
  type NotificationChannelStatus,
  type NotificationDeliveryLog,
  type NotificationSettings,
  type UpdateNotificationChannelPayload,
  buildWecomWebhookUrl,
  createNotificationChannel,
  deleteDefaultNotificationImage,
  deleteNotificationChannel,
  getNotificationChannelKinds,
  getNotificationSettings,
  listNotificationChannels,
  listNotificationDeliveries,
  testNotificationChannel,
  updateNotificationChannel,
  updateNotificationSettings,
  uploadDefaultNotificationImage,
} from "@/lib/api/notifications";

import { ChannelFormModal } from "./channel-form-modal";
import { DefaultImageCard } from "./default-image-card";
import { DeliveryLogsPanel } from "./delivery-logs-panel";
import { PairingCodeModal } from "./pairing-code-modal";
import { QrBindingModal } from "./qr-binding-modal";

const STATUS_BADGE: Record<NotificationChannelStatus, { label: string; cls: string }> = {
  active: { label: "正常", cls: "border-emerald-400/25 bg-emerald-500/15 text-emerald-300" },
  stale: { label: "待重连", cls: "border-amber-400/25 bg-amber-500/15 text-amber-300" },
  error: { label: "异常", cls: "border-rose-400/25 bg-rose-500/15 text-rose-300" },
};

export function NotificationsSection() {
  const toast = useToast();
  const confirm = useConfirm();

  const [settings, setSettings] = useState<NotificationSettings | null>(null);
  const [settingsBusy, setSettingsBusy] = useState(false);
  const [kinds, setKinds] = useState<ChannelKindDescriptor[]>([]);
  const [channels, setChannels] = useState<NotificationChannel[]>([]);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState("");
  const [testingId, setTestingId] = useState<string | null>(null);

  const [formOpen, setFormOpen] = useState(false);
  const [editingChannel, setEditingChannel] = useState<NotificationChannel | null>(null);
  const [qrOpen, setQrOpen] = useState(false);
  const [pairingChannel, setPairingChannel] = useState<NotificationChannel | null>(null);

  const [logs, setLogs] = useState<NotificationDeliveryLog[]>([]);
  const [logsLoading, setLogsLoading] = useState(false);
  const [logFilter, setLogFilter] = useState<DeliveryLogFilter>({ limit: 50 });
  const logsReqSeqRef = useRef(0);
  const togglingIdsRef = useRef<Set<string>>(new Set());

  const loadAll = useCallback(async () => {
    setLoadError("");
    try {
      const [nextSettings, catalog, nextChannels] = await Promise.all([
        getNotificationSettings(),
        getNotificationChannelKinds(),
        listNotificationChannels(),
      ]);
      setSettings(nextSettings);
      setKinds(catalog.kinds);
      setChannels(nextChannels);
    } catch (err) {
      setLoadError((err as Error).message || "加载通知配置失败");
    } finally {
      setLoading(false);
    }
  }, []);

  const loadLogs = useCallback(async (filter: DeliveryLogFilter) => {
    const seq = logsReqSeqRef.current + 1;
    logsReqSeqRef.current = seq;
    setLogsLoading(true);
    try {
      const rows = await listNotificationDeliveries(filter);
      if (logsReqSeqRef.current !== seq) return;
      setLogs(rows);
    } catch (err) {
      if (logsReqSeqRef.current !== seq) return;
      toast.error((err as Error).message || "加载投递记录失败");
    } finally {
      if (logsReqSeqRef.current === seq) {
        setLogsLoading(false);
      }
    }
  }, [toast]);

  useEffect(() => {
    void loadAll();
  }, [loadAll]);

  useEffect(() => {
    void loadLogs(logFilter);
  }, [loadLogs, logFilter]);

  const handleSaveSettings = async (body: {
    default_image_mode: DefaultNotificationImageMode;
    default_image_url?: string | null;
  }) => {
    setSettingsBusy(true);
    try {
      const next = await updateNotificationSettings(body);
      setSettings(next);
      toast.success("默认通知封面已更新");
    } catch (err) {
      toast.error((err as Error).message || "保存默认封面失败");
    } finally {
      setSettingsBusy(false);
    }
  };

  const handleUploadImage = async (file: File) => {
    setSettingsBusy(true);
    try {
      const next = await uploadDefaultNotificationImage(file);
      setSettings(next);
      toast.success("默认通知封面已上传");
    } finally {
      setSettingsBusy(false);
    }
  };

  const handleDeleteImage = async () => {
    setSettingsBusy(true);
    try {
      const next = await deleteDefaultNotificationImage();
      setSettings(next);
      toast.success("已移除自定义封面");
    } catch (err) {
      toast.error((err as Error).message || "移除封面失败");
      throw err;
    } finally {
      setSettingsBusy(false);
    }
  };

  const handleFormSubmit = async (
    payload: CreateNotificationChannelPayload | UpdateNotificationChannelPayload,
    secretFieldKeys: string[],
  ) => {
    const effectiveSecretKeys = secretFieldKeys.filter((key) => payload.config?.[key] !== null);
    if (editingChannel) {
      await updateNotificationChannel(
        editingChannel.id,
        payload as UpdateNotificationChannelPayload,
        effectiveSecretKeys,
      );
      toast.success("通知渠道已更新");
    } else {
      await createNotificationChannel(
        payload as CreateNotificationChannelPayload,
        effectiveSecretKeys,
      );
      toast.success("通知渠道已添加");
    }
    await loadAll();
  };

  const handleToggleEnabled = async (channel: NotificationChannel) => {
    if (togglingIdsRef.current.has(channel.id)) return;
    togglingIdsRef.current.add(channel.id);
    try {
      const updated = await updateNotificationChannel(channel.id, { enabled: !channel.enabled });
      setChannels((prev) => prev.map((c) => (c.id === channel.id ? updated : c)));
      toast.success(updated.enabled ? "已启用渠道" : "已停用渠道");
    } catch (err) {
      toast.error((err as Error).message || "更新状态失败");
    } finally {
      togglingIdsRef.current.delete(channel.id);
    }
  };

  const handleQuickTest = async (channel: NotificationChannel) => {
    if (testingId) return;
    setTestingId(channel.id);
    try {
      const res = await testNotificationChannel(channel.id);
      if (res.ok) {
        toast.success(`「${channel.name}」测试消息已发送`);
      } else {
        toast.error(res.error || `发送失败（${res.outcome}）`);
      }
      void loadLogs(logFilter);
    } catch (err) {
      toast.error((err as Error).message || "测试发送失败");
    } finally {
      setTestingId(null);
    }
  };

  const handleDeleteChannel = async (channel: NotificationChannel) => {
    const ok = await confirm({
      title: `删除通知渠道「${channel.name}」？`,
      description: "将同时移除该渠道下的所有账号绑定与历史投递记录，无法恢复。",
      confirmLabel: "删除",
      tone: "danger",
    });
    if (!ok) return;
    try {
      await deleteNotificationChannel(channel.id);
      setChannels((prev) => prev.filter((c) => c.id !== channel.id));
      if (logFilter.channel_id === channel.id) {
        setLogFilter((prev) => {
          const next = { ...prev };
          delete next.channel_id;
          return next;
        });
      } else {
        void loadLogs(logFilter);
      }
      toast.success("已删除通知渠道");
    } catch (err) {
      toast.error((err as Error).message || "删除失败");
    }
  };

  const kindMeta = (kindId: string) => kinds.find((k) => k.kind === kindId);

  return (
    <div className="space-y-8">
      <DefaultImageCard
        settings={settings}
        busy={settingsBusy}
        onSave={handleSaveSettings}
        onUpload={handleUploadImage}
        onDeleteUpload={handleDeleteImage}
      />

      <section className="space-y-4">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div>
            <h3 className="text-sub font-semibold text-[var(--text)]">
              已配置渠道（{channels.length}）
            </h3>
            <p className="mt-0.5 text-caption text-[var(--text-faint)]">
              支持 Notify、Telegram、企业微信自建应用、企业微信智能机器人与个人微信 iLink 扫码
            </p>
          </div>
          <div className="flex flex-wrap items-center gap-2.5">
            <button
              type="button"
              onClick={() => setQrOpen(true)}
              className="btn-glass btn-glass--muted px-3.5 py-2 text-ui font-medium"
            >
              <ChatIcon className="size-4" />
              <span>扫码绑定个人微信</span>
            </button>
            <button
              type="button"
              onClick={() => {
                setEditingChannel(null);
                setFormOpen(true);
              }}
              className="btn-glass px-3.5 py-2 text-ui font-medium"
            >
              <PlusIcon className="size-4" />
              <span>添加通知渠道</span>
            </button>
          </div>
        </div>

        {loadError && (
          <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-rose-400/25 bg-rose-500/10 px-4 py-3 text-caption text-rose-200">
            <span>{loadError}</span>
            <button
              type="button"
              onClick={() => void loadAll()}
              className="rounded-lg border border-white/15 px-3 py-1 text-caption hover:bg-white/10"
            >
              重试
            </button>
          </div>
        )}

        {loading ? (
          <div className="css-glass !rounded-2xl p-8 text-center text-caption text-[var(--text-faint)]">
            正在加载通知渠道…
          </div>
        ) : channels.length === 0 ? (
          <div className="css-glass flex flex-col items-center justify-center gap-3 !rounded-2xl px-6 py-12 text-center">
            <BellIcon className="size-8 text-[var(--text-faint)]" />
            <p className="text-ui text-[var(--text-muted)]">尚未配置任何通知渠道</p>
            <p className="max-w-md text-caption text-[var(--text-faint)]">
              添加一个 Telegram / 企业微信 / Notify 渠道，或直接点击右上角「扫码绑定个人微信」。
            </p>
          </div>
        ) : (
          <div className="grid gap-4 xl:grid-cols-2">
            {channels.map((channel) => {
              const meta = kindMeta(channel.kind);
              const badge = STATUS_BADGE[channel.status];
              const canPair = Boolean(meta && meta.capabilities.binding_mode !== "form");
              return (
                <article
                  key={channel.id}
                  className="css-glass flex flex-col justify-between gap-4 !rounded-2xl p-5"
                >
                  <div className="space-y-3">
                    <div className="flex items-start justify-between gap-3">
                      <div className="min-w-0">
                        <div className="flex flex-wrap items-center gap-2">
                          <h4 className="truncate text-body font-semibold text-[var(--text)]">
                            {channel.name}
                          </h4>
                          <span className="rounded-md border border-white/[0.1] bg-white/[0.05] px-2 py-0.5 text-[11px] text-[var(--text-muted)]">
                            {meta?.display_name ?? channel.kind}
                          </span>
                          <span className={`rounded-full border px-2 py-0.5 text-[11px] font-medium ${badge.cls}`}>
                            {badge.label}
                          </span>
                        </div>
                        <p className="mt-1 text-caption text-[var(--text-faint)]">
                          已绑定 {channel.binding_count} 个账号
                          {channel.interactive_enabled ? " · 双向交互已开启" : ""}
                        </p>
                      </div>
                      <label className="flex shrink-0 cursor-pointer items-center gap-2 text-caption text-[var(--text-muted)]">
                        <span>{channel.enabled ? "已启用" : "已停用"}</span>
                        <input
                          type="checkbox"
                          checked={channel.enabled}
                          onChange={() => void handleToggleEnabled(channel)}
                          className="size-4 accent-[var(--accent)]"
                        />
                      </label>
                    </div>

                    <div className="flex flex-wrap gap-1.5">
                      {channel.categories.categories.map((cat) => (
                        <span
                          key={cat}
                          className="rounded-md border border-white/[0.08] bg-white/[0.04] px-2 py-0.5 text-[11px] text-[var(--text-muted)]"
                        >
                          {CATEGORY_LABEL_MAP[cat] ?? cat}
                        </span>
                      ))}
                      {channel.categories.categories.length === 0 && (
                        <span className="text-caption text-[var(--text-faint)]">未订阅任何类别</span>
                      )}
                    </div>

                    {channel.kind === "wecom_app" && channel.interactive_enabled && (
                      <div className="flex items-center justify-between gap-2 rounded-lg border border-white/[0.07] bg-white/[0.03] px-2.5 py-1.5">
                        <span className="min-w-0 truncate font-mono text-[11px] text-[var(--text-muted)]">
                          回调 URL：{buildWecomWebhookUrl(channel.id)}
                        </span>
                        <CopyButton
                          text={buildWecomWebhookUrl(channel.id)}
                          label="复制"
                          className="shrink-0 rounded-md border border-white/[0.08] bg-white/[0.04] px-2 py-0.5 text-[11px] text-[var(--text-muted)] hover:bg-white/[0.1] hover:text-white"
                        />
                      </div>
                    )}

                    {channel.last_error && (
                      <p className="rounded-lg border border-rose-400/20 bg-rose-500/10 px-3 py-1.5 text-[11px] text-rose-200">
                        {channel.last_error}
                      </p>
                    )}
                  </div>

                  <div className="flex flex-wrap items-center justify-end gap-2 border-t border-white/[0.07] pt-3">
                    <button
                      type="button"
                      disabled={testingId === channel.id}
                      onClick={() => void handleQuickTest(channel)}
                      className="btn-glass btn-glass--muted px-3 py-1.5 text-caption font-medium"
                    >
                      <SendIcon className="size-3.5" />
                      <span>{testingId === channel.id ? "发送中…" : "测试"}</span>
                    </button>
                    {canPair && (
                      <button
                        type="button"
                        onClick={() => setPairingChannel(channel)}
                        className="btn-glass btn-glass--muted px-3 py-1.5 text-caption font-medium"
                      >
                        <ChatIcon className="size-3.5" />
                        <span>配对 / 绑定</span>
                      </button>
                    )}
                    <button
                      type="button"
                      onClick={() => {
                        setEditingChannel(channel);
                        setFormOpen(true);
                      }}
                      className="btn-glass btn-glass--muted px-3 py-1.5 text-caption font-medium"
                    >
                      <PencilIcon className="size-3.5" />
                      <span>编辑</span>
                    </button>
                    <button
                      type="button"
                      onClick={() => void handleDeleteChannel(channel)}
                      className="btn-glass btn-glass--danger px-3 py-1.5 text-caption font-medium"
                    >
                      <TrashIcon className="size-3.5" />
                      <span>删除</span>
                    </button>
                  </div>
                </article>
              );
            })}
          </div>
        )}
      </section>

      <DeliveryLogsPanel
        logs={logs}
        channels={channels}
        filter={logFilter}
        loading={logsLoading}
        onFilterChange={setLogFilter}
        onRefresh={() => void loadLogs(logFilter)}
      />

      <ChannelFormModal
        open={formOpen}
        kinds={kinds}
        editing={editingChannel}
        onClose={() => {
          setFormOpen(false);
          setEditingChannel(null);
        }}
        onSubmit={handleFormSubmit}
        onTest={async (channelId, config, secretKeys) => {
          const effectiveSecretKeys = secretKeys.filter((key) => config[key] !== null);
          const res = await testNotificationChannel(channelId, { config }, effectiveSecretKeys);
          void loadLogs(logFilter);
          return res;
        }}
      />

      <QrBindingModal
        open={qrOpen}
        onClose={() => setQrOpen(false)}
        onBound={() => void loadAll()}
      />

      <PairingCodeModal
        open={Boolean(pairingChannel)}
        channel={pairingChannel}
        supportsPairing={Boolean(
          pairingChannel &&
            kindMeta(pairingChannel.kind)?.capabilities.binding_mode === "form_with_pairing",
        )}
        onClose={() => setPairingChannel(null)}
        onChanged={() => void loadAll()}
      />
    </div>
  );
}
