import { publicEnv } from "@/lib/env";
import { request } from "@/lib/http";

export function buildWecomWebhookUrl(channelId: string): string {
  const path = `${publicEnv.apiBaseUrl}/notifications/webhooks/wecom/${channelId}`;
  if (typeof window !== "undefined" && window.location?.origin) {
    return `${window.location.origin}${path}`;
  }
  return path;
}

interface ApiEnvelope<T> {
  ok: boolean;
  data: T;
}

async function unwrap<T>(promise: Promise<ApiEnvelope<T>>): Promise<T> {
  return (await promise).data;
}

// ---------------------------------------------------------------------------
// DTOs (mirrors crates/domain/src/notification.rs & crates/api/src/http/notifications*.rs)
// ---------------------------------------------------------------------------

export type NotificationCategory =
  | "subscribe"
  | "download"
  | "transfer"
  | "library"
  | "site"
  | "plugin"
  | "other";

export interface NotificationCategoryDescriptor {
  id: NotificationCategory;
  label: string;
  default_enabled: boolean;
}

export const NOTIFICATION_CATEGORIES: NotificationCategoryDescriptor[] = [
  { id: "subscribe", label: "订阅", default_enabled: true },
  { id: "download", label: "下载", default_enabled: true },
  { id: "transfer", label: "转移与入库", default_enabled: true },
  { id: "library", label: "媒体库与删除", default_enabled: false },
  { id: "site", label: "站点与维护", default_enabled: true },
  { id: "plugin", label: "插件", default_enabled: true },
  { id: "other", label: "其他", default_enabled: true },
];

export const CATEGORY_LABEL_MAP: Record<NotificationCategory, string> = {
  subscribe: "订阅",
  download: "下载",
  transfer: "转移与入库",
  library: "媒体库与删除",
  site: "站点与维护",
  plugin: "插件",
  other: "其他",
};

export interface CategorySubscription {
  categories: NotificationCategory[];
  plugin_ids: string[] | null;
}

export function defaultCategorySubscription(): CategorySubscription {
  return {
    categories: NOTIFICATION_CATEGORIES.filter((c) => c.default_enabled).map((c) => c.id),
    plugin_ids: null,
  };
}

export function toggleNotificationCategory(
  current: NotificationCategory[],
  category: NotificationCategory,
): NotificationCategory[] {
  if (current.includes(category)) {
    return current.filter((item) => item !== category);
  }
  const next = new Set([...current, category]);
  return NOTIFICATION_CATEGORIES.map((c) => c.id).filter((id) => next.has(id));
}

export type DefaultNotificationImageMode = "builtin" | "upload" | "url" | "none";

export interface NotificationSettings {
  default_image_mode: DefaultNotificationImageMode;
  default_image_url: string | null;
  has_uploaded_image: boolean;
}

export type ChannelBindingMode = "form" | "form_with_pairing" | "qr_flow";
export type ChannelFieldKind = "text" | "password" | "select" | "bool";

export interface ChannelFieldOption {
  value: string;
  label: string;
}

export interface ChannelFieldSpec {
  key: string;
  label: string;
  secret: boolean;
  required: boolean;
  placeholder: string | null;
  help: string | null;
  kind: ChannelFieldKind;
  options: ChannelFieldOption[];
}

export interface ChannelCapabilities {
  outbound: boolean;
  inbound: boolean;
  photo: boolean;
  interactive_buttons: boolean;
  binding_mode: ChannelBindingMode;
}

export interface ChannelKindDescriptor {
  kind: string;
  display_name: string;
  description: string;
  capabilities: ChannelCapabilities;
  fields: ChannelFieldSpec[];
}

export interface ChannelKindCatalog {
  kinds: ChannelKindDescriptor[];
  categories: NotificationCategoryDescriptor[];
}

export type NotificationChannelStatus = "active" | "stale" | "error";
export type NotificationDeliveryStatus = "delivered" | "failed" | "unknown" | "dropped";
export type NotificationOwnerScope = "global" | "user";

export interface NotificationChannel {
  id: string;
  kind: string;
  name: string;
  enabled: boolean;
  interactive_enabled: boolean;
  categories: CategorySubscription;
  config: Record<string, unknown>;
  owner_scope: NotificationOwnerScope;
  status: NotificationChannelStatus;
  last_error: string | null;
  revision: number;
  binding_count: number;
  created_at: number;
  updated_at: number;
}

export interface CreateNotificationChannelPayload {
  kind: string;
  name: string;
  enabled: boolean;
  interactive_enabled: boolean;
  categories: CategorySubscription;
  config: Record<string, unknown>;
}

