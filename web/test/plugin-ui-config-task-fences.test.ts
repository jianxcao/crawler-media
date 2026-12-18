import "./plugin-ui-env";

import assert from "node:assert/strict";
import test from "node:test";
import { savePluginConfigLive } from "../lib/api/plugin-workflows";
import { HttpError } from "../lib/http";
import { liveServer } from "./plugin-ui-live-server";

function assertConflict(error: unknown) {
  assert.ok(error instanceof HttpError);
  assert.equal(error.status, 409);
  assert.match(error.message, /冲突|已变更/);
  return true;
}

test("Round 39 offline save refuses a task change after capturing the draft", async (t) => {
  const server = liveServer(t);
  Object.assign(server.detail, { enabled: false, lifecycle: "disabled" });
  server.tasks[0].enabled = false;
  const expectedTasks = server.tasks.map(({ id, binding_id, definition_revision }) => ({
    task_id: id, binding_id, definition_revision,
  }));
  server.tasks[0].schedule.interval_secs = 3600;
  server.tasks[0].definition_revision += 1;
  await assert.rejects(savePluginConfigLive(
    "cm.checkin", { schema_revision: "schema-1", values: { name: "offline", interval_secs: 600 } },
    { expectedRevision: 10, isRunning: false, expectedTasks },
  ), assertConflict);
  assert.equal(server.values.name, "original");
  assert.equal(server.tasks[0].schedule.interval_secs, 3600);
  assert.deepEqual(server.writes, ["/config"]);
});

for (const active of [true, false]) {
  for (const replacement of [true, false]) {
    test("Round 39 config refuses stale task after our drain (active=" + active + ", replaced=" + replacement + ")", async (t) => {
      const server = liveServer(t);
      server.tasks[0].enabled = active;
      server.beforePut = () => {
        if (replacement) {
          server.tasks[0].binding_id = "other";
        } else {
          server.tasks[0].definition_revision += 1;
        }
        server.tasks[0].schedule.interval_secs = 3600;
      };
      let error: unknown;
      try {
        await savePluginConfigLive(
          "cm.checkin", { schema_revision: "schema-1", values: { name: "draft", interval_secs: 600 } },
          { expectedRevision: 10, isRunning: true },
        );
      } catch (err) {
        error = err;
      }
      assert.equal(server.tasks[0].schedule.interval_secs, 3600, "the other admin’s schedule was overwritten");
      assertConflict(error);
      assert.deepEqual(server.writes, ["/disable", "/config"]);
      assert.equal(server.values.name, "original");
      assert.equal(server.detail.enabled, false);
    });
  }
}
