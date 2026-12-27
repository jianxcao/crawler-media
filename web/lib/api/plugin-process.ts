import { request } from "@/lib/http";

interface ApiEnvelope<T> {
  ok: boolean;
  data: T;
}

function unwrap<T>(promise: Promise<ApiEnvelope<T>>): Promise<T> {
  return promise.then((env) => {
    if (env.ok !== true) throw new Error("响应不是 {ok:true, data} 信封");
    return env.data;
  });
}

function newIdempotencyKey(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID();
  }
  const bytes = new Uint8Array(16);
  if (typeof crypto !== "undefined" && typeof crypto.getRandomValues === "function") {
    crypto.getRandomValues(bytes);
  } else {
    for (let i = 0; i < 16; i += 1) bytes[i] = Math.floor(Math.random() * 256);
  }
  bytes[6] = (bytes[6] & 0x0f) | 0x40;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

function postJson<T>(
  path: string,
  body: unknown,
  timeoutMs?: number,
): Promise<T> {
  return unwrap(
    request<ApiEnvelope<T>>(
      path,
      {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "Idempotency-Key": newIdempotencyKey(),
        },
        body: JSON.stringify(body),
      },
      timeoutMs ? { timeoutMs } : undefined,
    ),
  );
}

export interface ProcessPublicRoutePreviewView {
  method: string;
  path: string;
  allow_external_redirect: boolean;
}

export interface ProcessPreviewView {
  platform: string;
  binary_sha256: string;
  writable_dir_slots: string[];
  public_routes: ProcessPublicRoutePreviewView[];
}

export interface ProcessPluginStatusView {
  plugin_id: string;
  state: "stopped" | "starting" | "ready" | "backoff" | "degraded";
  pid: number | null;
  platform: string | null;
  socket_path: string | null;
  restart_count: number;
  last_exit_code: number | null;
  last_error: string | null;
  active_jobs: number;
  started_at: number | null;
}

export interface ProcessPluginTrustInfo {
  platform: string;
  binary_path: string;
  binary_sha256: string;
  package_sha256: string;
  trusted: boolean;
  trust_revision: number;
}

export interface ProcessPluginStatusResponse {
  status: ProcessPluginStatusView;
  trust: ProcessPluginTrustInfo | null;
}

export function getProcessPluginStatus(pluginId: string): Promise<ProcessPluginStatusResponse> {
  return unwrap(request<ApiEnvelope<ProcessPluginStatusResponse>>(`/plugins/${encodeURIComponent(pluginId)}/process/status`));
}

export function grantProcessPluginTrust(
  pluginId: string,
  body: {
    expected_revision: number;
    reauth_token: string;
    package_sha256: string;
    binary_sha256: string;
  },
): Promise<{ revision: number }> {
  return postJson(`/plugins/${encodeURIComponent(pluginId)}/process-trust/grant`, body);
}

export function revokeProcessPluginTrust(pluginId: string, expectedRevision: number): Promise<{ revision: number }> {
  return postJson(`/plugins/${encodeURIComponent(pluginId)}/process-trust/revoke`, {
    expected_revision: expectedRevision,
  });
}

export function restartProcessPlugin(pluginId: string): Promise<{ restarted: boolean }> {
  return postJson(`/plugins/${encodeURIComponent(pluginId)}/process/restart`, {}, 45_000);
}

export function getProcessPluginLogs(pluginId: string, tail = 200): Promise<{ lines: string[] }> {
  return unwrap(request<ApiEnvelope<{ lines: string[] }>>(`/plugins/${encodeURIComponent(pluginId)}/process/logs?tail=${tail}`));
}
