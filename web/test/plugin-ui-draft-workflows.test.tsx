import "./plugin-ui-env";

import assert from "node:assert/strict";
import test from "node:test";
import { fireEvent, screen, waitFor } from "@testing-library/react";

import { renderConfig, submitConfig } from "./plugin-ui-config-harness";
import { jsonResp } from "./plugin-ui-live-server";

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
