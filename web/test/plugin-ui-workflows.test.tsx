import "./plugin-ui-env";

import assert from "node:assert/strict";
import test, { type TestContext } from "node:test";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import React from "react";
import { MemoryRouter } from "react-router-dom";

import { FeedbackProvider } from "../components/feedback";
import { renderConfig, submitConfig } from "./plugin-ui-config-harness";
import { jsonResp, liveServer, task } from "./plugin-ui-live-server";
import { PluginDetailView } from "../components/plugins/PluginDetailView";
import { Sidebar } from "../components/sidebar";
import type { SessionView } from "../lib/api/auth";
import {
  enablePluginAndTasks,
  PluginConfigRestartError,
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
  assert.deepEqual(result.tasks, server.tasks.map(({ id, binding_id, definition_revision }) => ({
    task_id: id, binding_id, definition_revision,
  })), "the snapshot advances to this save’s confirmed restored revisions");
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

test("verified federated config rollback advances the generation for retry", async (t) => {
  const server = liveServer(t);
  const baseline = {
    revision: server.detail.revision,
    generation: server.detail.generation,
    tasks: server.tasks.map(({ id, binding_id, definition_revision }) => ({
      task_id: id, binding_id, definition_revision,
    })),
  };
  const save = (name: string) => savePluginConfigLive(
    "cm.checkin", { schema_revision: "schema-1", values: { name } },
    {
      expectedRevision: baseline.revision,
      expectedTasks: baseline.tasks,
      isRunning: true,
      attribution: { packageHash: server.detail.package_hash, generation: baseline.generation },
      onRolledBack: (next) => Object.assign(baseline, next),
    },
  );
  server.validationError = "无效配置项";
  await assert.rejects(save("invalid"), /无效配置项/);
  assert.equal(server.detail.enabled, true);
  assert.equal(baseline.generation, server.detail.generation);
  server.validationError = "";
  await save("corrected");
  assert.equal(server.values.name, "corrected");
});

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

test("PluginConfigHost preserves unsaved edits on 400 validation error and reports PluginConfigRestartError without double-toasting", async (t) => {
  const { server, onSaved } = renderConfig(t);
  const nameInput = (await screen.findByDisplayValue("original")) as HTMLInputElement;
  server.validationError = "地址格式不被允许";
  fireEvent.change(nameInput, { target: { value: "draft" } });
  submitConfig();
  await screen.findByText("地址格式不被允许");
  assert.equal(nameInput.value, "draft");

  await waitFor(() => assert.equal(onSaved.mock.callCount(), 1));
  await waitFor(() => assert.equal((screen.getByRole("button", { name: "保存配置" }) as HTMLButtonElement).disabled, false));
  server.validationError = "";
  server.failEnable = true;
  submitConfig();
  await screen.findByText(/配置已保存，但插件重新启动失败/);
  assert.equal(screen.getAllByText(/配置已保存，但插件重新启动失败/).length, 1);
});

test("PluginConfigHost does not claim live activation when restart cannot be verified without enabled tasks", async (t) => {
  const { server, onSaved } = renderConfig(t);
  const nameInput = (await screen.findByDisplayValue("original")) as HTMLInputElement;
  server.tasks[0].enabled = false;
  server.failPostEnableReads = 1;
  fireEvent.change(nameInput, { target: { value: "draft" } });
  submitConfig();
  await screen.findByText(/配置已保存，但无法确认插件重新启动后的状态/);
  assert.equal(screen.queryByText("配置已保存并自动生效"), null);
  assert.equal(server.values.name, "draft");
  assert.deepEqual(server.writes, ["/disable", "/config", "/enable"]);
  await waitFor(() => assert.equal(onSaved.mock.callCount(), 1));
  await waitFor(() => assert.equal((screen.getByRole("button", { name: "保存配置" }) as HTMLButtonElement).disabled, false));
  fireEvent.change(screen.getByDisplayValue("draft"), { target: { value: "next draft" } });
  submitConfig();
  await screen.findByText("配置已保存并自动生效");
  assert.equal(server.values.name, "next draft");
});

test("Round 39 PluginConfigHost refuses to adopt a task edit made after opening a draft", async (t) => {
  const { server, onSaved } = renderConfig(t, (setup) => { setup.values.interval_secs = 600; });
  const input = (await screen.findByDisplayValue("original")) as HTMLInputElement;
  fireEvent.change(input, { target: { value: "draft" } });
  server.tasks[0].schedule.interval_secs = 3600;
  server.tasks[0].definition_revision += 1;
  submitConfig();
  await waitFor(() => assert.ok(screen.queryAllByText(/任务.*已变更/).length > 0 || server.writes.length !== 0));
  assert.equal(server.tasks[0].schedule.interval_secs, 3600, "an old config draft may not overwrite the newer task interval");
  assert.deepEqual(server.writes, []);
  assert.equal(server.values.name, "original");
  assert.equal(input.value, "draft");
  assert.equal(onSaved.mock.callCount(), 0);
});

test("Round 31 PluginConfigHost retains a stale draft without reloading", async (t) => {
  const { server, onSaved } = renderConfig(t);
  const nameInput = (await screen.findByDisplayValue("original")) as HTMLInputElement;
  fireEvent.change(nameInput, { target: { value: "draft" } });
  server.detail.revision += 5;
  server.detail.config_revision += 1;
  server.values.name = "other";
  submitConfig();
  assert.ok((await screen.findAllByText(/冲突|已变更/)).length > 0);
  assert.ok(await screen.findByRole("button", { name: "放弃草稿并重新加载" }));
  assert.equal(onSaved.mock.callCount(), 0);
  assert.equal(nameInput.value, "draft");
  assert.equal(server.values.name, "other");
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

test("Round 31 PluginConfigHost shows incomplete recovery without a success toast", async (t) => {
  const { server } = renderConfig(t);
  const nameInput = (await screen.findByDisplayValue("original")) as HTMLInputElement;
  fireEvent.change(nameInput, { target: { value: "draft" } });
  server.taskReadFailure = "after";
  submitConfig();
  await screen.findByText(/配置已保存.*任务.*check-in/);
  assert.equal(screen.queryByText("配置已保存并自动生效"), null);
  assert.equal(nameInput.value, "draft");
  assert.equal(server.values.name, "draft");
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
    { expectedRevision: 10, isRunning: false, expectedTasks: server.tasks.map((item) => ({
      task_id: item.id, binding_id: item.binding_id, definition_revision: item.definition_revision,
    })) },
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

for (const at of ["afterEnable"] as const) {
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

function disabledWithTasks(t: TestContext) {
  const server = liveServer(t);
  Object.assign(server.detail, { revision: 15, enabled: false, lifecycle: "disabled" });
  server.tasks = [task("check-in", false), task("verify", false, null)];
  return server;
}

test("Round 32 partial task enable reports failure IDs but still enables independent tasks", async (t) => {
  const server = disabledWithTasks(t);
  server.failedTask = "check-in";
  await assert.rejects(enablePluginAndTasks("cm.checkin", 15), (err: Error & {
    stage: string; pendingTaskIds: string[];
  }) => {
    assert.equal(err.name, "PluginTaskEnableError");
    assert.match(err.message, /插件已启用，任务未全部启动.*check-in/);
    assert.equal(err.stage, "update");
    assert.deepEqual(err.pendingTaskIds, ["check-in"]);
    return true;
  });
  assert.equal(server.detail.enabled, true);
  assert.deepEqual(server.tasks.map((item) => item.enabled), [false, true]);
  assert.deepEqual(server.tasks[1].schedule, { interval_secs: null });
  assert.deepEqual(server.tasks[1].config, { region: "before" });
  assert.ok(server.changedEvents > 0);
});

test("Round 32 partial task enable reads every page and leaves enabled bindings untouched", async (t) => {
  const server = disabledWithTasks(t);
  server.pageSize = 1;
  server.tasks.unshift(task("running", true, 120));
  await enablePluginAndTasks("cm.checkin", '"15"');
  assert.deepEqual(server.tasks.map((item) => item.enabled), [true, true, true]);
  assert.deepEqual(server.tasks[0], task("running", true, 120));
});

for (const problem of ["next-page", "truncated", "replacement", "new generation"] as const) {
  test("Round 32 partial task enable cannot confirm current task list: " + problem, async (t) => {
    const server = disabledWithTasks(t);
    server.pageSize = 1;
    if (problem === "next-page") server.taskReadFailure = problem;
    if (problem === "truncated") server.truncateSnapshot = true;
    if (problem === "replacement") server.afterEnable = () => { server.detail.package_hash = "replacement"; };
    if (problem === "new generation") server.afterEnable = () => {
      server.detail.generation += 2;
      server.detail.revision += 4;
    };
    await assert.rejects(enablePluginAndTasks("cm.checkin", 15), (err: Error & { stage: string }) => {
      assert.equal(err.name, "PluginTaskEnableError");
      assert.equal(err.stage, "list");
      assert.match(err.message, /插件已启用，任务未全部启动.*列表/);
      return true;
    });
    assert.deepEqual(server.tasks.map((item) => item.enabled), [false, false]);
    assert.ok(server.changedEvents > 0);
  });
}

test("Round 32 partial task enable never overwrites a replacement binding", async (t) => {
  const server = disabledWithTasks(t);
  server.beforeRestore = () => { server.tasks[0].binding_id = "other-binding"; };
  await assert.rejects(enablePluginAndTasks("cm.checkin", 15), /check-in/);
  assert.deepEqual(server.tasks.map((item) => item.enabled), [false, true]);
});

test("Round 32 partial task enable succeeds with an empty list", async (t) => {
  const server = disabledWithTasks(t);
  server.tasks = [];
  await enablePluginAndTasks("cm.checkin", 15);
  assert.equal(server.detail.enabled, true);
  assert.ok(server.changedEvents > 0);
});

for (const reason of ["pending", "unreadable", "revision", "binding"] as const) {
  test("Round 32 activation requires a confirmed task projection: " + reason, async (t) => {
    const server = disabledWithTasks(t);
    server.pageSize = 1;
    if (reason === "pending") server.projectionPendingTask = "check-in";
    if (reason === "unreadable") server.taskReadFailure = "projection";
    server.afterRestore = (id) => {
      if (id !== "check-in") return;
      if (reason === "revision") server.tasks[0].definition_revision++;
      if (reason === "binding") server.tasks[0].binding_id = "replacement";
    };
    await assert.rejects(enablePluginAndTasks("cm.checkin", 15), (err: Error & {
      stage: string; pendingTaskIds: string[];
    }) => {
      assert.equal(err.name, "PluginTaskEnableError");
      assert.equal(err.stage, "update");
      assert.deepEqual(err.pendingTaskIds, reason === "unreadable" ? ["check-in", "verify"] : ["check-in"]);
      return true;
    });
    assert.equal(server.detail.enabled, true);
    assert.deepEqual(server.tasks.map((item) => item.enabled), [true, true]);
    assert.equal(server.tasks[1].schedule.interval_secs, null);
  });
}

test("Round 32 activation accepts acknowledged manual-only projection without a queued Job", async (t) => {
  const server = disabledWithTasks(t);
  server.tasks = [task("manual", false, null)];
  await enablePluginAndTasks("cm.checkin", 15);
  assert.equal(server.tasks[0].enabled, true);
  assert.equal(server.tasks[0].last_job, null);
  assert.equal(server.tasks[0].next_run_after, null);
});

test("Round 32 config save remains durable when its restored task projection is pending", async (t) => {
  const server = liveServer(t);
  server.projectionPendingTask = "check-in";
  await assert.rejects(saveDraft(), (err) => {
    assert.ok(err instanceof PluginConfigRestartError);
    assert.ok(err.configSaved);
    assert.deepEqual(err.pendingTaskIds, ["check-in"]);
    return true;
  });
  assert.equal(server.detail.enabled, true);
  assert.equal(server.tasks[0].enabled, true);
  assert.equal(server.values.name, "draft");
});

test("Round 32 a single-task toggle confirms only that its setting was saved", async (t) => {
  const server = liveServer(t);
  server.tasks = [task("check-in", false)];
  server.projectionPendingTask = "check-in";
  t.after(() => cleanup());
  render(
    <MemoryRouter initialEntries={["/settings/plugins/cm.checkin?tab=tasks"]}>
      <FeedbackProvider>
        <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "task-toggle" }}>
          <PluginDetailView pluginId="cm.checkin" />
        </SessionProvider>
      </FeedbackProvider>
    </MemoryRouter>,
  );
  fireEvent.click(await screen.findByRole("button", { name: "启用" }));
  assert.ok(await screen.findByText("任务启用设置已保存：check-in"));
  assert.ok(!screen.queryByText(/已启用任务 check-in/));
  assert.equal(server.tasks[0].enabled, true);
  assert.equal(server.tasks[0].projection_pending, true);
});

test("Round 35 live save restores manual check-in with an explicit null interval", async (t) => {
  const server = liveServer(t);
  server.tasks[0] = task("check-in", true, null);
  await saveDraft();
  assert.deepEqual(server.writes, ["/disable", "/config", "/enable", "/tasks/check-in/update"]);
  assert.equal(server.tasks[0].enabled, true);
  assert.deepEqual(server.tasks[0].schedule, { interval_secs: null });
});

test("Round 35 live save refuses to enable an unexpectedly scheduled manual binding", async (t) => {
  const server = liveServer(t);
  server.tasks[0] = task("check-in", true, null);
  server.simulateManualScheduleRegression = true;
  await assert.rejects(saveDraft(), (error) => {
    assert.ok(error instanceof PluginConfigRestartError);
    assert.deepEqual(error.pendingTaskIds, ["check-in"]);
    assert.equal(error.configSaved, true);
    return true;
  });
  assert.deepEqual(server.writes, ["/disable", "/config", "/enable"]);
  assert.equal(server.tasks[0].enabled, false);
});
