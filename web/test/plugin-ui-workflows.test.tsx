import "./plugin-ui-env";

import assert from "node:assert/strict";
import test, { type TestContext } from "node:test";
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
import type { PluginSummaryView } from "../lib/api/plugins";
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

function task(id: string, enabled = true, interval: number | null = 3600) {
  return {
    id,
    binding_id: "binding-" + id,
    plugin_id: "cm.checkin",
    definition_revision: 1,
    enabled,
    schedule: { interval_secs: interval },
    config: { region: "before" },
    last_job: null,
    next_run_after: null,
    ownership_summary: "",
  };
}

function liveServer(t: TestContext) {
  const server = {
    detail: makeDetail(),
    values: { name: "original" },
    secretConfigured: false,
    tasks: [task("check-in"), task("disabled", false)],
    pageSize: 50,
    truncateSnapshot: false,
    taskReadFailure: "" as "" | "before" | "after",
    failedTask: "",
    failDisabledReads: 0,
    failEnable: false,
    validationError: "",
    beforeDisable: () => {},
    afterDisable: () => {},
    beforePut: () => {},
    beforeRestore: () => {},
    afterEnable: () => {},
    writes: [] as string[],
    putHeaders: new Headers(),
    enableRevision: null as string | null,
    changedEvents: 0,
  };
  const { detail } = server;
  const config = (task_revision_change?: {
    task_id: string; binding_id: string; previous_definition_revision: number; definition_revision: number;
  }) => jsonResp({
    plugin_id: detail.id,
    revision: detail.revision,
    config_revision: detail.config_revision,
    schema_revision: "schema-1",
    values: server.values,
    task_revision_change,
    secrets: { api_key: { configured: server.secretConfigured } },
  });
  const error = (status: number, message: string) => Response.json(
    { ok: false, error: { code: "plugin.error", message } }, { status },
  );
  const op = (id: string) => jsonResp({ operation_id: id, state: "succeeded" }, 202);
  const origFetch = globalThis.fetch;
  const onChanged = () => { server.changedEvents += 1; };
  window.addEventListener(PLUGINS_CHANGED_EVENT, onChanged);
  t.after(() => {
    globalThis.fetch = origFetch;
    window.removeEventListener(PLUGINS_CHANGED_EVENT, onChanged);
  });
  globalThis.fetch = (async (input, init) => {
    const url = new URL(input instanceof Request ? input.url : input.toString(), "http://localhost");
    const path = url.pathname.replace("/api/v1/plugins/cm.checkin", "");
    const method = init?.method ?? "GET";
    if (method === "GET") {
      if (!path) {
        if (!detail.enabled && server.failDisabledReads > 0) {
          server.failDisabledReads -= 1;
          return error(503, "读取插件状态超时");
        }
        return jsonResp({ ...detail, task_count: server.tasks.length });
      }
      if (path === "/config") return config();
      if (path === "/config-schema") return jsonResp({
        plugin_id: detail.id,
        schema_revision: "schema-1",
        schema: { type: "object", properties: {
          name: { type: "string", title: "名称" },
          api_key: { type: "string", title: "API 密钥", writeOnly: true },
        } },
      });
      if (path === "/tasks") {
        const phase = server.writes.includes("/enable") ? "after" : "before";
        if (server.taskReadFailure === phase) return error(503, "任务列表暂不可用");
        if (server.truncateSnapshot) return Response.json({ ok: true, data: [], next_cursor: null });
        const cursor = url.searchParams.get("cursor");
        const start = server.tasks.findIndex((item) => item.id === cursor) + 1;
        const page = server.tasks.slice(start, start + server.pageSize);
        return Response.json({ ok: true, data: page,
          next_cursor: start + page.length < server.tasks.length ? page.at(-1)?.id : null });
      }
      if (path === "/ui") return error(404, "no ui");
      if (path === "/api/v1/sites" || path === "/api/v1/downloaders") return jsonResp([]);
      if (path === "/api/v1/ui/preferences") return jsonResp({});
    }
    const headers = new Headers(init?.headers);
    const ifMatch = headers.get("If-Match");
    const body = JSON.parse(String(init?.body ?? "{}"));
    server.writes.push(path);
    if (method === "POST" && path.startsWith("/tasks/")) {
      const target = server.tasks.find((item) => path === "/tasks/" + item.id + "/update");
      if (!target || !detail.enabled) return error(400, "任务不可用");
      server.beforeRestore();
      const fence = body.restore_precondition;
      if (fence && (fence.binding_id !== target.binding_id || fence.generation !== detail.generation))
        return error(409, "任务身份已变更");
      if (ifMatch !== '"' + target.definition_revision + '"') return error(409, "任务已变更");
      if (target.id === server.failedTask) return error(503, "恢复失败");
      Object.assign(target, { enabled: body.enabled, config: body.config, schedule: body.schedule, definition_revision: target.definition_revision + 1 });
      return op("restore-" + target.id);
    }
    if (path === "/config") server.beforePut();
    if (ifMatch !== '"' + detail.revision + '"') return error(409, "插件状态已变更");
    if (method === "PUT" && path === "/config") {
      server.putHeaders = headers;
      if (detail.enabled) return error(409, "插件未停用");
      if (server.validationError) return error(400, server.validationError);
      server.values = body.values;
      if (body.secrets?.api_key?.action === "replace") server.secretConfigured = true;
      detail.revision += 1;
      detail.config_revision += 1;
      const checkIn = server.tasks.find(({ id }) => id === "check-in");
      if (checkIn && body.values.interval_secs && checkIn.schedule.interval_secs !== body.values.interval_secs) {
        const previous = checkIn.definition_revision++;
        checkIn.schedule.interval_secs = body.values.interval_secs;
        return config({
          task_id: checkIn.id, binding_id: checkIn.binding_id,
          previous_definition_revision: previous, definition_revision: checkIn.definition_revision,
        });
      }
      return config();
    }
    if (method === "POST" && (path === "/disable" || path === "/enable")) {
      if (path === "/disable") {
        server.beforeDisable();
        const expected = body.expected_tasks;
        const matches = !expected || expected.length === server.tasks.length && server.tasks.every(
          (item) => expected.some((row: { task_id: string; binding_id: string; definition_revision: number }) =>
            row.task_id === item.id && row.binding_id === item.binding_id && row.definition_revision === item.definition_revision),
        );
        if (!matches) return error(409, "插件任务已变更");
      }
      // Both begin and finalize advance the plugin revision. Only begin bumps generation.
      detail.revision += 2;
      detail.generation += 1;
      if (path === "/disable") {
        detail.enabled = false;
        detail.lifecycle = "disabled";
        for (const item of server.tasks) {
          item.enabled = false;
          item.definition_revision += 1;
        }
        server.afterDisable();
      } else {
        server.enableRevision = ifMatch;
        if (server.failEnable) {
          return jsonResp({ operation_id: "en-fail", state: "failed", error: "WASM boom" }, 202);
        }
        detail.enabled = true;
        detail.lifecycle = "enabled";
        server.afterEnable();
      }
      return op(path);
    }
    throw new Error("Unexpected fetch: " + method + " " + url.pathname);
  }) as typeof fetch;
  return server;
}

