import "./plugin-ui-env";

import assert from "node:assert/strict";
import test from "node:test";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import React from "react";
import { MemoryRouter } from "react-router-dom";

import { FeedbackProvider } from "../components/feedback";
import { PluginConfigHost } from "../components/plugins/PluginConfigHost";
import { Sidebar } from "../components/sidebar";
import type { SessionView } from "../lib/api/auth";
import {
  PluginConfigRestartError,
  PLUGINS_CHANGED_EVENT,
  savePluginConfigLive,
} from "../lib/api/plugin-workflows";
import { type PluginSummaryView, reauthPluginAdmin } from "../lib/api/plugins";
import { HttpError } from "../lib/http";
import { BackdropProvider } from "../lib/backdrop";
import { DownloadTasksProvider } from "../lib/download-tasks";
import { JobsProvider } from "../lib/jobs";
import { accessiblePathFor } from "../lib/permissions";
import { normalizeReceiptState } from "../lib/plugins/sdk-helpers";
import { SessionProvider } from "../lib/session";
import { UiPrefsProvider } from "../lib/ui-prefs";

const ADMIN_SESSION: SessionView = {
  id: "user-admin-wf",
  username: "admin",
  nickname: "Admin",
  avatar_url: null,
  role: "admin",
  capabilities: { allow_subscribe: true, allow_search: true, allow_direct_download: true },
};

const MEMBER_SESSION: SessionView = {
  id: "user-member-wf",
  username: "member",
  nickname: "Member",
  avatar_url: null,
  role: "member",
  capabilities: { allow_subscribe: true, allow_search: true, allow_direct_download: false },
};

