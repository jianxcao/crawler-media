import { request } from "@/lib/http";

/** 后端统一响应信封（自有 API：{ok, data} / {ok, error}）。 */
interface ApiEnvelope<T> {
  ok: boolean;
  data: T;
}

async function unwrap<T>(promise: Promise<ApiEnvelope<T>>): Promise<T> {
  const envelope = await promise;
  if (envelope.ok !== true) throw new Error("响应不是 {ok:true, data} 信封");
  return envelope.data;
}

/** 能力开关快照：前端据此裁剪入口；安全边界仍在后端 403。 */
export interface SessionCapabilities {
  allow_subscribe: boolean;
  allow_search: boolean;
  allow_direct_download: boolean;
}

/** 当前登录会话。 */
export interface SessionView {
  id: string;
  username: string;
  nickname: string;
  avatar_url: string | null;
  role: "admin" | "member";
  capabilities: SessionCapabilities;
}

/** 自有 API 用户视图。 */
export interface UserView {
  id: string;
  login: string;
  role: "admin" | "member";
}

const TOKEN_KEY = "mc_token";
export const AUTH_SESSION_CHANNEL = "cm_auth_session";
export const AUTH_EPOCH_STORAGE_KEY = "cm_auth_epoch";

export interface SessionBoundaryEvent {
  kind: "login" | "logout";
  userId?: string;
}

export function readOrInitAuthEpoch(userId: string): string {
  const prefix = `${userId}:`;
  if (typeof window === "undefined") {
    return `${prefix}${Date.now()}`;
  }
  try {
    const raw = window.localStorage.getItem(AUTH_EPOCH_STORAGE_KEY);
    if (raw) {
      const parsed = JSON.parse(raw) as {
        kind?: string;
        userId?: string;
        ts?: number;
        nonce?: number;
      };
      if (
        parsed &&
        parsed.kind === "login" &&
        parsed.userId === userId &&
        typeof parsed.ts === "number" &&
        typeof parsed.nonce === "number"
      ) {
        return `${prefix}${parsed.ts}:${parsed.nonce}`;
      }
    }
    const next = { kind: "login" as const, userId, ts: Date.now(), nonce: Math.random() };
    window.localStorage.setItem(AUTH_EPOCH_STORAGE_KEY, JSON.stringify(next));
    return `${prefix}${next.ts}:${next.nonce}`;
  } catch {
    return `${prefix}${Date.now()}`;
  }
}

export function notifySessionBoundaryChange(event: SessionBoundaryEvent): void {
  const payload: SessionBoundaryEvent =
    event.kind === "login" && event.userId
      ? { kind: "login", userId: event.userId }
      : { kind: "logout" };
  if (typeof BroadcastChannel !== "undefined") {
    try {
      const channel = new BroadcastChannel(AUTH_SESSION_CHANNEL);
      channel.postMessage(payload);
      channel.close();
    } catch {
      /* Ignore closed or unsupported BroadcastChannel */
    }
  }
  if (typeof window !== "undefined") {
    try {
      window.localStorage.setItem(
        AUTH_EPOCH_STORAGE_KEY,
        JSON.stringify({ ...payload, ts: Date.now(), nonce: Math.random() }),
      );
    } catch {
      /* Privacy mode may forbid localStorage writes */
    }
  }
}

function persistToken(token: string | null): void {
  if (typeof window === "undefined") return;
  try {
    if (token) {
      window.localStorage.setItem(TOKEN_KEY, token);
    } else {
      window.localStorage.removeItem(TOKEN_KEY);
    }
  } catch {
    /* Privacy mode may forbid localStorage writes */
  }
}

/** 把自有 API 的 /auth/login 响应（{token, user}）组装成 SessionView。 */
function sessionFromLogin(data: { token: string; user: UserView }): SessionView {
  persistToken(data.token);
  notifySessionBoundaryChange({ kind: "login", userId: data.user.id });
  return {
    id: data.user.id,
    username: data.user.login,
    nickname: data.user.login,
    avatar_url: null,
    role: data.user.role,
    capabilities: {
      allow_subscribe: true,
      allow_search: true,
      allow_direct_download: true,
    },
  };
}

function sessionFromUser(user: UserView): SessionView {
  return {
    id: user.id,
    username: user.login,
    nickname: user.login,
    avatar_url: null,
    role: user.role,
    capabilities: {
      allow_subscribe: true,
      allow_search: true,
      allow_direct_download: true,
    },
  };
}

/** 管理员登录：token 即密码（ADR-0003 明文）。remember 忽略（token 常驻本地）。 */
export function login(
  username: string,
  password: string,
  _remember = false,
): Promise<SessionView> {
  return unwrap(
    request<ApiEnvelope<{ token: string; user: UserView }>>("/auth/login", {
      method: "POST",
      body: JSON.stringify({ username, password }),
    }),
  ).then(sessionFromLogin);
}

/** 退出登录：携带当前 token 通知服务端吊销会话，随后清除本地 token。 */
export async function logout(): Promise<null> {
  try {
    await unwrap(request<ApiEnvelope<null>>("/auth/logout", { method: "POST" }));
  } finally {
    persistToken(null);
    notifySessionBoundaryChange({ kind: "logout" });
  }
  return null;
}

/** 查询当前登录状态；未登录时抛 401（由 http.ts 统一跳转登录页）。 */
export async function getSession(signal?: AbortSignal): Promise<SessionView> {
  const user = await unwrap(request<ApiEnvelope<UserView>>("/auth/me", { signal }));
  return sessionFromUser(user);
}

