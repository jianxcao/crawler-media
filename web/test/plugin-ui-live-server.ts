import type { TestContext } from "node:test";
import { PLUGINS_CHANGED_EVENT } from "../lib/api/plugin-workflows";

export function jsonResp(data: unknown, status = 200): Response {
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
    state_schema: 1,
    credential_bound: false,
    task_count: 2,
    version_count: 1,
    ...overrides,
  };
}

export function task(id: string, enabled = true, interval: number | null = 3600) {
  return {
    id,
    binding_id: "binding-" + id,
    plugin_id: "cm.checkin",
    definition_revision: 1,
    enabled,
    projection_pending: false,
    schedule: { interval_secs: interval },
    config: { region: "before" },
    last_job: null,
    next_run_after: null,
    ownership_summary: "",
  };
}

export function liveServer(t: TestContext) {
  const server = {
    detail: makeDetail(),
    values: { name: "original" } as { name: string; interval_secs?: number },
    tasks: [task("check-in"), task("disabled", false)],
    pageSize: 50,
    truncateSnapshot: false,
    taskReadFailure: "" as "" | "before" | "after" | "next-page" | "projection",
    failedTask: "",
    projectionPendingTask: "",
    failDisabledReads: 0,
    failPostEnableReads: 0,
    failEnable: false,
    validationError: "",
    simulateManualScheduleRegression: false,
    beforeDisable: () => {},
    afterDisable: () => {},
    beforePut: () => {},
    beforeRestore: () => {},
    afterRestore: undefined as ((taskId: string) => void) | undefined,
    afterEnable: () => {},
    writes: [] as string[],
    putHeaders: new Headers(),
    enableRevision: null as string | null,
    changedEvents: 0,
  };
  const { detail } = server;
  const taskRevisions = () => server.tasks.map((item) => ({
    task_id: item.id, binding_id: item.binding_id, definition_revision: item.definition_revision,
  }));
  const matchesTaskRevisions = (expected: ReturnType<typeof taskRevisions>) =>
    expected.length === server.tasks.length && taskRevisions().every(
      (item) => expected.some((row) => row.task_id === item.task_id &&
        row.binding_id === item.binding_id && row.definition_revision === item.definition_revision),
    );
  const config = (task_revision_change?: {
    task_id: string; binding_id: string; previous_definition_revision: number; definition_revision: number;
  }) => jsonResp({
    plugin_id: detail.id,
    revision: detail.revision,
    config_revision: detail.config_revision,
    schema_revision: "schema-1",
    values: {
      ...server.values,
      ...(server.tasks.find(({ id }) => id === "check-in")?.schedule.interval_secs != null
        ? { interval_secs: server.tasks.find(({ id }) => id === "check-in")?.schedule.interval_secs }
        : {}),
    },
    tasks: taskRevisions(),
    task_revision_change,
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
        if (detail.enabled && server.writes.includes("/enable") && server.failPostEnableReads > 0) {
          server.failPostEnableReads -= 1;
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
          interval_secs: { type: "integer", title: "周期" },
        } },
      });
      if (path === "/tasks") {
        const phase = server.writes.some((path) => path.startsWith("/tasks/")) ? "projection"
          : server.writes.includes("/enable") ? "after" : "before";
        if (server.taskReadFailure === phase) return error(503, "任务列表暂不可用");
        if (server.truncateSnapshot) return Response.json({ ok: true, data: [], next_cursor: null });
        const cursor = url.searchParams.get("cursor");
        if (cursor && server.taskReadFailure === "next-page") return error(503, "下一页不可用");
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
      Object.assign(target, { enabled: body.enabled, config: body.config, schedule: body.schedule,
        definition_revision: target.definition_revision + 1, projection_pending: target.id === server.projectionPendingTask });
      server.afterRestore?.(target.id);
      return op("restore-" + target.id);
    }
    if (path === "/config") server.beforePut();
    if (ifMatch !== '"' + detail.revision + '"') return error(409, "插件状态已变更");
    if (method === "PUT" && path === "/config") {
      server.putHeaders = headers;
      if (detail.enabled) return error(409, "插件未停用");
      if (body.expected_tasks && !matchesTaskRevisions(body.expected_tasks)) return error(409, "插件任务已变更");
      if (server.validationError) return error(400, server.validationError);
      server.values = body.values;
      detail.revision += 1;
      detail.config_revision += 1;
      const checkIn = server.tasks.find(({ id }) => id === "check-in");
      if (checkIn && body.values.interval_secs &&
          (checkIn.schedule.interval_secs !== null || server.simulateManualScheduleRegression) &&
          checkIn.schedule.interval_secs !== body.values.interval_secs) {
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