function jsonResp(data: unknown, status = 200): Response {
  return new Response(JSON.stringify({ ok: true, data }), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

function makeDetail(overrides: Record<string, unknown> = {}) {
  return {
    id: "cm.checkin",
    name: "站点自动签到",
    version: "1.0.0",
    package_hash: "pkg-hash-1",
    source: "external",
    revision: 10,
    config_revision: 3,
    generation: 5,
    enabled: true,
    lifecycle: "enabled",
    health: "ok",
    required_grants: [],
    effective_grants: [],
    active_operation_id: null,
    failure_reason: null,
    signing_key_id: null,
    state_schema: 1,
    credential_bound: false,
    task_count: 2,
    version_count: 1,
    ...overrides,
  };
}

function makeSummary(overrides: Partial<PluginSummaryView> = {}): PluginSummaryView {
  return {
    id: "cm.checkin",
    name: "站点自动签到",
    version: "1.0.0",
    package_hash: "a".repeat(64),
    source: "external",
    revision: 1,
    config_revision: 1,
    generation: 1,
    enabled: true,
    lifecycle: "enabled",
    health: "ok",
    required_grants: [],
    effective_grants: [],
    active_operation_id: null,
    failure_reason: null,
    ...overrides,
  };
}

test("savePluginConfigLive happy path refreshes generation attribution, restores only previously enabled tasks, returns post-enable revision, and notifies", async () => {
  const origFetch = globalThis.fetch;
  let stage: "initial" | "disabled" | "enabled" = "initial";
  let capturedPutGen: string | null = null;
  let capturedPutPkg: string | null = null;
  let capturedPutIfMatch: string | null = null;
  const restoredTasks: string[] = [];
  let changedEvents = 0;
  const onChanged = () => {
    changedEvents += 1;
  };
  window.addEventListener(PLUGINS_CHANGED_EVENT, onChanged);

  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    const pathname = new URL(url, "http://localhost").pathname;
    const method = (init?.method ?? "GET").toUpperCase();
    const headers = new Headers(init?.headers);

    if (pathname === "/api/v1/plugins/cm.checkin" && method === "GET") {
      if (stage === "initial") {
        return jsonResp(makeDetail({ revision: 10, generation: 5, enabled: true, lifecycle: "enabled" }));
      }
      if (stage === "disabled") {
        return jsonResp(makeDetail({ revision: 11, generation: 6, enabled: false, lifecycle: "disabled" }));
      }
      return jsonResp(makeDetail({ revision: 13, config_revision: 4, generation: 7, enabled: true, lifecycle: "enabled" }));
    }
    if (pathname === "/api/v1/plugins/cm.checkin/tasks" && method === "GET") {
      if (stage === "initial") {
        return jsonResp([
          {
            id: "task-enabled",
            binding_id: "b1",
            plugin_id: "cm.checkin",
            definition_revision: 1,
            enabled: true,
            schedule: { interval_secs: 3600 },
            config: {},
            last_job: null,
            next_run_after: null,
            ownership_summary: "",
          },
          {
            id: "task-disabled",
            binding_id: "b2",
            plugin_id: "cm.checkin",
            definition_revision: 1,
            enabled: false,
            schedule: { interval_secs: 7200 },
            config: {},
            last_job: null,
            next_run_after: null,
            ownership_summary: "",
          },
        ]);
      }
      return jsonResp([
        {
          id: "task-enabled",
          binding_id: "b1",
          plugin_id: "cm.checkin",
          definition_revision: 2,
          enabled: false,
          schedule: { interval_secs: 3600 },
          config: {},
          last_job: null,
          next_run_after: null,
          ownership_summary: "",
        },
        {
          id: "task-disabled",
          binding_id: "b2",
          plugin_id: "cm.checkin",
          definition_revision: 2,
          enabled: false,
          schedule: { interval_secs: 7200 },
          config: {},
          last_job: null,
          next_run_after: null,
          ownership_summary: "",
        },
      ]);
    }
    if (pathname === "/api/v1/plugins/cm.checkin/disable" && method === "POST") {
      stage = "disabled";
      return jsonResp({ operation_id: "op-dis-1", state: "succeeded" }, 202);
    }
    if (pathname === "/api/v1/plugins/cm.checkin/config" && method === "PUT") {
      capturedPutPkg = headers.get("X-Plugin-Package");
      capturedPutGen = headers.get("X-Plugin-Generation");
      capturedPutIfMatch = headers.get("If-Match");
      return jsonResp({
        plugin_id: "cm.checkin",
        revision: 12,
        config_revision: 4,
        schema_revision: "schema-1",
        values: { interval: 60 },
        secrets: {},
      });
    }
    if (pathname === "/api/v1/plugins/cm.checkin/enable" && method === "POST") {
      stage = "enabled";
      return jsonResp({ operation_id: "op-en-1", state: "succeeded" }, 202);
    }
    if (pathname === "/api/v1/plugins/cm.checkin/tasks/task-enabled/update" && method === "POST") {
      restoredTasks.push("task-enabled");
      return jsonResp({ operation_id: "op-task-1", state: "succeeded" }, 202);
    }
    throw new Error(`Unexpected fetch ${method} ${url}`);
  }) as typeof fetch;

  try {
    const res = await savePluginConfigLive(
      "cm.checkin",
      { schema_revision: "schema-1", values: { interval: 60 } },
      {
        expectedRevision: 10,
        isRunning: true,
        attribution: { packageHash: "pkg-hash-1", generation: 5 },
      },
    );

    assert.equal(capturedPutPkg, "pkg-hash-1");
    assert.equal(capturedPutGen, "6", "must refresh generation after disable before PUT /config");
    assert.equal(capturedPutIfMatch, '"11"');
    assert.deepEqual(restoredTasks, ["task-enabled"]);
    assert.equal(res.revision, 13, "returned config must carry fresh post-enable revision");
    assert.equal(changedEvents, 1);
  } finally {
    window.removeEventListener(PLUGINS_CHANGED_EVENT, onChanged);
    globalThis.fetch = origFetch;
  }
});