function saveDraft(expectedRevision: number | string = 10) {
  return savePluginConfigLive(
    "cm.checkin",
    { schema_revision: "schema-1", values: { name: "draft", interval_secs: 600 } },
    { expectedRevision, isRunning: true, attribution: { packageHash: "pkg-hash-1", generation: 5 } },
  );
}

test("savePluginConfigLive happy path refreshes generation attribution, restores only previously enabled tasks, returns post-enable revision, and notifies", async (t) => {
  const server = liveServer(t);
  server.tasks[0].config = { region: "preserve" };
  const result = await saveDraft("10");
  assert.equal(server.putHeaders.get("X-Plugin-Package"), "pkg-hash-1");
  assert.equal(server.putHeaders.get("X-Plugin-Generation"), "6");
  assert.equal(server.putHeaders.get("If-Match"), '"12"');
  assert.deepEqual(server.writes, ["/disable", "/config", "/enable", "/tasks/check-in/update"]);
  assert.equal(server.tasks[0].enabled, true);
  assert.equal(server.tasks[0].schedule.interval_secs, 600);
  assert.deepEqual(server.tasks[0].config, { region: "preserve" });
  assert.equal(server.tasks[1].enabled, false);
  assert.equal(result.revision, 15);
  assert.equal(server.changedEvents, 1);
});

