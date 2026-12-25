import "./plugin-ui-env";

import assert from "node:assert/strict";
import test from "node:test";
import React from "react";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import type { PluginSurfaceProps } from "@crawler-media/plugin-ui-sdk";
import { MemoryRouter } from "react-router-dom";

import { FeedbackProvider } from "../components/feedback";
import { PluginDetailView } from "../components/plugins/PluginDetailView";
import { SessionProvider } from "../lib/session";
import { UiPrefsProvider } from "../lib/ui-prefs";
import { renderConfig, submitConfig, WORKFLOW_ADMIN_SESSION } from "./plugin-ui-config-harness";
import { jsonResp, liveServer } from "./plugin-ui-live-server";

test("same_config_reload_keeps_task_snapshot_of_dirty_draft", async (t) => {
  const { server, onSaved, refresh } = renderConfig(t, (setup) => {
    setup.values.interval_secs = 600;
    setup.tasks[0].schedule.interval_secs = 600;
  });
  const input = (await screen.findByDisplayValue("original")) as HTMLInputElement;
  fireEvent.change(input, { target: { value: "draft" } });

  let configReads = 0;
  const wrappedFetch = globalThis.fetch;
  globalThis.fetch = (async (reqInput, init) => {
    const url = new URL(reqInput instanceof Request ? reqInput.url : reqInput.toString(), "http://localhost");
    const res = await wrappedFetch(reqInput, init);
    if ((init?.method ?? "GET") === "GET" && url.pathname === "/api/v1/plugins/cm.checkin/config") {
      configReads += 1;
    }
    return res;
  }) as typeof fetch;

  server.tasks[0].schedule.interval_secs = 3600;
  server.tasks[0].definition_revision += 1;
  refresh();
  await waitFor(() => assert.equal(configReads, 1));
  await new Promise((r) => setTimeout(r, 20));
  submitConfig();
  await waitFor(() => assert.ok(screen.queryAllByText(/已变更/).length > 0 || server.writes.length !== 0));
  assert.equal(server.tasks[0].schedule.interval_secs, 3600);
  assert.deepEqual(server.writes, []);
  assert.equal(input.value, "draft");
  assert.equal(server.values.name, "original");
  assert.equal(onSaved.mock.callCount(), 0);
});

test("repeated refresh and task rebind keep dirty draft baseline until explicit reload", async (t) => {
  const { server, onSaved, refresh } = renderConfig(t, (setup) => {
    setup.values.interval_secs = 600;
    setup.tasks[0].schedule.interval_secs = 600;
  });
  const input = (await screen.findByDisplayValue("original")) as HTMLInputElement;
  fireEvent.change(input, { target: { value: "draft" } });

  let configReads = 0;
  const wrappedFetch = globalThis.fetch;
  globalThis.fetch = (async (reqInput, init) => {
    const url = new URL(reqInput instanceof Request ? reqInput.url : reqInput.toString(), "http://localhost");
    const res = await wrappedFetch(reqInput, init);
    if ((init?.method ?? "GET") === "GET" && url.pathname === "/api/v1/plugins/cm.checkin/config") {
      configReads += 1;
    }
    return res;
  }) as typeof fetch;

  // Same task name & revision, replaced binding_id, plus repeated passive refresh
  server.tasks[0].binding_id = "binding-recreated";
  server.tasks[0].schedule.interval_secs = 1800;
  refresh();
  await waitFor(() => assert.equal(configReads, 1));
  server.tasks[0].schedule.interval_secs = 3600;
  refresh();
  await waitFor(() => assert.equal(configReads, 2));
  await screen.findByText(/已变更/);

  submitConfig();
  await waitFor(() => assert.ok(screen.getByRole("alert")));
  assert.deepEqual(server.writes, []);
  assert.equal(server.tasks[0].schedule.interval_secs, 3600);
  assert.equal(input.value, "draft");
  assert.equal(onSaved.mock.callCount(), 0);

  // Explicit reload discards draft and adopts latest baseline, enabling save
  fireEvent.click(screen.getByRole("button", { name: /放弃草稿并重新加载/ }));
  const reloadedInput = (await screen.findByDisplayValue("original")) as HTMLInputElement;
  fireEvent.change(reloadedInput, { target: { value: "saved-after-reload" } });
  submitConfig();
  await screen.findByText("配置已保存并自动生效");
  assert.equal(server.values.name, "saved-after-reload");
  assert.equal(server.tasks[0].schedule.interval_secs, 3600);
});