test("savePluginConfigLive re-enables and notifies when config save fails, and throws PluginConfigRestartError when restart fails", async () => {
  const origFetch = globalThis.fetch;
  let mode: "save-fails" | "restart-fails" = "save-fails";
  let enableCalled = 0;
  let changedEvents = 0;
  const onChanged = () => {
    changedEvents += 1;
  };
  window.addEventListener(PLUGINS_CHANGED_EVENT, onChanged);

  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    const pathname = new URL(url, "http://localhost").pathname;
    const method = (init?.method ?? "GET").toUpperCase();

    if (pathname === "/api/v1/plugins/cm.checkin" && method === "GET") {
      return jsonResp(makeDetail({ revision: 10, generation: 5, enabled: true, lifecycle: "enabled" }));
    }
    if (pathname === "/api/v1/plugins/cm.checkin/tasks" && method === "GET") {
      return jsonResp([]);
    }
    if (pathname === "/api/v1/plugins/cm.checkin/disable" && method === "POST") {
      return jsonResp({ operation_id: "op-dis", state: "succeeded" }, 202);
    }
    if (pathname === "/api/v1/plugins/cm.checkin/config" && method === "PUT") {
      if (mode === "save-fails") {
        return new Response(
          JSON.stringify({ ok: false, error: { code: "plugin.config_invalid", message: "无效配置项" } }),
          { status: 400, headers: { "Content-Type": "application/json" } },
        );
      }
      return jsonResp({
        plugin_id: "cm.checkin",
        revision: 12,
        config_revision: 4,
        schema_revision: "schema-1",
        values: { ok: true },
        secrets: {},
      });
    }
    if (pathname === "/api/v1/plugins/cm.checkin/enable" && method === "POST") {
      enableCalled += 1;
      if (mode === "restart-fails") {
        return jsonResp({ operation_id: "op-en-fail", state: "failed", error: "WASM init failed" }, 202);
      }
      return jsonResp({ operation_id: "op-en-ok", state: "succeeded" }, 202);
    }
    throw new Error(`Unexpected fetch ${method} ${url}`);
  }) as typeof fetch;

  try {
    await assert.rejects(
      savePluginConfigLive(
        "cm.checkin",
        { schema_revision: "schema-1", values: { bad: true } },
        { expectedRevision: 10, isRunning: true },
      ),
      /无效配置项/,
    );
    assert.equal(enableCalled, 1, "must still attempt re-enable when config save fails");
    assert.equal(changedEvents, 1, "must still notify plugins changed on save error");

    mode = "restart-fails";
    await assert.rejects(
      savePluginConfigLive(
        "cm.checkin",
        { schema_revision: "schema-1", values: { ok: true } },
        { expectedRevision: 10, isRunning: true },
      ),
      (err: unknown) => {
        assert.ok(err instanceof PluginConfigRestartError);
        assert.match(err.message, /配置已保存，但插件重新启动失败/);
        assert.equal(err.savedConfig?.revision, 12);
        return true;
      },
    );
    assert.equal(changedEvents, 2, "must notify plugins changed even when restart fails");
  } finally {
    window.removeEventListener(PLUGINS_CHANGED_EVENT, onChanged);
    globalThis.fetch = origFetch;
  }
});