test("savePluginConfigLive re-enables and notifies when config save fails, and throws PluginConfigRestartError when restart fails", async (t) => {
  const server = liveServer(t);
  server.validationError = "无效配置项";
  await assert.rejects(saveDraft(), /无效配置项/);
  assert.equal(server.detail.enabled, true);
  assert.equal(server.tasks[0].enabled, true);
  assert.equal(server.changedEvents, 1);
  server.failEnable = true;
  server.validationError = "";
  await assert.rejects(savePluginConfigLive("cm.checkin",
    { schema_revision: "schema-1", values: { name: "ok" } },
    { expectedRevision: server.detail.revision, isRunning: true },
  ), (err) => {
    assert.ok(err instanceof PluginConfigRestartError);
    assert.match(err.message, /配置已保存，但插件重新启动失败/);
    assert.equal(err.savedConfig?.revision, 17);
    assert.equal(err.stage, "enable");
    assert.deepEqual(err.pendingTaskIds, ["check-in"]);
    return true;
  });
  assert.equal(server.changedEvents, 2);
});

function assertConflict(error: unknown) {
  assert.ok(error instanceof HttpError);
  assert.equal(error.status, 409);
  assert.match(error.message, /冲突|已变更/);
  return true;
}

test("Round 31 stale live draft never disables or writes over a newer version", async (t) => {
  const server = liveServer(t);
  server.values.name = "other";
  server.detail.revision = 15;
  server.detail.config_revision += 1;
  await assert.rejects(saveDraft(), assertConflict);
  server.detail.enabled = false;
  server.detail.lifecycle = "disabled";
  await assert.rejects(saveDraft(), assertConflict);
  assert.deepEqual(server.writes, []);
  assert.equal(server.values.name, "other");
});

test("Round 31 stale federation generation cannot be refreshed into a live save", async (t) => {
  const server = liveServer(t);
  server.detail.generation += 1;
  await assert.rejects(saveDraft(), assertConflict);
  assert.deepEqual(server.writes, []);
});

for (const change of ["config", "package", "generation", "active", "revision", "before-put"]) {
  test("Round 31 edit during drain: " + change, async (t) => {
    const server = liveServer(t);
    server.afterDisable = () => {
      if (change === "config") {
        server.values.name = "other";
        server.detail.config_revision += 1;
        server.detail.revision += 1;
      }
      if (change === "package") server.detail.package_hash = "replacement";
      if (change === "generation") server.detail.generation += 2;
      if (change === "active") Object.assign(server.detail, { active_operation_id: "upgrade" });
      if (change === "revision") server.detail.revision += 1;
    };
    if (change === "before-put") {
      server.beforePut = () => {
        server.detail.revision += 1;
        server.detail.config_revision += 1;
        server.values.name = "other";
      };
    }
    await assert.rejects(saveDraft(), assertConflict);
    assert.deepEqual(server.writes, change === "before-put" ? ["/disable", "/config"] : ["/disable"]);
    assert.equal(server.values.name, ["config", "before-put"].includes(change) ? "other" : "original");
    assert.equal(server.detail.enabled, false);
  });
}

test("Round 31 a later config cannot be spliced into a saved snapshot", async (t) => {
  const server = liveServer(t);
  server.tasks = [];
  server.afterEnable = () => {
    server.detail.revision += 5;
    server.detail.generation += 2;
    server.detail.config_revision += 1;
    server.values.name = "other";
  };
  await assert.rejects(saveDraft(), assertConflict);
  assert.equal(server.values.name, "other");
});