test("failed passive refresh keeps dirty input across retry", async (t) => {
  const { server, refresh } = renderConfig(t);
  const input = await screen.findByDisplayValue("original");
  fireEvent.change(input, { target: { value: "draft" } });
  const wrappedFetch = globalThis.fetch;
  let fail = true;
  globalThis.fetch = (async (input, init) => {
    const url = new URL(input instanceof Request ? input.url : input.toString(), "http://localhost");
    if (fail && (init?.method ?? "GET") === "GET" && url.pathname === "/api/v1/plugins/cm.checkin/config") {
      throw new Error("临时连接失败");
    }
    return wrappedFetch(input, init);
  }) as typeof fetch;

  for (const attempt of [1, 2]) {
    await act(async () => refresh());
    await screen.findByText(/临时连接失败/);
    assert.ok(screen.queryByDisplayValue("draft"), `draft retained after failure ${attempt}`);
  }
  fail = false;
  await act(async () => refresh());
  await waitFor(() => assert.ok(!screen.queryByText(/临时连接失败/)));
  assert.ok(screen.queryByDisplayValue("draft"));
  assert.deepEqual(server.writes, []);
});

test("federated editor retains its values and retries a failed live save after rollback", async (t) => {
  let oldController: PluginSurfaceProps["config"];
  function RemoteConfig({ config }: PluginSurfaceProps) {
    if (!config) return null;
    oldController = config;
    return (
      <>
        <input
          aria-label="Remote name"
          value={String(config.values.name ?? "")}
          onChange={(event) => config.onDraftChange({ ...config.values, name: event.target.value })}
        />
        <button type="button" onClick={() => void config.save(config.values).catch(() => {})}>
          Save remote
        </button>
      </>
    );
  }
  const { server, onSaved, newSession, refresh } = renderConfig(t, (server) => {
    server.validationError = "无效配置项";
  }, (server) => ({
    fetchDescriptor: async () => ({
      plugin_id: server.detail.id, plugin_name: server.detail.name, version: "1.0.0",
      generation: server.detail.generation, lifecycle: server.detail.lifecycle, source: "external",
      package_hash: server.detail.package_hash, package_sha256: server.detail.package_hash,
      bundle_sha256: "test", subject_user_id: WORKFLOW_ADMIN_SESSION.id, subject_role: "admin",
      ui_mode: "federation-react", remote_name: "fixture", entry: "worker.js",
      entry_url: "/api/v1/plugin-ui-assets/cm.checkin/pkg/worker.js", asset_base_url: "/api/v1/plugin-ui-assets/cm.checkin/pkg",
      contract: "1.0.0", react: "19.3.0", react_dom: "19.3.0", ui_trusted: true,
      trust: { status: "trusted", revision: 1, granted_at: null, granted_by_user_id: null, revoked_at: null },
      capabilities: [],
      surfaces: [{
        id: "config", kind: "config", expose: "./Config", title: "Config", icon: null,
        location: null, mountable: true, editable: true, required_role: "admin",
      }],
    }),
    fetchContract: async () => ({
      contract: "1.0.0", react: "19.3.0", react_dom: "19.3.0", plugin_ui_sdk: "1.0.0",
      plugin_ui_kit: "1.0.0", federation_runtime_version: "0.10", sdk_methods: [],
    }),
    loadSurface: async () => RemoteConfig,
  }));
  const input = await screen.findByLabelText("Remote name");
  fireEvent.change(input, { target: { value: "invalid" } });
  fireEvent.click(screen.getByRole("button", { name: "Save remote" }));
  await waitFor(() => assert.equal(onSaved.mock.callCount(), 1));
  await screen.findByDisplayValue("invalid");
  assert.equal(server.values.name, "original");
  server.validationError = "";
  fireEvent.change(screen.getByLabelText("Remote name"), { target: { value: "corrected" } });
  fireEvent.click(screen.getByRole("button", { name: "Save remote" }));
  await waitFor(() => assert.equal(server.values.name, "corrected"));
  await waitFor(() => assert.equal(onSaved.mock.callCount(), 2));
  await screen.findByDisplayValue("corrected");

  fireEvent.change(screen.getByLabelText("Remote name"), { target: { value: "old session" } });
  const stale = oldController;
  assert.ok(stale);
  await act(async () => newSession());
  await screen.findByDisplayValue("corrected");
  const writeCount = server.writes.length;
  await stale.save({ name: "should not commit" });
  assert.equal(server.writes.length, writeCount);
  assert.equal(server.values.name, "corrected");

  fireEvent.change(screen.getByLabelText("Remote name"), { target: { value: "discard this" } });
  const discarded = oldController;
  assert.ok(discarded);
  server.values.name = "server update";
  server.detail.revision += 1;
  server.detail.config_revision += 1;
  await act(async () => refresh());
  const reload = await screen.findByRole("button", { name: "放弃草稿并重新加载" });
  fireEvent.click(reload);
  await screen.findByDisplayValue("server update");
  await act(async () => {
    discarded.onDraftChange({ name: "discard this" });
    await discarded.save({ name: "discard this" });
  });
  assert.equal(server.writes.length, writeCount);
  assert.equal(server.values.name, "server update");
  assert.ok(screen.queryByDisplayValue("server update"));
});