test("Sidebar shows permanent 插件市场 link for admin (0 and >=1 plugins), hides it for member, and accessiblePathFor gates /plugin-apps/*", async () => {
  assert.equal(accessiblePathFor(MEMBER_SESSION, "/plugin-apps/cm.checkin"), "/library");
  assert.equal(accessiblePathFor(MEMBER_SESSION, "/plugin-apps"), "/library");
  assert.equal(accessiblePathFor(MEMBER_SESSION, "/settings/plugins?tab=market"), "/library");
  assert.equal(accessiblePathFor(MEMBER_SESSION, "/plugin-apps/cm.checkin?tab=config"), "/library");
  assert.equal(accessiblePathFor(MEMBER_SESSION, "/plugin-apps#section"), "/library");
  assert.equal(accessiblePathFor(MEMBER_SESSION, "/library?sort=recent"), "/library?sort=recent");
  assert.equal(accessiblePathFor(ADMIN_SESSION, "/plugin-apps/cm.checkin"), "/plugin-apps/cm.checkin");
  assert.equal(
    accessiblePathFor(ADMIN_SESSION, "/settings/plugins?tab=market"),
    "/settings/plugins?tab=market",
  );

  const origFetch = globalThis.fetch;
  const origMatchMedia = window.matchMedia;
  window.matchMedia = ((query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addListener: () => {},
    removeListener: () => {},
    addEventListener: () => {},
    removeEventListener: () => {},
    dispatchEvent: () => false,
  })) as typeof window.matchMedia;

  let pluginList: PluginSummaryView[] = [
    makeSummary({ id: "builtin.nexusphp-maintenance", name: "NexusPHP", source: "builtin" }),
  ];

  globalThis.fetch = (async (input: string | URL | Request) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    const pathname = new URL(url, "http://localhost").pathname;
    if (pathname === "/api/v1/plugins") {
      return jsonResp(pluginList);
    }
    if (pathname === "/api/v1/jobs") {
      return jsonResp([]);
    }
    if (pathname === "/api/v1/ui-preferences") {
      return jsonResp({});
    }
    return jsonResp({});
  }) as typeof fetch;

  const renderSidebar = (session: SessionView) =>
    render(
      <MemoryRouter initialEntries={["/library"]}>
        <FeedbackProvider>
          <SessionProvider value={{ session, setSession: () => {}, loginEpoch: `sb-${session.role}` }}>
            <UiPrefsProvider>
              <BackdropProvider>
                <JobsProvider>
                  <DownloadTasksProvider>
                    <Sidebar
                      activeNav="library"
                      onSelect={() => {}}
                      onSearch={() => {}}
                      onOpenSettings={() => {}}
                      collapsed={false}
                      onToggleCollapse={() => {}}
                    />
                  </DownloadTasksProvider>
                </JobsProvider>
              </BackdropProvider>
            </UiPrefsProvider>
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>,
    );

  try {
    // 1. Admin with 0 user plugins (only builtin)
    renderSidebar(ADMIN_SESSION);
    await waitFor(() => {
      const marketLink = screen.getByRole("link", { name: "插件市场" });
      assert.equal(marketLink.getAttribute("href"), "/settings/plugins?tab=market");
    });
    assert.equal(screen.queryByText("NexusPHP"), null);
    cleanup();

    // 2. Admin with >=1 user plugins
    pluginList = [
      makeSummary({ id: "builtin.nexusphp-maintenance", name: "NexusPHP", source: "builtin" }),
      makeSummary({ id: "cm.checkin", name: "站点自动签到", source: "external", enabled: true }),
    ];
    renderSidebar(ADMIN_SESSION);
    await waitFor(() => assert.ok(screen.getByRole("link", { name: /站点自动签到/ })));
    const marketLink = screen.getByRole("link", { name: "插件市场" });
    assert.equal(marketLink.getAttribute("href"), "/settings/plugins?tab=market");
    cleanup();

    // 3. Member sees neither 插件市场 nor installed plugins
    renderSidebar(MEMBER_SESSION);
    await waitFor(() => assert.ok(screen.getByText("媒体库")));
    assert.equal(screen.queryByRole("link", { name: "插件市场" }), null);
    assert.equal(screen.queryByRole("link", { name: /站点自动签到/ }), null);
  } finally {
    cleanup();
    globalThis.fetch = origFetch;
    window.matchMedia = origMatchMedia;
  }
});

test("normalizeReceiptState maps error outcome to failed and falls back to rawState when outcome is unrecognized", () => {
  assert.equal(normalizeReceiptState("error", "failed"), "failed");
  assert.equal(normalizeReceiptState("error", "succeeded"), "failed");
  assert.equal(normalizeReceiptState("unrecognized-outcome", "failed"), "failed");
  assert.equal(normalizeReceiptState("unrecognized-outcome", "succeeded"), "completed");
  assert.equal(normalizeReceiptState("unrecognized-outcome", "other"), "unknown");
  assert.equal(normalizeReceiptState(undefined, "succeeded"), "completed");
  assert.equal(normalizeReceiptState("already-completed", "succeeded"), "already-completed");
});