export interface UpdateNotificationChannelPayload {
  name?: string;
  enabled?: boolean;
  interactive_enabled?: boolean;
  categories?: CategorySubscription;
  config?: Record<string, unknown>;
}

export interface TestChannelPayload {
  config?: Record<string, unknown>;
  target?: {
    chat_id: string;
    thread_id?: string | null;
    platform_user_id?: string | null;
  };
}

export interface TestChannelResult {
  ok: boolean;
  sent: boolean;
  outcome: "delivered" | "retryable" | "permanent" | "unknown";
  error?: string;
}

export interface NotificationBinding {
  id: string;
  channel_id: string;
  user_id: string;
  platform_user_id: string;
  platform_chat_id: string;
  platform_thread_id: string | null;
  display_name: string | null;
  receive_notifications: boolean;
  allow_interaction: boolean;
  created_at: number;
  updated_at: number;
}

export interface PairingCodeView {
  channel_id: string;
  user_id: string;
  code: string;
  expires_at_ms: number;
  max_attempts: number;
}

export type BindingFlowStatus =
  | "pending"
  | "scanned"
  | "need_input"
  | "confirmed"
  | "already_bound"
  | "expired"
  | "failed";

export interface BindingFlowSnapshot {
  flow_id: string;
  status: BindingFlowStatus;
  message: string;
  qr_content: string | null;
  input_label: string | null;
  channel_id: string | null;
}

export interface NotificationDeliveryLog {
  id: string;
  event_id: string;
  channel_id: string;
  category: NotificationCategory;
  event_kind: string;
  title: string;
  status: NotificationDeliveryStatus;
  error_message: string | null;
  attempts: number;
  created_at: number;
  finished_at: number;
}

export interface DeliveryLogFilter {
  channel_id?: string;
  category?: NotificationCategory | "";
  status?: NotificationDeliveryStatus | "";
  limit?: number;
}

const KNOWN_SECRET_KEYS = [
  "token",
  "bot_token",
  "bot_secret",
  "app_secret",
  "custom_proxy_url",
  "callback_token",
  "encoding_aes_key",
] as const;

/**
 * Strips blank/whitespace-only or undefined secret fields so updates keep server-side secrets intact
 * while preserving explicit `null` clears.
 */
export function stripBlankSecretFields(
  config: Record<string, unknown>,
  secretFieldKeys?: readonly string[],
): Record<string, unknown> {
  const keysToStrip = new Set(secretFieldKeys ?? KNOWN_SECRET_KEYS);
  const out: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(config)) {
    if (keysToStrip.has(key)) {
      if (typeof value === "string" && value.trim() === "") {
        continue;
      }
      if (value === undefined) {
        continue;
      }
    }
    out[key] = value;
  }
  return out;
}

// ---------------------------------------------------------------------------
// API helpers (paths are relative; lib/http.ts prepends same-origin /api/v1)
// ---------------------------------------------------------------------------

export function getNotificationSettings(init?: RequestInit): Promise<NotificationSettings> {
  return unwrap(request<ApiEnvelope<NotificationSettings>>("/notifications/settings", init));
}

export function updateNotificationSettings(body: {
  default_image_mode: DefaultNotificationImageMode;
  default_image_url?: string | null;
}): Promise<NotificationSettings> {
  return unwrap(
    request<ApiEnvelope<NotificationSettings>>("/notifications/settings", {
      method: "PUT",
      body: JSON.stringify(body),
    }),
  );
}

export function uploadDefaultNotificationImage(file: File): Promise<NotificationSettings> {
  const form = new FormData();
  form.append("file", file);
  return unwrap(
    request<ApiEnvelope<NotificationSettings>>("/notifications/settings/default-image", {
      method: "POST",
      body: form,
    }),
  );
}

export function deleteDefaultNotificationImage(): Promise<NotificationSettings> {
  return unwrap(
    request<ApiEnvelope<NotificationSettings>>("/notifications/settings/default-image", {
      method: "DELETE",
    }),
  );
}

export function getNotificationChannelKinds(init?: RequestInit): Promise<ChannelKindCatalog> {
  return unwrap(request<ApiEnvelope<ChannelKindCatalog>>("/notifications/channel-kinds", init));
}

export function listNotificationChannels(init?: RequestInit): Promise<NotificationChannel[]> {
  return unwrap(request<ApiEnvelope<NotificationChannel[]>>("/notifications/channels", init));
}

export function createNotificationChannel(
  payload: CreateNotificationChannelPayload,
  secretFieldKeys?: readonly string[],
): Promise<NotificationChannel> {
  const body: CreateNotificationChannelPayload = {
    ...payload,
    config: stripBlankSecretFields(payload.config, secretFieldKeys),
  };
  return unwrap(
    request<ApiEnvelope<NotificationChannel>>("/notifications/channels", {
      method: "POST",
      body: JSON.stringify(body),
    }),
  );
}