test("Round 31 no re-enable revision is guessed on consecutive read failures", async (t) => {
  const server = liveServer(t);
  server.failDisabledReads = 2;
  await assert.rejects(saveDraft(), /读取插件状态超时/);
  assert.deepEqual(server.writes, ["/disable"]);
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

test("savePluginConfigLive recovers when post-disable getPluginDetail fails and reports restart failure when both save and restart fail", async (t) => {
  const server = liveServer(t);
  server.failDisabledReads = 1;
  await assert.rejects(saveDraft(), /读取插件状态超时/);
  assert.equal(server.detail.enabled, true);
  assert.equal(server.tasks[0].enabled, true);
  assert.equal(server.enableRevision, '"12"');

  server.failDisabledReads = 1;
  server.failEnable = true;
  await assert.rejects(savePluginConfigLive("cm.checkin",
    { schema_revision: "schema-1", values: { name: "retry" } },
    { expectedRevision: server.detail.revision, isRunning: true },
  ), (err: unknown) => {
    assert.ok(err instanceof Error);
    assert.match(err.message, /读取插件状态超时/);
    assert.match(err.message, /未能自动重新启动/);
    assert.match(err.message, /WASM boom/);
    return true;
  });
  assert.equal(server.enableRevision, '"16"');
});

function renderConfig(t: TestContext) {
  const server = liveServer(t);
  const onSaved = t.mock.fn();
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
                onSaved={() => {
                  onSaved();
                  setReloadKey((k) => k + 1);
                }}
              />
            </UiPrefsProvider>
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>
    );
  }
  render(<HostHarness />);
  t.after(cleanup);
  return { server, onSaved };
}

async function replaceSecret() {
  fireEvent.change(screen.getByLabelText("api_key 操作"), { target: { value: "replace" } });
  fireEvent.change(await screen.findByLabelText("api_key 新密钥"), { target: { value: "fake-private-input" } });
}

function submitConfig() {
  fireEvent.click(screen.getByRole("button", { name: "保存配置" }));
}

test("PluginConfigHost preserves unsaved edits on 400 validation error and clears secret fields on PluginConfigRestartError without double-toasting", async (t) => {
  const { server } = renderConfig(t);
  const nameInput = (await screen.findByDisplayValue("original")) as HTMLInputElement;
  server.validationError = "地址格式不被允许";
  fireEvent.change(nameInput, { target: { value: "draft" } });
  submitConfig();
  await screen.findByText("地址格式不被允许");
  assert.equal(nameInput.value, "draft");

  server.validationError = "";
  server.failEnable = true;
  await replaceSecret();
  submitConfig();
  await screen.findByText(/配置已保存，但插件重新启动失败/);
  assert.equal((screen.getByLabelText("api_key 操作") as HTMLSelectElement).value, "keep");
  assert.equal(screen.queryByLabelText("api_key 新密钥"), null);
  assert.equal(screen.getAllByText(/配置已保存，但插件重新启动失败/).length, 1);
});

test("Round 31 PluginConfigHost retains a stale draft without reloading or echoing a secret", async (t) => {
  const { server, onSaved } = renderConfig(t);
  const nameInput = (await screen.findByDisplayValue("original")) as HTMLInputElement;
  fireEvent.change(nameInput, { target: { value: "draft" } });
  await replaceSecret();
  server.detail.revision += 5;
  server.detail.config_revision += 1;
  server.values.name = "other";
  submitConfig();
  await screen.findByText(/冲突|已变更/);
  assert.equal(onSaved.mock.callCount(), 0);
  assert.equal(nameInput.value, "draft");
  assert.equal(screen.queryByLabelText("api_key 新密钥"), null);
  assert.equal(screen.queryByText(/fake-private-input/), null);
  assert.equal(server.values.name, "other");
  assert.equal(server.secretConfigured, false);
});

test("Round 31 task snapshot unavailable leaves enabled tasks and plugin untouched", async (t) => {
  const server = liveServer(t);
  server.taskReadFailure = "before";
  await assert.rejects(saveDraft(), /任务列表暂不可用/);
  assert.equal(server.detail.enabled, true);
  assert.equal(server.tasks[0].enabled, true);
  assert.equal(server.values.name, "original");
  assert.deepEqual(server.writes, []);
});