test("reauthPluginAdmin keeps session on 401 auth.invalid but logs out and redirects on 401 auth.required", async () => {
  const origFetch = globalThis.fetch;
  const origWindow = globalThis.window;
  let redirectedTo: string | null = null;
  let errorCode = "auth.invalid";

  const fakeLocation = {
    pathname: "/settings/plugins",
    search: "?tab=market",
    get href() {
      return `http://127.0.0.1:3334${this.pathname}${this.search}`;
    },
    set href(next: string) {
      redirectedTo = next;
    },
  };
  const winProxy = new Proxy(origWindow, {
    get(target, prop, receiver) {
      if (prop === "location") return fakeLocation;
      const val = Reflect.get(target, prop, receiver);
      return typeof val === "function" ? val.bind(target) : val;
    },
  });
  Object.defineProperty(globalThis, "window", {
    value: winProxy,
    configurable: true,
    writable: true,
  });

  globalThis.fetch = (async () =>
    new Response(
      JSON.stringify({
        ok: false,
        error: {
          code: errorCode,
          message: errorCode === "auth.invalid" ? "密码错误" : "请先登录",
        },
      }),
      { status: 401, headers: { "Content-Type": "application/json" } },
    )) as typeof fetch;

  try {
    origWindow.localStorage.setItem("mc_token", "live-admin-token");
    await assert.rejects(
      reauthPluginAdmin("wrong-pass", "plugin:upload"),
      (err: unknown) => {
        assert.ok(err instanceof HttpError);
        assert.equal(err.status, 401);
        assert.equal(err.message, "密码错误");
        return true;
      },
    );
    assert.equal(origWindow.localStorage.getItem("mc_token"), "live-admin-token");
    assert.equal(redirectedTo, null);

    errorCode = "auth.required";
    await assert.rejects(
      reauthPluginAdmin("any-pass", "plugin:upload"),
      (err: unknown) => {
        assert.ok(err instanceof HttpError);
        assert.equal(err.status, 401);
        return true;
      },
    );
    assert.equal(origWindow.localStorage.getItem("mc_token"), null);
    assert.equal(redirectedTo, "/login?next=%2Fsettings%2Fplugins%3Ftab%3Dmarket");
  } finally {
    origWindow.localStorage.removeItem("mc_token");
    Object.defineProperty(globalThis, "window", {
      value: origWindow,
      configurable: true,
      writable: true,
    });
    globalThis.fetch = origFetch;
  }
});