export function updateNotificationChannel(
  id: string,
  payload: UpdateNotificationChannelPayload,
  secretFieldKeys?: readonly string[],
): Promise<NotificationChannel> {
  const body: UpdateNotificationChannelPayload = {
    ...payload,
    ...(payload.config
      ? { config: stripBlankSecretFields(payload.config, secretFieldKeys) }
      : {}),
  };
  return unwrap(
    request<ApiEnvelope<NotificationChannel>>(`/notifications/channels/${encodeURIComponent(id)}`, {
      method: "PATCH",
      body: JSON.stringify(body),
    }),
  );
}

export function deleteNotificationChannel(id: string): Promise<{ deleted: boolean }> {
  return unwrap(
    request<ApiEnvelope<{ deleted: boolean }>>(
      `/notifications/channels/${encodeURIComponent(id)}`,
      { method: "DELETE" },
    ),
  );
}

export function testNotificationChannel(
  id: string,
  payload?: TestChannelPayload,
  secretFieldKeys?: readonly string[],
): Promise<TestChannelResult> {
  const normalizedPayload = payload
    ? {
        ...payload,
        ...(payload.config
          ? { config: stripBlankSecretFields(payload.config, secretFieldKeys) }
          : {}),
      }
    : undefined;
  return unwrap(
    request<ApiEnvelope<TestChannelResult>>(
      `/notifications/channels/${encodeURIComponent(id)}/test`,
      {
        method: "POST",
        body: JSON.stringify(normalizedPayload ?? {}),
      },
      { timeoutMs: 30_000 },
    ),
  );
}

export function issuePairingCode(channelId: string): Promise<PairingCodeView> {
  return unwrap(
    request<ApiEnvelope<PairingCodeView>>(
      `/notifications/channels/${encodeURIComponent(channelId)}/pairing-code`,
      { method: "POST", body: "{}" },
    ),
  );
}

export function listChannelBindings(
  channelId: string,
  init?: RequestInit,
): Promise<NotificationBinding[]> {
  return unwrap(
    request<ApiEnvelope<NotificationBinding[]>>(
      `/notifications/channels/${encodeURIComponent(channelId)}/bindings`,
      init,
    ),
  );
}

export function deleteChannelBinding(
  channelId: string,
  bindingId: string,
): Promise<{ deleted: boolean }> {
  return unwrap(
    request<ApiEnvelope<{ deleted: boolean }>>(
      `/notifications/channels/${encodeURIComponent(channelId)}/bindings/${encodeURIComponent(bindingId)}`,
      { method: "DELETE" },
    ),
  );
}

export function startWeixinQrFlow(payload?: {
  kind?: "weixin_ilink";
  base_url?: string;
}): Promise<BindingFlowSnapshot> {
  return unwrap(
    request<ApiEnvelope<BindingFlowSnapshot>>("/notifications/bindings/flows", {
      method: "POST",
      body: JSON.stringify({
        kind: payload?.kind ?? "weixin_ilink",
        ...(payload?.base_url ? { base_url: payload.base_url } : {}),
      }),
    }),
  );
}

export function getWeixinQrFlow(
  flowId: string,
  init?: RequestInit,
): Promise<BindingFlowSnapshot> {
  return unwrap(
    request<ApiEnvelope<BindingFlowSnapshot>>(
      `/notifications/bindings/flows/${encodeURIComponent(flowId)}`,
      init,
    ),
  );
}

export function submitWeixinQrFlowInput(
  flowId: string,
  code: string,
): Promise<BindingFlowSnapshot> {
  return unwrap(
    request<ApiEnvelope<BindingFlowSnapshot>>(
      `/notifications/bindings/flows/${encodeURIComponent(flowId)}/input`,
      {
        method: "POST",
        body: JSON.stringify({ code }),
      },
    ),
  );
}

export function listNotificationDeliveries(
  filter: DeliveryLogFilter = {},
  init?: RequestInit,
): Promise<NotificationDeliveryLog[]> {
  const params = new URLSearchParams();
  if (filter.channel_id) params.set("channel_id", filter.channel_id);
  if (filter.category) params.set("category", filter.category);
  if (filter.status) params.set("status", filter.status);
  if (typeof filter.limit === "number") params.set("limit", String(filter.limit));
  const query = params.toString();
  return unwrap(
    request<ApiEnvelope<NotificationDeliveryLog[]>>(
      query ? `/notifications/deliveries?${query}` : "/notifications/deliveries",
      init,
    ),
  );
}