for (const reason of ["unavailable", "missing", "replaced"]) {
  test("Round 31 task recovery " + reason + " preserves the committed public config", async (t) => {
    const server = liveServer(t);
    if (reason === "unavailable") server.taskReadFailure = "after";
    server.afterEnable = () => {
      if (reason === "missing") server.tasks.shift();
      if (reason === "replaced") server.tasks[0].binding_id = "another-binding";
    };
    await assert.rejects(saveDraft(), (err) => {
      assert.ok(err instanceof PluginConfigRestartError);
      assert.equal(err.stage, "restore-tasks");
      assert.deepEqual(err.pendingTaskIds, ["check-in"]);
      assert.equal(err.savedConfig?.values.name, "draft");
      assert.match(err.message, /配置已保存.*任务.*check-in/);
      return true;
    });
    assert.equal(server.detail.enabled, true);
    assert.ok(server.tasks.every((item) => !item.enabled));
  });
}

test("Round 31 task recovery continues after one failure, tracks all pages and skips enabled tasks", async (t) => {
  const server = liveServer(t);
  server.pageSize = 1;
  server.tasks.push(task("second"), task("third"), task("unchanged"));
  server.failedTask = "second";
  server.afterEnable = () => { server.tasks[4].enabled = true; server.tasks[4].definition_revision += 1; };
  await assert.rejects(saveDraft(), (err) => {
    assert.ok(err instanceof PluginConfigRestartError);
    assert.equal(err.stage, "restore-tasks");
    assert.deepEqual(err.pendingTaskIds, ["second"]);
    return true;
  });
  assert.deepEqual(server.tasks.map((item) => item.enabled), [true, false, false, true, true]);
  assert.equal(server.tasks[4].definition_revision, 3);
});

test("Round 31 save and task recovery errors do not report a successful save or a failed restart", async (t) => {
  const server = liveServer(t);
  server.validationError = "配置项无效";
  server.failedTask = "check-in";
  await assert.rejects(saveDraft(), (err) => {
    assert.ok(err instanceof Error);
    assert.match(err.message, /配置项无效/);
    assert.match(err.message, /任务.*check-in/);
    assert.doesNotMatch(err.message, /配置已保存|未能自动重新启动/);
    return true;
  });
  assert.equal(server.detail.enabled, true);
  assert.equal(server.tasks[0].enabled, false);
  assert.equal(server.values.name, "original");
});

test("Round 31 live save restores manual-only task bindings without enabling a periodic schedule", async (t) => {
  const server = liveServer(t);
  server.tasks = [task("manual-active", true, null), task("manual-disabled", false, null)];
  const saved = await saveDraft();
  assert.equal(saved.values.name, "draft");
  assert.equal(server.tasks[0].enabled, true);
  assert.equal(server.tasks[0].schedule.interval_secs, null);
  assert.equal(server.tasks[1].enabled, false);
  assert.equal(server.tasks[1].schedule.interval_secs, null);
  assert.ok(server.writes.includes("/tasks/manual-active/update"));
  assert.ok(!server.writes.includes("/tasks/manual-disabled/update"));
});

test("Round 31 truly empty task snapshot does not prevent a live save", async (t) => {
  const server = liveServer(t);
  server.tasks = [];
  const saved = await saveDraft();
  assert.equal(saved.values.name, "draft");
  assert.equal(saved.revision, 15);
  assert.equal(server.detail.enabled, true);
});

test("Round 31 PluginConfigHost shows incomplete recovery without a success toast or secret echo", async (t) => {
  const { server } = renderConfig(t);
  const nameInput = (await screen.findByDisplayValue("original")) as HTMLInputElement;
  fireEvent.change(nameInput, { target: { value: "draft" } });
  await replaceSecret();
  server.taskReadFailure = "after";
  submitConfig();
  await screen.findByText(/配置已保存.*任务.*check-in/);
  assert.equal(screen.queryByText("配置已保存并自动生效"), null);
  assert.equal(screen.queryByLabelText("api_key 新密钥"), null);
  assert.equal(nameInput.value, "draft");
  assert.equal(server.values.name, "draft");
  assert.equal(server.secretConfigured, true);
});