test("savePluginConfigLive recovers when post-disable getPluginDetail fails and reports restart failure when both save and restart fail", async () => {
  const origFetch = globalThis.fetch;
  let detailCalls = 0;
  let enableCalls = 0;
  let enableIfMatch: string | null = null;
  let failEnable = false;

  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    const pathname = new URL(url, "http://localhost").pathname;
    const method = (init?.method ?? "GET").toUpperCase();
    const headers = new Headers(init?.headers);

    if (pathname === "/api/v1/plugins/cm.checkin" && method === "GET") {
      detailCalls += 1;
      if (detailCalls === 1) {
        return jsonResp(makeDetail({ revision: 10, enabled: true, lifecycle: "enabled" }));
      }
      if (detailCalls === 2) {
        return new Response(
          JSON.stringify({ ok: false, error: { code: "internal.transient", message: "读取插件状态超时" } }),
          { status: 503, headers: { "Content-Type": "application/json" } },
        );
      }
      return jsonResp(makeDetail({ revision: 11, enabled: false, lifecycle: "disabled" }));
    }
    if (pathname === "/api/v1/plugins/cm.checkin/tasks" && method === "GET") {
      return jsonResp([]);
    }
    if (pathname === "/api/v1/plugins/cm.checkin/disable" && method === "POST") {
      return jsonResp({ operation_id: "op-dis-transient", state: "succeeded" }, 202);
    }
    if (pathname === "/api/v1/plugins/cm.checkin/enable" && method === "POST") {
      enableCalls += 1;
      enableIfMatch = headers.get("If-Match");
      if (failEnable) {
        return jsonResp({ operation_id: "op-en-fail", state: "failed", error: "WASM boom" }, 202);
      }
      return jsonResp({ operation_id: "op-en-ok", state: "succeeded" }, 202);
    }
    throw new Error(`Unexpected fetch ${method} ${url}`);
  }) as typeof fetch;

  try {
    // 1. Transient getPluginDetail failure after disable still attempts re-enable with fresh revision
    await assert.rejects(
      savePluginConfigLive(
        "cm.checkin",
        { schema_revision: "schema-1", values: { a: 1 } },
        { expectedRevision: 10, isRunning: true },
      ),
      /读取插件状态超时/,
    );
    assert.equal(enableCalls, 1);
    assert.equal(enableIfMatch, '"11"');

    // 2. Both save/detail failure AND restart failure include restart-failure warning
    detailCalls = 0;
    enableCalls = 0;
    failEnable = true;
    await assert.rejects(
      savePluginConfigLive(
        "cm.checkin",
        { schema_revision: "schema-1", values: { a: 1 } },
        { expectedRevision: 10, isRunning: true },
      ),
      (err: unknown) => {
        assert.ok(err instanceof Error);
        assert.match(err.message, /读取插件状态超时/);
        assert.match(err.message, /未能自动重新启动/);
        assert.match(err.message, /WASM boom/);
        return true;
      },
    );
    assert.equal(enableCalls, 1);
  } finally {
    globalThis.fetch = origFetch;
  }
});

