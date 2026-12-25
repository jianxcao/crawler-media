import "./plugin-ui-env";
import assert from "node:assert/strict";
import test from "node:test";
import { createPluginHostSdk } from "../lib/plugins/sdk";
import { ADMIN_SESSION, makeDescriptor } from "./plugin-ui-sdk-host-fixture";

test("review_697_all_planned_files_visible", async () => {
  const paths = [
    "/tmp/A.mkv",
    "/tmp/B.mkv",
    "/tmp/C.mkv",
    "/tmp/D.mkv",
    "/tmp/dir-with,comma/same.mkv",
    "/tmp/other-dir/same.mkv",
  ];
  let shown = "";
  const h = createPluginHostSdk({
    descriptor: makeDescriptor(),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "review697",
    theme: "silver",
    getPluginRevision: () => "9",
    navigate: () => {},
    notifyToast: () => {},
    openDialog: () => () => {},
    openConfirm: async ({ message }) => {
      shown = message;
      return false;
    },
    fetchImpl: async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      const ok = (data: unknown) => Response.json({ ok: true, data });
      if (url.endsWith("/ui/query")) {
        return ok({
          handle: "uh1.d",
          kind: "owned_download",
          revision: 2,
          target_id: "target",
          target_kind: "task_fact",
          expires_at: "2030-01-01T00:00:00Z",
        });
      }
      if (url.endsWith("/commands") && JSON.parse(String(init?.body)).kind === "downloader.prepare-cleanup") {
        return ok({ operation_id: "op-p", state: "succeeded" });
      }
      if (url.includes("/plugin-operations/op-p")) {
        return ok({ operation_id: "op-p", state: "succeeded", result: { plan_handle: "plan" } });
      }
      if (url.includes("/brush-cleanup-preview")) {
        return ok({
          plan_handle: "plan",
          revision: 5,
          confirmation_token: "fixture",
          total_retained_bytes: 128,
          tasks: [{ paths }],
        });
      }
      throw new Error(url);
    },
  });
  try {
    const item = await h.sdk.objects.resolve("owned_download", "target");
    const result = await h.sdk.downloads.cleanup({ owned_task_handles: [item.handle], mode: "files" });
    assert.equal(result.status, "cancelled");
    assert.ok(shown.includes(String(paths.length)), shown);
    assert.ok(shown.includes("128"), shown);
    for (const path of paths) {
      assert.ok(shown.includes(path), shown);
    }
  } finally {
    h.dispose();
  }
});