test("switching plugin resets dirty draft and adopts new plugin baseline", async (t) => {
  const { server, switchPlugin } = renderConfig(t, (setup) => {
    setup.values.interval_secs = 600;
  });
  const input = (await screen.findByDisplayValue("original")) as HTMLInputElement;
  fireEvent.change(input, { target: { value: "dirty-a" } });

  const otherValues = { name: "plugin-b-name" };
  const otherTasks = [{ id: "sync-b", binding_id: "b-1", plugin_id: "cm.other", definition_revision: 1, enabled: false, projection_pending: false, schedule: { interval_secs: 300 }, config: {}, last_job: null, next_run_after: null, ownership_summary: "" }];
  const wrappedFetch = globalThis.fetch;
  globalThis.fetch = (async (reqInput, init) => {
    const url = new URL(reqInput instanceof Request ? reqInput.url : reqInput.toString(), "http://localhost");
    if (url.pathname.startsWith("/api/v1/plugins/cm.other")) {
      const sub = url.pathname.replace("/api/v1/plugins/cm.other", "");
      if (sub === "/config") {
        return jsonResp({
          plugin_id: "cm.other",
          revision: 2,
          config_revision: 1,
          schema_revision: "schema-b",
          values: otherValues,
          tasks: otherTasks.map(({ id, binding_id, definition_revision }) => ({ task_id: id, binding_id, definition_revision })),
        });
      }
      if (sub === "/config-schema") {
        return jsonResp({
          plugin_id: "cm.other",
          schema_revision: "schema-b",
          schema: { type: "object", properties: { name: { type: "string", title: "名称" } } },
        });
      }
      if (sub === "/ui") {
        return Response.json({ ok: false, error: { code: "plugin.error", message: "no ui" } }, { status: 404 });
      }
    }
    return wrappedFetch(reqInput, init);
  }) as typeof fetch;

  switchPlugin("cm.other");
  const otherInput = (await screen.findByDisplayValue("plugin-b-name")) as HTMLInputElement;
  assert.equal(otherInput.value, "plugin-b-name");
  assert.equal(server.values.name, "original");
});