test("PluginConfigHost preserves unsaved edits on 400 validation error and clears secret fields on PluginConfigRestartError without double-toasting", async () => {
  const origFetch = globalThis.fetch;
  let pluginRev = 10;
  let configRev = 3;
  let secretConfigured = false;
  let saveMode: "invalid-400" | "restart-fail" = "invalid-400";

  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    const pathname = new URL(url, "http://localhost").pathname;
    const method = (init?.method ?? "GET").toUpperCase();

    if (pathname === "/api/v1/plugins/cm.checkin/config-schema" && method === "GET") {
      return jsonResp({
        plugin_id: "cm.checkin",
        schema_revision: "schema-1",
        schema: {
          type: "object",
          properties: {
            endpoint: { type: "string", title: "服务地址" },
            api_key: { type: "string", title: "API 密钥", writeOnly: true },
          },
        },
      });
    }
    if (pathname === "/api/v1/plugins/cm.checkin/config" && method === "GET") {
      return jsonResp({
        plugin_id: "cm.checkin",
        revision: pluginRev,
        config_revision: configRev,
        schema_revision: "schema-1",
        values: { endpoint: "https://old.example.test" },
        secrets: { api_key: { configured: secretConfigured } },
      });
    }
    if (pathname === "/api/v1/plugins/cm.checkin" && method === "GET") {
      return jsonResp(
        makeDetail({
          revision: pluginRev,
          config_revision: configRev,
          enabled: true,
          lifecycle: "enabled",
        }),
      );
    }
    if (pathname === "/api/v1/plugins/cm.checkin/ui" && method === "GET") {
      return new Response(JSON.stringify({ ok: false, error: { code: "not_found", message: "no ui" } }), {
        status: 404,
        headers: { "Content-Type": "application/json" },
      });
    }
    if (
      pathname === "/api/v1/sites" ||
      pathname === "/api/v1/downloaders" ||
      pathname === "/api/v1/plugins/cm.checkin/tasks"
    ) {
      return jsonResp([]);
    }
    if (pathname === "/api/v1/ui/preferences") {
      return jsonResp({});
    }
    if (pathname === "/api/v1/plugins/cm.checkin/disable" && method === "POST") {
      pluginRev += 1;
      return jsonResp({ operation_id: "op-dis-cfg", state: "succeeded" }, 202);
    }
    if (pathname === "/api/v1/plugins/cm.checkin/config" && method === "PUT") {
      if (saveMode === "invalid-400") {
        return new Response(
          JSON.stringify({ ok: false, error: { code: "plugin.config_invalid", message: "地址格式不被允许" } }),
          { status: 400, headers: { "Content-Type": "application/json" } },
        );
      }
      pluginRev += 1;
      configRev += 1;
      secretConfigured = true;
      const parsed = JSON.parse(String(init?.body ?? "{}"));
      return jsonResp({
        plugin_id: "cm.checkin",
        revision: pluginRev,
        config_revision: configRev,
        schema_revision: "schema-1",
        values: parsed.values,
        secrets: { api_key: { configured: true } },
      });
    }
    if (pathname === "/api/v1/plugins/cm.checkin/enable" && method === "POST") {
      if (saveMode === "restart-fail") {
        return jsonResp({ operation_id: "op-en-cfg-fail", state: "failed", error: "WASM restart crash" }, 202);
      }
      pluginRev += 1;
      return jsonResp({ operation_id: "op-en-cfg-ok", state: "succeeded" }, 202);
    }
    throw new Error(`Unexpected fetch ${method} ${url}`);
  }) as typeof fetch;

  function HostHarness() {
    const [reloadKey, setReloadKey] = React.useState(0);
    return (
      <MemoryRouter initialEntries={["/plugin-apps/cm.checkin"]}>
        <FeedbackProvider>
          <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "cfg-1" }}>
            <UiPrefsProvider>
              <PluginConfigHost
                pluginId="cm.checkin"
                reloadKey={reloadKey}
                pluginEditable={true}
                pluginRunning={true}
                credentialBound={false}
                onSaved={() => setReloadKey((k) => k + 1)}
              />
            </UiPrefsProvider>
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>
    );
  }

  try {
    render(<HostHarness />);
    const endpointInput = (await screen.findByDisplayValue("https://old.example.test")) as HTMLInputElement;

    // 1. Edit field & submit -> 400 validation error bumps revision (disable+enable) and triggers reloadKey
    fireEvent.change(endpointInput, { target: { value: "https://unsaved-edit.example.test" } });
    fireEvent.click(screen.getByRole("button", { name: "保存配置" }));

    await waitFor(() => assert.ok(screen.getByText("地址格式不被允许")));
    // Unsaved edit MUST still be in the input after reloadKey refresh (config_revision unchanged)
    assert.equal(endpointInput.value, "https://unsaved-edit.example.test");

    // 2. Replace secret & submit -> PUT succeeds, restart fails (PluginConfigRestartError)
    saveMode = "restart-fail";
    fireEvent.change(screen.getByLabelText("api_key 操作"), { target: { value: "replace" } });
    const secretInput = (await screen.findByLabelText("api_key 新密钥")) as HTMLInputElement;
    fireEvent.change(secretInput, { target: { value: "super-secret-plaintext" } });
    fireEvent.click(screen.getByRole("button", { name: "保存配置" }));

    await waitFor(() => assert.ok(screen.getByText(/配置已保存，但插件重新启动失败/)));
    // Secret action reset to "keep" and plaintext input cleared/hidden
    assert.equal((screen.getByLabelText("api_key 操作") as HTMLSelectElement).value, "keep");
    assert.equal(screen.queryByLabelText("api_key 新密钥"), null);
    // Error shown once in inline alert, NOT double-toasted
    assert.equal(screen.getAllByText(/配置已保存，但插件重新启动失败/).length, 1);
  } finally {
    cleanup();
    globalThis.fetch = origFetch;
  }
});