test("review_697_escapes_control_chars_and_rejects_mismatched_preview", async () => {
  const controlPath = "/tmp/bad\nline\r\tname.mkv";
  let shown = "";
  let mode: "control" | "mismatch" | "empty" = "control";
  let confirmCalls = 0;
  const h = createPluginHostSdk({
    descriptor: makeDescriptor(),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "review697-edge",
    theme: "silver",
    getPluginRevision: () => "9",
    navigate: () => {},
    notifyToast: () => {},
    openDialog: () => () => {},
    openConfirm: async ({ message }) => {
      confirmCalls += 1;
      shown = message;
      return false;
    },
    fetchImpl: async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      const ok = (data: unknown) => Response.json({ ok: true, data });
      if (url.endsWith("/ui/query")) {
        const id = JSON.parse(String(init?.body)).input.id;
        return ok({
          handle: `uh1.${id}`,
          kind: "owned_download",
          revision: 2,
          target_id: id,
          target_kind: "task_fact",
          expires_at: "2030-01-01T00:00:00Z",
        });
      }
      if (url.endsWith("/commands") && JSON.parse(String(init?.body)).kind === "downloader.prepare-cleanup") {
        return ok({ operation_id: `op-${mode}`, state: "succeeded" });
      }
      if (url.includes("/plugin-operations/op-")) {
        return ok({ operation_id: `op-${mode}`, state: "succeeded", result: { plan_handle: `plan-${mode}` } });
      }
      if (url.includes("/brush-cleanup-preview")) {
        if (mode === "mismatch") {
          return ok({
            plan_handle: "other-plan",
            revision: 5,
            confirmation_token: "fixture",
            total_retained_bytes: 128,
            tasks: [{ paths: ["/tmp/A.mkv"] }],
          });
        }
        if (mode === "empty") {
          return ok({
            plan_handle: "plan-empty",
            revision: 5,
            confirmation_token: "fixture",
            total_retained_bytes: 0,
            tasks: [{ paths: [] }],
          });
        }
        return ok({
          plan_handle: "plan-control",
          revision: 5,
          confirmation_token: "fixture",
          total_retained_bytes: 64,
          tasks: [{ paths: [controlPath] }],
        });
      }
      throw new Error(url);
    },
  });
  try {
    const item = await h.sdk.objects.resolve("owned_download", "ctrl");
    const result = await h.sdk.downloads.cleanup({ owned_task_handles: [item.handle], mode: "files" });
    assert.equal(result.status, "cancelled");
    assert.ok(shown.includes("\\n"), shown);
    assert.ok(shown.includes("\\r"), shown);
    assert.ok(shown.includes("\\t"), shown);
    assert.ok(!shown.includes("/tmp/bad\nline"), shown);

    mode = "mismatch";
    const beforeMismatch = confirmCalls;
    const itemM = await h.sdk.objects.resolve("owned_download", "mis");
    await assert.rejects(() => h.sdk.downloads.cleanup({ owned_task_handles: [itemM.handle], mode: "files" }));
    assert.equal(confirmCalls, beforeMismatch);

    mode = "empty";
    const itemE = await h.sdk.objects.resolve("owned_download", "emp");
    await assert.rejects(() => h.sdk.downloads.cleanup({ owned_task_handles: [itemE.handle], mode: "files" }));
    assert.equal(confirmCalls, beforeMismatch);
  } finally {
    h.dispose();
  }
});

test("review_0d_distinct_paths", async () => {
  const paths = ["/tmp/a\nb.mkv", String.raw`/tmp/a\nb.mkv`, "/tmp/a  b.mkv", "/tmp/a b.mkv"];
  let shown = "";
  const h = createPluginHostSdk({
    descriptor: makeDescriptor(),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "review697",
    theme: "silver",
    getPluginRevision: () => "9",
    navigate: () => {},
    notifyToast: () => {},
    openDialog: () => () => {},
    openConfirm: async ({ message }) => {
      shown = message;
      return false;
    },
    fetchImpl: async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      const ok = (data: unknown) => Response.json({ ok: true, data });
      if (url.endsWith("/ui/query")) {
        return ok({
          handle: "uh1.d",
          kind: "owned_download",
          revision: 2,
          target_id: "target",
          target_kind: "task_fact",
          expires_at: "2030-01-01T00:00:00Z",
        });
      }
      if (url.endsWith("/commands") && JSON.parse(String(init?.body)).kind === "downloader.prepare-cleanup") {
        return ok({ operation_id: "op-p", state: "succeeded" });
      }
      if (url.includes("/plugin-operations/op-p")) {
        return ok({ operation_id: "op-p", state: "succeeded", result: { plan_handle: "plan" } });
      }
      if (url.includes("/brush-cleanup-preview")) {
        return ok({
          plan_handle: "plan",
          revision: 5,
          confirmation_token: "fixture",
          total_retained_bytes: 128,
          tasks: [{ paths }],
        });
      }
      throw new Error(url);
    },
  });
  try {
    const item = await h.sdk.objects.resolve("owned_download", "target");
    const result = await h.sdk.downloads.cleanup({ owned_task_handles: [item.handle], mode: "files" });
    assert.equal(result.status, "cancelled");
    assert.ok(shown.includes(String(paths.length)), shown);
    assert.ok(shown.includes("128"), shown);
    const labels = shown.split("\n").slice(1).map((line) => line.replace(/^\d+\. /, ""));
    assert.equal(new Set(labels).size, paths.length, shown);
    assert.equal(labels[0], String.raw`/tmp/a\nb.mkv`, shown);
    assert.equal(labels[1], String.raw`/tmp/a\\nb.mkv`, shown);
  } finally {
    h.dispose();
  }
});