function renderDetail(t: test.TestContext) {
  const server = liveServer(t);
  t.after(cleanup);
  render(
    <MemoryRouter initialEntries={["/plugin-apps/cm.checkin?tab=config"]}>
      <FeedbackProvider>
        <SessionProvider value={{ session: WORKFLOW_ADMIN_SESSION, setSession: () => {}, loginEpoch: "test" }}>
          <UiPrefsProvider>
            <PluginDetailView pluginId="cm.checkin" />
          </UiPrefsProvider>
        </SessionProvider>
      </FeedbackProvider>
    </MemoryRouter>,
  );
  return server;
}

test("clean_config_tracks_same_page_toggle", async (t) => {
  const server = renderDetail(t);
  await screen.findByDisplayValue("original");
  fireEvent.click(screen.getByRole("button", { name: "高级" }));
  const dialog = within(await screen.findByRole("dialog"));
  fireEvent.click(await dialog.findByRole("button", { name: /定时任务/ }));
  fireEvent.click(await dialog.findByRole("button", { name: "停用" }));
  await dialog.findByText(/已停用.*rev #2/);
  fireEvent.click(dialog.getByText("关闭"));
  assert.equal(server.tasks[0].enabled, false);

  // Give clean config draft reload a moment to complete before editing.
  await waitFor(() => assert.equal(screen.queryByText(/打开草稿后任务已变更/), null));
  fireEvent.change(await screen.findByDisplayValue("original"), { target: { value: "Edited" } });
  submitConfig();
  await waitFor(() => assert.equal(server.values.name, "Edited"));
  assert.equal(server.tasks[0].enabled, false);
});

test("conflict_can_discard_and_reload", async (t) => {
  const { server } = renderConfig(t);
  fireEvent.change(await screen.findByDisplayValue("original"), { target: { value: "Edited" } });
  server.tasks[0].definition_revision += 1;
  submitConfig();
  await screen.findByText(/打开草稿后任务已变更/);
  assert.ok(screen.getByDisplayValue("Edited"));
  fireEvent.click(await screen.findByRole("button", { name: "放弃草稿并重新加载" }));
  assert.ok(await screen.findByDisplayValue("original"));
});

test("dirty_config_keeps_draft_across_same_page_toggle", async (t) => {
  const server = renderDetail(t);
  const input = (await screen.findByDisplayValue("original")) as HTMLInputElement;
  fireEvent.change(input, { target: { value: "MyDirty" } });

  fireEvent.click(screen.getByRole("button", { name: "高级" }));
  const dialog = within(await screen.findByRole("dialog"));
  fireEvent.click(await dialog.findByRole("button", { name: /定时任务/ }));
  fireEvent.click(await dialog.findByRole("button", { name: "停用" }));
  await dialog.findByText(/已停用.*rev #2/);
  fireEvent.click(dialog.getByText("关闭"));

  await screen.findByText(/检测到配置、插件包或任务已变更/);
  assert.equal(input.value, "MyDirty");
  assert.equal(server.tasks[0].enabled, false);
});

test("task_list_reorder_does_not_reload_config", async (t) => {
  const server = renderDetail(t);
  await screen.findByDisplayValue("original");
  let configReads = 0;
  const wrappedFetch = globalThis.fetch;
  globalThis.fetch = (async (reqInput, init) => {
    const url = new URL(reqInput instanceof Request ? reqInput.url : reqInput.toString(), "http://localhost");
    const res = await wrappedFetch(reqInput, init);
    if ((init?.method ?? "GET") === "GET" && url.pathname === "/api/v1/plugins/cm.checkin/config") {
      configReads += 1;
    }
    return res;
  }) as typeof fetch;

  server.tasks.reverse();
  fireEvent.click(screen.getByRole("button", { name: "高级" }));
  const dialog = within(await screen.findByRole("dialog"));
  fireEvent.click(await dialog.findByRole("button", { name: /定时任务/ }));
  fireEvent.click(dialog.getByText("关闭"));
  await new Promise((r) => setTimeout(r, 30));
  assert.equal(configReads, 0);
});

test("same_id_task_rebind_updates_config_snapshot_and_failed_task_read_keeps_it", async (t) => {
  const server = renderDetail(t);
  await screen.findByDisplayValue("original");
  let configReads = 0;
  let failTasks = false;
  const wrappedFetch = globalThis.fetch;
  globalThis.fetch = (async (reqInput, init) => {
    const url = new URL(reqInput instanceof Request ? reqInput.url : reqInput.toString(), "http://localhost");
    if (failTasks && (init?.method ?? "GET") === "GET" && url.pathname === "/api/v1/plugins/cm.checkin/tasks") {
      return Response.json({ ok: false, error: { code: "plugin.error", message: "tasks down" } }, { status: 503 });
    }
    const res = await wrappedFetch(reqInput, init);
    if ((init?.method ?? "GET") === "GET" && url.pathname === "/api/v1/plugins/cm.checkin/config") {
      configReads += 1;
    }
    return res;
  }) as typeof fetch;

  server.tasks[0].binding_id = "binding-rebound";
  fireEvent.click(screen.getByRole("button", { name: "高级" }));
  const dialog = within(await screen.findByRole("dialog"));
  fireEvent.click(await dialog.findByRole("button", { name: /定时任务/ }));
  fireEvent.click(await dialog.findByRole("button", { name: "停用" }));
  await dialog.findByText(/已停用.*rev #2/);
  await waitFor(() => assert.ok(configReads >= 1));
  const readsAfterRebind = configReads;

  // A subsequent failed task read must not clear tasksVersionKey or trigger another reload.
  failTasks = true;
  fireEvent.click((await dialog.findAllByRole("button", { name: "启用" }))[0]);
  await dialog.findByText(/读取插件任务失败/);
  await new Promise((r) => setTimeout(r, 30));
  assert.equal(configReads, readsAfterRebind);
  fireEvent.click(dialog.getByText("关闭"));
  assert.equal(server.tasks[0].binding_id, "binding-rebound");
  assert.equal(server.tasks[0].enabled, true);

  // Re-reading after task recovery refreshes the clean snapshot to the latest revision.
  failTasks = false;
  fireEvent.click(screen.getByRole("button", { name: "高级" }));
  const dialog2 = within(await screen.findByRole("dialog"));
  fireEvent.click(await dialog2.findByRole("button", { name: /定时任务/ }));
  fireEvent.click(await dialog2.findByRole("button", { name: "重试读取任务" }));
  await waitFor(() => assert.ok(configReads > readsAfterRebind));
  fireEvent.click(dialog2.getByText("关闭"));

  fireEvent.change(await screen.findByDisplayValue("original"), { target: { value: "AfterRebind" } });
  submitConfig();
  await waitFor(() => assert.equal(server.values.name, "AfterRebind"));
  assert.equal(server.tasks[0].binding_id, "binding-rebound");
});

test("cross_window_disable_reloads_stopped_baseline", async (t) => {
  const server = renderDetail(t);
  fireEvent.change(await screen.findByDisplayValue("original"), { target: { value: "First" } });
  server.detail.enabled = false;
  server.detail.lifecycle = "disabled";
  server.detail.revision += 2;
  server.detail.generation += 1;
  submitConfig();
  await screen.findByText(/检测到配置、插件包或任务已变更/);
  assert.ok(screen.getByDisplayValue("First"));
  assert.equal(screen.queryByText(/配置已保存/), null);
  fireEvent.click(await screen.findByRole("button", { name: "放弃草稿并重新加载" }));
  fireEvent.change(await screen.findByDisplayValue("original"), { target: { value: "Second" } });
  await waitFor(() => assert.equal(screen.queryByText(/插件运行中，保存配置后会自动重载生效/), null));
  submitConfig();
  await waitFor(() => assert.equal(server.values.name, "Second"));
  assert.equal(server.detail.enabled, false);
  assert.equal(server.detail.lifecycle, "disabled");
});

test("cross_window_enable_reloads_running_baseline", async (t) => {
  const server = liveServer(t);
  server.detail.enabled = false;
  server.detail.lifecycle = "installed-disabled";
  t.after(cleanup);
  render(
    <MemoryRouter initialEntries={["/plugin-apps/cm.checkin?tab=config"]}>
      <FeedbackProvider>
        <SessionProvider value={{ session: WORKFLOW_ADMIN_SESSION, setSession: () => {}, loginEpoch: "test" }}>
          <UiPrefsProvider>
            <PluginDetailView pluginId="cm.checkin" />
          </UiPrefsProvider>
        </SessionProvider>
      </FeedbackProvider>
    </MemoryRouter>,
  );
  fireEvent.change(await screen.findByDisplayValue("original"), { target: { value: "First" } });
  server.detail.enabled = true;
  server.detail.lifecycle = "enabled";
  server.detail.revision += 2;
  server.detail.generation += 1;
  submitConfig();
  await screen.findByText(/检测到配置、插件包或任务已变更/);
  assert.ok(screen.getByDisplayValue("First"));
  assert.equal(screen.queryByText(/插件运行中，保存配置后会自动重载生效/), null);
  fireEvent.click(await screen.findByRole("button", { name: "放弃草稿并重新加载" }));
  await screen.findByText(/插件运行中，保存配置后会自动重载生效/);
  fireEvent.change(await screen.findByDisplayValue("original"), { target: { value: "Second" } });
  submitConfig();
  await waitFor(() => assert.equal(server.values.name, "Second"));
  assert.equal(server.detail.enabled, true);
  assert.ok(server.writes.includes("/disable"), "running baseline save should go through live disable/save/enable");
});

test("late_stale_response_does_not_rollback_newer_draft", async (t) => {
  const { server, refresh } = renderConfig(t);
  const input = await screen.findByDisplayValue("original");
  fireEvent.change(input, { target: { value: "Dirty" } });

  let releaseStale!: (res: Response) => void;
  let staleHit = false;
  const wrappedFetch = globalThis.fetch;
  globalThis.fetch = (async (reqInput, init) => {
    const url = new URL(reqInput instanceof Request ? reqInput.url : reqInput.toString(), "http://localhost");
    if (!staleHit && (init?.method ?? "GET") === "GET" && url.pathname === "/api/v1/plugins/cm.checkin/config") {
      staleHit = true;
      const staleSnapshot = await wrappedFetch(reqInput, init);
      return await new Promise<Response>((resolve) => {
        releaseStale = () => resolve(staleSnapshot);
      });
    }
    return wrappedFetch(reqInput, init);
  }) as typeof fetch;

  refresh();
  await waitFor(() => assert.equal(staleHit, true));

  server.values.name = "ServerV2";
  server.detail.revision += 1;
  server.detail.config_revision += 1;
  refresh();
  await waitFor(() => assert.ok(screen.getByDisplayValue("Dirty")));

  releaseStale(jsonResp({}));
  await new Promise((r) => setTimeout(r, 30));
  assert.ok(screen.getByDisplayValue("Dirty"));
  assert.equal(server.values.name, "ServerV2");
});

test("schema_mismatch_blocks_save_and_matching_reload_preserves_region", async (t) => {
  let serveMatching = false;
  const { server, refresh } = renderConfig(t, (s) => {
    Object.assign(s.values, { region: "EU" });
    const original = globalThis.fetch;
    globalThis.fetch = (async (req, init) => {
      const url = new URL(req instanceof Request ? req.url : String(req), "http://localhost");
      if (url.pathname.endsWith("/config-schema")) {
        if (!serveMatching) {
          return jsonResp({
            plugin_id: s.detail.id,
            schema_revision: "schema-prev",
            schema: { type: "object", additionalProperties: false, properties: { name: { type: "string", title: "名称" } } },
          });
        }
        return jsonResp({
          plugin_id: s.detail.id,
          schema_revision: "schema-1",
          schema: {
            type: "object",
            additionalProperties: false,
            properties: {
              name: { type: "string", title: "名称" },
              region: { type: "string", title: "区域" },
            },
          },
        });
      }
      return original(req, init);
    }) as typeof fetch;
  });

  await screen.findByText(/配置字段已变更，请重新加载/);
  assert.equal(screen.queryByRole("button", { name: "保存配置" }), null);
  assert.deepEqual(server.writes, []);

  serveMatching = true;
  await act(async () => refresh());
  const nameInput = await screen.findByDisplayValue("original");
  fireEvent.change(nameInput, { target: { value: "Changed" } });
  submitConfig();
  await waitFor(() => assert.equal(server.values.name, "Changed"));
  assert.equal((server.values as Record<string, unknown>).region, "EU");
});

test("schema_mismatch_on_refresh_keeps_dirty_draft_and_blocks_save", async (t) => {
  let mismatched = false;
  const { server, refresh } = renderConfig(t, (s) => {
    Object.assign(s.values, { region: "EU" });
    const original = globalThis.fetch;
    globalThis.fetch = (async (req, init) => {
      const url = new URL(req instanceof Request ? req.url : String(req), "http://localhost");
      if (mismatched && url.pathname.endsWith("/config-schema")) {
        return jsonResp({
          plugin_id: s.detail.id,
          schema_revision: "schema-prev",
          schema: { type: "object", additionalProperties: false, properties: { name: { type: "string", title: "名称" } } },
        });
      }
      return original(req, init);
    }) as typeof fetch;
  });

  const input = (await screen.findByDisplayValue("original")) as HTMLInputElement;
  fireEvent.change(input, { target: { value: "DirtyDraft" } });
  mismatched = true;
  await act(async () => refresh());
  await screen.findByText(/配置字段已变更，请重新加载/);
  assert.equal(input.value, "DirtyDraft");
  assert.equal(server.writes.length, 0);
  const saveBtn = screen.queryByRole("button", { name: "保存配置" }) as HTMLButtonElement | null;
  if (saveBtn) {
    assert.equal(saveBtn.disabled, true);
  }
});

test("schema_plugin_id_mismatch_is_rejected", async (t) => {
  renderConfig(t, (s) => {
    const original = globalThis.fetch;
    globalThis.fetch = (async (req, init) => {
      const url = new URL(req instanceof Request ? req.url : String(req), "http://localhost");
      if (url.pathname.endsWith("/config")) {
        return jsonResp({
          plugin_id: "cm.other",
          revision: s.detail.revision,
          config_revision: s.detail.config_revision,
          schema_revision: "schema-1",
          values: { name: "original" },
          tasks: [],
        });
      }
      return original(req, init);
    }) as typeof fetch;
  });

  await screen.findByText(/配置字段已变更，请重新加载/);
  assert.equal(screen.queryByDisplayValue("original"), null);
});

test("late_mismatched_schema_response_is_ignored", async (t) => {
  let releaseStale!: () => void;
  let staleHit = false;
  const { refresh } = renderConfig(t);

  const input = (await screen.findByDisplayValue("original")) as HTMLInputElement;
  fireEvent.change(input, { target: { value: "Kept" } });

  let stallNext = true;
  const prevFetch = globalThis.fetch;
  globalThis.fetch = (async (req, init) => {
    const url = new URL(req instanceof Request ? req.url : String(req), "http://localhost");
    if (stallNext && url.pathname.endsWith("/config-schema")) {
      stallNext = false;
      staleHit = true;
      await new Promise<void>((resolve) => {
        releaseStale = resolve;
      });
      return jsonResp({
        plugin_id: "cm.checkin",
        schema_revision: "schema-stale",
        schema: { type: "object", properties: { name: { type: "string" } } },
      });
    }
    return prevFetch(req, init);
  }) as typeof fetch;

  refresh();
  await waitFor(() => assert.equal(staleHit, true));
  refresh();
  await new Promise((r) => setTimeout(r, 20));
  releaseStale();
  await new Promise((r) => setTimeout(r, 30));
  assert.equal(input.value, "Kept");
  assert.equal(screen.queryByText(/配置字段已变更，请重新加载/), null);
});

test("discard_switches_to_disabled_catalog", async (t) => {
  const hosts: PluginSurfaceProps["host"][] = [];
  const queryCalls: Array<{ name: string; input: unknown; generation: string | null }> = [];
  function RemoteConfig({ host, config }: PluginSurfaceProps) {
    if (!config) return null;
    if (!hosts.includes(host)) hosts.push(host);
    return (
      <>
        <span data-testid="generation">{host.context.generation}</span>
        <input
          aria-label="Remote name"
          value={String(config.values.name ?? "")}
          onChange={(e) => config.onDraftChange({ ...config.values, name: e.target.value })}
        />
        <button type="button" onClick={() => void config.save(config.values).catch(() => {})}>
          Save remote
        </button>
      </>
    );
  }
  const { server } = renderConfig(
    t,
    () => {
      const original = globalThis.fetch;
      globalThis.fetch = (async (req, init) => {
        const url = new URL(req instanceof Request ? req.url : String(req), "http://localhost");
        if (url.pathname.endsWith("/ui/query")) {
          const body = JSON.parse(String(init?.body ?? "{}"));
          const headers = new Headers(init?.headers);
          queryCalls.push({
            name: body.name,
            input: body.input,
            generation: headers.get("X-Plugin-Generation"),
          });
          return jsonResp({ items: [{ id: "site-1", name: "Site 1", capabilities: ["search"] }], next_cursor: null });
        }
        return original(req, init);
      }) as typeof fetch;
    },
    (s) => ({
      fetchDescriptor: async () => ({
        plugin_id: s.detail.id,
        plugin_name: s.detail.name,
        version: "1.0.0",
        generation: s.detail.generation,
        lifecycle: s.detail.lifecycle,
        source: "external",
        package_hash: s.detail.package_hash,
        package_sha256: s.detail.package_hash,
        bundle_sha256: "test",
        subject_user_id: WORKFLOW_ADMIN_SESSION.id,
        subject_role: "admin",
        ui_mode: "federation-react",
        remote_name: "fixture",
        entry: "worker.js",
        entry_url: "/api/v1/plugin-ui-assets/cm.checkin/pkg/worker.js",
        asset_base_url: "/api/v1/plugin-ui-assets/cm.checkin/pkg",
        contract: "1.0.0",
        react: "19.3.0",
        react_dom: "19.3.0",
        ui_trusted: true,
        trust: { status: "trusted", revision: 1, granted_at: null, granted_by_user_id: null, revoked_at: null },
        capabilities: ["read:sites"],
        surfaces: [
          {
            id: "config",
            kind: "config",
            expose: "./Config",
            title: "Config",
            icon: null,
            location: null,
            mountable: true,
            editable: true,
            required_role: "admin",
          },
        ],
      }),
      fetchContract: async () => ({
        contract: "1.0.0",
        react: "19.3.0",
        react_dom: "19.3.0",
        plugin_ui_sdk: "1.0.0",
        plugin_ui_kit: "1.0.0",
        federation_runtime_version: "0.10",
        sdk_methods: [],
      }),
      loadSurface: async () => RemoteConfig,
    }),
  );

  fireEvent.change(await screen.findByLabelText("Remote name"), { target: { value: "First" } });
  const oldHost = hosts[0];
  assert.ok(oldHost);
  assert.equal(oldHost.context.generation, String(server.detail.generation));

  server.detail.enabled = false;
  server.detail.lifecycle = "disabled";
  server.detail.revision += 2;
  server.detail.generation += 1;
  fireEvent.click(screen.getByText("Save remote"));
  fireEvent.click(await screen.findByRole("button", { name: "放弃草稿并重新加载" }));
  await screen.findByDisplayValue("original");
  await waitFor(() =>
    assert.equal(screen.getByTestId("generation").textContent, String(server.detail.generation)),
  );

  const newHost = hosts.at(-1);
  assert.ok(newHost && newHost !== oldHost);
  await assert.rejects(
    () => oldHost.catalogs.list("sites", { limit: 10 }),
    (err: unknown) => (err as { code?: string }).code === "host-disposed",
  );
  const page = await newHost.catalogs.list("sites", { limit: 10 });
  assert.equal(page.items.length, 1);
  assert.deepEqual(queryCalls, [
    { name: "config.options", input: { kind: "sites", limit: 10 }, generation: String(server.detail.generation) },
  ]);
});