test("Round 31 retrying a failed status read cannot re-enable another administrator's update", async (t) => {
  const server = liveServer(t);
  server.failDisabledReads = 1;
  server.afterDisable = () => {
    server.detail.revision += 1;
    server.detail.config_revision += 1;
    server.values.name = "other";
  };
  await assert.rejects(saveDraft(), assertConflict);
  assert.deepEqual(server.writes, ["/disable"]);
  assert.equal(server.values.name, "other");
});

test("Round 31 a task from a replacement plugin must stay disabled", async (t) => {
  const server = liveServer(t);
  server.afterEnable = () => {
    server.detail.package_hash = "replacement";
    server.detail.generation += 2;
  };
  await assert.rejects(saveDraft(), /已变更|冲突/);
  assert.deepEqual(server.writes, ["/disable", "/config", "/enable"]);
  assert.equal(server.tasks[0].enabled, false);
});

test("Round 31 a disabled plugin still saves with the original CAS and no lifecycle calls", async (t) => {
  const server = liveServer(t);
  server.detail.enabled = false;
  server.detail.lifecycle = "disabled";
  const updated = await savePluginConfigLive(
    "cm.checkin", { schema_revision: "schema-1", values: { name: "offline" } },
    { expectedRevision: 10, isRunning: false },
  );
  assert.equal(updated.values.name, "offline");
  assert.deepEqual(server.writes, ["/config"]);
});

test("Round 31 truncated snapshot is not treated as a plugin with no tasks", async (t) => {
  const server = liveServer(t);
  server.truncateSnapshot = true;
  await assert.rejects(saveDraft(), /任务列表不完整/);
  assert.deepEqual(server.writes, []);
  assert.equal(server.tasks[0].enabled, true);
});


for (const index of [0, 1]) {
  test("Round 31 atomic live save respects concurrent task definition " + index, async (t) => {
    const server = liveServer(t);
    server.pageSize = 1;
    server.beforeDisable = () => {
      server.tasks[index].enabled = index === 1;
      server.tasks[index].definition_revision += 1;
    };
    await assert.rejects(saveDraft(), assertConflict);
    assert.deepEqual(server.writes, ["/disable"]);
    assert.equal(server.detail.enabled, true);
    assert.equal(server.tasks[index].enabled, index === 1);
    assert.equal(server.values.name, "original");
  });
}

for (const at of ["beforePut", "afterEnable"] as const) {
  test("Round 31 atomic live save does not restore over another task edit " + at, async (t) => {
    const server = liveServer(t);
    server[at] = () => {
      server.tasks[0].definition_revision += 1;
      server.tasks[0].config = { region: "changed concurrently" };
    };
    await assert.rejects(saveDraft(), (error) => {
      assert.ok(error instanceof PluginConfigRestartError);
      assert.deepEqual(error.pendingTaskIds, ["check-in"]);
      assert.ok(error.configSaved);
      return true;
    });
    assert.deepEqual(server.writes, ["/disable", "/config", "/enable"]);
    assert.equal(server.tasks[0].enabled, false);
    assert.equal(server.tasks[0].config.region, "changed concurrently");
    assert.equal(server.detail.enabled, true);
  });
}

test("Round 31 restore fences a replacement binding after the final task read", async (t) => {
  const server = liveServer(t);
  server.beforeRestore = () => { server.tasks[0].binding_id = "replacement"; }; // same task ID and revision
  await assert.rejects(saveDraft(), (error) => {
    assert.ok(error instanceof PluginConfigRestartError);
    assert.deepEqual(error.pendingTaskIds, ["check-in"]);
    assert.ok(error.configSaved);
    return true;
  });
  assert.equal(server.tasks[0].binding_id, "replacement");
  assert.equal(server.tasks[0].enabled, false);
  assert.equal(server.detail.enabled, true);
});
