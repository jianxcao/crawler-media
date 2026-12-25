"use client";

import { useEffect, useMemo, useRef, useState } from "react";

import { CopyButton } from "@/components/copy-button";
import { useToast } from "@/components/feedback";
import { CheckIcon, SendIcon, XIcon } from "@/components/icons";
import { Modal } from "@/components/modal";
import {
  NOTIFICATION_CATEGORIES,
  type CategorySubscription,
  type ChannelFieldSpec,
  type ChannelKindDescriptor,
  type CreateNotificationChannelPayload,
  type NotificationCategory,
  type NotificationChannel,
  type TestChannelResult,
  type UpdateNotificationChannelPayload,
  buildWecomWebhookUrl,
  defaultCategorySubscription,
  stripBlankSecretFields,
  toggleNotificationCategory,
} from "@/lib/api/notifications";

import { GlassSelect } from "./glass-select";

export interface ChannelFormModalProps {
  open: boolean;
  kinds: ChannelKindDescriptor[];
  editing: NotificationChannel | null;
  onClose: () => void;
  onSubmit: (
    payload: CreateNotificationChannelPayload | UpdateNotificationChannelPayload,
    secretFieldKeys: string[],
  ) => Promise<void>;
  onTest?: (
    channelId: string,
    config: Record<string, unknown>,
    secretFieldKeys: string[],
  ) => Promise<TestChannelResult>;
}

const OPTIONAL_CLEARABLE_SECRETS = new Set([
  "custom_proxy_url",
  "callback_token",
  "encoding_aes_key",
]);

function initConfigValues(
  descriptor: ChannelKindDescriptor | undefined,
  editing: NotificationChannel | null,
): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  if (!descriptor) return out;
  for (const field of descriptor.fields) {
    const existing = editing?.config?.[field.key];
    if (field.kind === "password") {
      out[field.key] = "";
    } else if (field.kind === "bool") {
      out[field.key] = typeof existing === "boolean" ? existing : field.key === "use_default_image";
    } else if (field.kind === "select") {
      out[field.key] =
        typeof existing === "string" && existing.length > 0
          ? existing
          : (field.options[0]?.value ?? "");
    } else {
      out[field.key] = typeof existing === "string" || typeof existing === "number" ? String(existing) : "";
    }
  }
  return out;
}

export function ChannelFormModal({
  open,
  kinds,
  editing,
  onClose,
  onSubmit,
  onTest,
}: ChannelFormModalProps) {
  const toast = useToast();
  const [kind, setKind] = useState<string>(editing?.kind ?? kinds[0]?.kind ?? "notify");
  const [name, setName] = useState<string>(editing?.name ?? "");
  const [enabled, setEnabled] = useState<boolean>(editing?.enabled ?? true);
  const [interactiveEnabled, setInteractiveEnabled] = useState<boolean>(
    editing?.interactive_enabled ?? false,
  );
  const [categories, setCategories] = useState<NotificationCategory[]>(
    editing?.categories.categories ?? defaultCategorySubscription().categories,
  );
  const [pluginIdsText, setPluginIdsText] = useState<string>(
    editing?.categories.plugin_ids?.join(", ") ?? "",
  );
  const [configValues, setConfigValues] = useState<Record<string, unknown>>({});
  const [clearedSecrets, setClearedSecrets] = useState<Set<string>>(() => new Set());
  const [saving, setSaving] = useState(false);
  const [testing, setTesting] = useState(false);
  const [formError, setFormError] = useState("");
  const [testNotice, setTestNotice] = useState<{ ok: boolean; text: string } | null>(null);
  const openGenRef = useRef(0);

  const descriptor = useMemo(
    () => kinds.find((item) => item.kind === (editing ? editing.kind : kind)) ?? kinds[0],
    [kinds, editing, kind],
  );

  const secretFieldKeys = useMemo(
    () => (descriptor?.fields ?? []).filter((f) => f.secret || f.kind === "password").map((f) => f.key),
    [descriptor],
  );

  useEffect(() => {
    openGenRef.current += 1;
    if (!open) {
      setTesting(false);
      setClearedSecrets(new Set());
      return;
    }
    const nextKind = editing?.kind ?? kinds[0]?.kind ?? "notify";
    const nextDesc = kinds.find((item) => item.kind === nextKind) ?? kinds[0];
    setKind(nextKind);
    setName(editing?.name ?? "");
    setEnabled(editing?.enabled ?? true);
    setInteractiveEnabled(editing?.interactive_enabled ?? Boolean(nextDesc?.capabilities.inbound));
    setCategories(editing?.categories.categories ?? defaultCategorySubscription().categories);
    setPluginIdsText(editing?.categories.plugin_ids?.join(", ") ?? "");
    setConfigValues(initConfigValues(nextDesc, editing));
    setClearedSecrets(new Set());
    setTesting(false);
    setFormError("");
    setTestNotice(null);
    return () => {
      openGenRef.current += 1;
    };
  }, [open, editing, kinds]);

  const handleKindChange = (nextKind: string) => {
    if (editing) return;
    openGenRef.current += 1;
    const nextDesc = kinds.find((item) => item.kind === nextKind);
    setKind(nextKind);
    setInteractiveEnabled(Boolean(nextDesc?.capabilities.inbound));
    setConfigValues(initConfigValues(nextDesc, null));
    setClearedSecrets(new Set());
    setTesting(false);
    setFormError("");
    setTestNotice(null);
  };

  const activeSecretFieldKeys = (): string[] =>
    secretFieldKeys.filter((k) => !clearedSecrets.has(k));

  const buildSanitizedConfig = (): Record<string, unknown> => {
    const out = stripBlankSecretFields(configValues, activeSecretFieldKeys());
    for (const key of clearedSecrets) {
      out[key] = null;
    }
    return out;
  };

  const buildCategorySubscription = (): CategorySubscription => {
    const parsedPlugins = pluginIdsText
      .split(",")
      .map((item) => item.trim())
      .filter((item) => item.length > 0);
    return {
      categories,
      plugin_ids: categories.includes("plugin") && parsedPlugins.length > 0 ? parsedPlugins : null,
    };
  };

  const handleToggleCategory = (cat: NotificationCategory) => {
    setCategories((prev) => toggleNotificationCategory(prev, cat));
  };

  const handleSave = async () => {
    if (saving) return;
    const trimmedName = name.trim();
    if (!trimmedName) {
      setFormError("请填写渠道名称");
      return;
    }
    setSaving(true);
    setFormError("");
    try {
      const sanitizedConfig = buildSanitizedConfig();
      const effectiveSecretKeys = activeSecretFieldKeys();
      const categorySub = buildCategorySubscription();
      if (editing) {
        await onSubmit(
          {
            name: trimmedName,
            enabled,
            interactive_enabled: descriptor?.capabilities.inbound ? interactiveEnabled : false,
            categories: categorySub,
            config: sanitizedConfig,
          },
          effectiveSecretKeys,
        );
      } else {
        await onSubmit(
          {
            kind: descriptor?.kind ?? kind,
            name: trimmedName,
            enabled,
            interactive_enabled: descriptor?.capabilities.inbound ? interactiveEnabled : false,
            categories: categorySub,
            config: sanitizedConfig,
          },
          effectiveSecretKeys,
        );
      }
      onClose();
    } catch (error) {
      setFormError((error as Error).message || "保存失败");
    } finally {
      setSaving(false);
    }
  };

  const handleTest = async () => {
    if (!editing || !onTest || testing) return;
    const gen = openGenRef.current;
    setTesting(true);
    setTestNotice(null);
    try {
      const res = await onTest(editing.id, buildSanitizedConfig(), activeSecretFieldKeys());
      if (openGenRef.current !== gen) return;
      if (res.ok) {
        setTestNotice({ ok: true, text: "测试消息已成功发送" });
        toast.success("测试消息已发送");
      } else {
        setTestNotice({ ok: false, text: res.error || `发送未完成（${res.outcome}）` });
      }
    } catch (error) {
      if (openGenRef.current !== gen) return;
      setTestNotice({ ok: false, text: (error as Error).message || "测试发送失败" });
    } finally {
      if (openGenRef.current === gen) setTesting(false);
    }
  };

  const renderField = (field: ChannelFieldSpec) => {
    const value = configValues[field.key];
    const hasSavedSecret =
      Boolean(editing) && field.secret && editing?.config?.[`has_${field.key}`] === true;
    const isClearableOptionalSecret =
      hasSavedSecret && !field.required && OPTIONAL_CLEARABLE_SECRETS.has(field.key);
    const isCleared = clearedSecrets.has(field.key);
    const maskedProxy =
      field.key === "custom_proxy_url" &&
      typeof editing?.config?.custom_proxy_masked === "string"
        ? editing.config.custom_proxy_masked
        : null;

    if (field.kind === "bool") {
      return (
        <label
          key={field.key}
          className="flex cursor-pointer items-start justify-between gap-3 rounded-xl border border-white/[0.08] bg-white/[0.03] px-3.5 py-2.5"
        >
          <div>
            <span className="block text-ui font-medium text-[var(--text)]">{field.label}</span>
            {field.help && (
              <span className="mt-0.5 block text-caption text-[var(--text-faint)]">
                {field.help}
              </span>
            )}
          </div>
          <input
            type="checkbox"
            checked={Boolean(value)}
            onChange={(e) =>
              setConfigValues((prev) => ({ ...prev, [field.key]: e.target.checked }))
            }
            className="mt-1 size-4 accent-[var(--accent)]"
          />
        </label>
      );
    }

    return (
      <label key={field.key} className="block space-y-1.5">
        <span className="flex items-center justify-between text-caption font-medium text-[var(--text-muted)]">
          <span>
            {field.label}
            {field.required && !hasSavedSecret && (
              <span className="ml-1 text-[var(--danger)]">*</span>
            )}
          </span>
          {hasSavedSecret && (
            <span className="flex items-center gap-2 text-[11px]">
              <span className={isCleared ? "text-amber-300" : "text-[var(--ok)]"}>
                {isCleared ? "保存时将清除" : "已配置，留空保持不变"}
              </span>
              {isClearableOptionalSecret && (
                <button
                  type="button"
                  onClick={() => {
                    setClearedSecrets((prev) => {
                      const next = new Set(prev);
                      if (next.has(field.key)) {
                        next.delete(field.key);
                      } else {
                        next.add(field.key);
                      }
                      return next;
                    });
                    setConfigValues((prev) => ({ ...prev, [field.key]: "" }));
                  }}
                  className="text-[var(--danger)] hover:underline"
                >
                  {isCleared ? "撤销清除" : "清除已保存值"}
                </button>
              )}
            </span>
          )}
        </span>
        {field.kind === "select" ? (
          <GlassSelect
            ariaLabel={field.label}
            value={String(value ?? "")}
            options={field.options}
            onChange={(nextVal) =>
              setConfigValues((prev) => ({ ...prev, [field.key]: nextVal }))
            }
          />
        ) : (
          <input
            type={field.kind === "password" ? "password" : "text"}
            autoComplete={field.kind === "password" ? "new-password" : "off"}
            value={String(value ?? "")}
            placeholder={
              isCleared
                ? "保存时将清除已保存值（输入新值可覆盖）"
                : hasSavedSecret
                  ? maskedProxy
                    ? `当前：${maskedProxy}（留空保持不变）`
                    : "已配置，留空保持不变"
                  : (field.placeholder ?? "")
            }
            onChange={(e) => {
              const nextVal = e.target.value;
              setConfigValues((prev) => ({ ...prev, [field.key]: nextVal }));
              if (nextVal.trim() !== "" && isCleared) {
                setClearedSecrets((prev) => {
                  const next = new Set(prev);
                  next.delete(field.key);
                  return next;
                });
              }
            }}
            className="w-full rounded-xl border border-white/[0.08] bg-white/[0.04] px-3 py-2 text-ui text-[var(--text)] outline-none placeholder:text-[var(--text-faint)] focus:border-[var(--accent)]/60"
          />
        )}
        {field.help && (
          <span className="block text-[11px] text-[var(--text-faint)]">{field.help}</span>
        )}
      </label>
    );
  };

  return (
    <Modal
      open={open}
      onClose={onClose}
      label={editing ? "编辑通知渠道" : "添加通知渠道"}
      width="2xl"
    >
      <div className="flex items-center justify-between border-b border-white/[0.08] px-6 py-4">
        <div>
          <h2 className="text-body font-semibold text-[var(--text)]">
            {editing ? `编辑渠道：${editing.name}` : "添加通知渠道"}
          </h2>
          {descriptor?.description && (
            <p className="mt-0.5 text-caption text-[var(--text-muted)]">{descriptor.description}</p>
          )}
        </div>
        <button
          type="button"
          aria-label="关闭弹窗"
          onClick={onClose}
          className="rounded-lg p-1.5 text-[var(--text-muted)] transition hover:bg-white/10 hover:text-white"
        >
          <XIcon className="size-4" />
        </button>
      </div>

      <div className="min-h-0 flex-1 space-y-5 overflow-y-auto px-6 py-5">
        <div className="grid gap-4 sm:grid-cols-2">
          <label className="block space-y-1.5">
            <span className="block text-caption font-medium text-[var(--text-muted)]">
              渠道类型
            </span>
            <GlassSelect
              ariaLabel="渠道类型"
              value={descriptor?.kind ?? kind}
              disabled={Boolean(editing)}
              options={kinds.map((item) => ({ value: item.kind, label: item.display_name }))}
              onChange={handleKindChange}
            />
          </label>
          <label className="block space-y-1.5">
            <span className="block text-caption font-medium text-[var(--text-muted)]">
              渠道名称 <span className="text-[var(--danger)]">*</span>
            </span>
            <input
              type="text"
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="例如：管理员 Telegram"
              className="w-full rounded-xl border border-white/[0.08] bg-white/[0.04] px-3 py-2 text-ui text-[var(--text)] outline-none placeholder:text-[var(--text-faint)] focus:border-[var(--accent)]/60"
            />
          </label>
        </div>

        <div className="grid gap-3 sm:grid-cols-2">
          <label className="flex cursor-pointer items-center justify-between gap-3 rounded-xl border border-white/[0.08] bg-white/[0.03] px-3.5 py-2.5">
            <span className="text-ui font-medium text-[var(--text)]">启用此渠道</span>
            <input
              type="checkbox"
              checked={enabled}
              onChange={(e) => setEnabled(e.target.checked)}
              className="size-4 accent-[var(--accent)]"
            />
          </label>
          {descriptor?.capabilities.inbound && (
            <label className="flex cursor-pointer items-center justify-between gap-3 rounded-xl border border-white/[0.08] bg-white/[0.03] px-3.5 py-2.5">
              <div>
                <span className="block text-ui font-medium text-[var(--text)]">启用双向交互</span>
                <span className="block text-[11px] text-[var(--text-faint)]">
                  接收配对与查询/订阅指令
                </span>
              </div>
              <input
                type="checkbox"
                checked={interactiveEnabled}
                onChange={(e) => setInteractiveEnabled(e.target.checked)}
                className="size-4 accent-[var(--accent)]"
              />
            </label>
          )}
        </div>

        {descriptor && (
          <div className="space-y-3 border-t border-white/[0.08] pt-4">
            <h3 className="text-caption font-semibold uppercase tracking-wide text-[var(--text-faint)]">
              连接参数
            </h3>
            <div className="grid gap-3.5 sm:grid-cols-2">
              {descriptor.fields.map((field) => renderField(field))}
            </div>
            {editing && editing.kind === "wecom_app" && (
              <div className="rounded-xl border border-white/[0.08] bg-white/[0.03] px-3.5 py-2.5">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <span className="text-caption font-medium text-[var(--text-muted)]">
                    接收消息回调 URL（企业微信后台填写）
                  </span>
                  <CopyButton
                    text={buildWecomWebhookUrl(editing.id)}
                    label="复制"
                    className="rounded-lg border border-white/[0.1] bg-white/[0.05] px-2 py-1 text-[11px] text-[var(--text-muted)] hover:bg-white/[0.1] hover:text-white"
                  />
                </div>
                <p className="mt-1.5 break-all font-mono text-[11px] text-[var(--text)]">
                  {buildWecomWebhookUrl(editing.id)}
                </p>
                <p className="mt-1 text-[11px] text-[var(--text-faint)]">
                  若通过反向代理/公网域名访问，请将域名部分替换为你的公网地址；菜单点击与消息指令会自动通过此地址分发。
                </p>
              </div>
            )}
          </div>
        )}

        <div className="space-y-3 border-t border-white/[0.08] pt-4">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <h3 className="text-caption font-semibold uppercase tracking-wide text-[var(--text-faint)]">
              订阅事件类别（{categories.length}/7）
            </h3>
            <div className="flex items-center gap-2">
              <button
                type="button"
                onClick={() => setCategories(NOTIFICATION_CATEGORIES.map((c) => c.id))}
                className="text-caption text-[var(--accent)] hover:underline"
              >
                全选
              </button>
              <span className="text-[var(--text-faint)]">·</span>
              <button
                type="button"
                onClick={() => setCategories([])}
                className="text-caption text-[var(--text-muted)] hover:underline"
              >
                清空
              </button>
            </div>
          </div>
          <div className="grid grid-cols-2 gap-2 sm:grid-cols-4">
            {NOTIFICATION_CATEGORIES.map((cat) => {
              const checked = categories.includes(cat.id);
              return (
                <label
                  key={cat.id}
                  className={`flex cursor-pointer items-center gap-2 rounded-xl border px-3 py-2 text-caption transition ${
                    checked
                      ? "border-[var(--accent)]/50 bg-[var(--accent-soft)] text-[var(--text)]"
                      : "border-white/[0.08] bg-white/[0.02] text-[var(--text-muted)]"
                  }`}
                >
                  <input
                    type="checkbox"
                    data-category={cat.id}
                    checked={checked}
                    onChange={() => handleToggleCategory(cat.id)}
                    className="size-3.5 accent-[var(--accent)]"
                  />
                  <span>{cat.label}</span>
                </label>
              );
            })}
          </div>
          {categories.includes("plugin") && (
            <label className="block space-y-1">
              <span className="text-caption text-[var(--text-muted)]">
                插件白名单（可选，逗号分隔 plugin_id，留空接收全部插件通知）
              </span>
              <input
                type="text"
                value={pluginIdsText}
                onChange={(e) => setPluginIdsText(e.target.value)}
                placeholder="例如：cm.checkin, cm.boost"
                className="w-full rounded-xl border border-white/[0.08] bg-white/[0.04] px-3 py-2 text-ui text-[var(--text)] outline-none placeholder:text-[var(--text-faint)] focus:border-[var(--accent)]/60"
              />
            </label>
          )}
        </div>

        {formError && (
          <p role="alert" className="text-caption text-[var(--danger)]">
            {formError}
          </p>
        )}
        {testNotice && (
          <p
            role="status"
            className={`text-caption ${testNotice.ok ? "text-[var(--ok)]" : "text-[var(--danger)]"}`}
          >
            {testNotice.text}
          </p>
        )}
      </div>

      <div className="flex flex-wrap items-center justify-between gap-3 border-t border-white/[0.08] px-6 py-4">
        <div>
          {editing && onTest && (
            <button
              type="button"
              disabled={testing || saving}
              onClick={() => void handleTest()}
              className="btn-glass btn-glass--muted px-3.5 py-2 text-ui font-medium"
            >
              <SendIcon className="size-4" />
              <span>{testing ? "发送中…" : "测试发送（含未保存草稿）"}</span>
            </button>
          )}
        </div>
        <div className="flex items-center gap-2.5">
          <button
            type="button"
            disabled={saving}
            onClick={onClose}
            className="btn-glass btn-glass--muted px-4 py-2 text-ui font-medium"
          >
            取消
          </button>
          <button
            type="button"
            disabled={saving}
            onClick={() => void handleSave()}
            className="btn-glass px-4 py-2 text-ui font-medium"
          >
            <CheckIcon className="size-4" />
            <span>{saving ? "保存中…" : "保存"}</span>
          </button>
        </div>
      </div>
    </Modal>
  );
}
