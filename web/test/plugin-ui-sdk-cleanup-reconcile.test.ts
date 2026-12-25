import "./plugin-ui-env";

import assert from "node:assert/strict";
import test from "node:test";

import { createPluginHostSdk } from "../lib/plugins/sdk";
import { ADMIN_SESSION, makeDescriptor } from "./plugin-ui-sdk-host-fixture";

function makeMemoryStorage(): Storage {
  const data = new Map<string, string>();
  return {
    get length() {
      return data.size;
    },
    clear() {
      data.clear();
    },
    getItem(key: string) {
      return data.get(key) ?? null;
    },
    key(index: number) {
      return Array.from(data.keys())[index] ?? null;
    },
    removeItem(key: string) {
      data.delete(key);
    },
    setItem(key: string, value: string) {
      data.set(key, value);
    },
  };
}

test("g4_prepare_lost_acceptance_reuses_idempotency_key", async () => {
  let previewCalls = 0;
  let accepted: string | null = null;
  const h = createPluginHostSdk({
    descriptor: makeDescriptor(),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "user-admin-1:epoch-1",
    theme: "silver",
    getPluginRevision: () => "9",
    navigate: () => {},
    notifyToast: () => {},
    openConfirm: async () => true,
    openDialog: () => () => {},
    fetchImpl: async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : {};
      if (url.endsWith("/ui/query") && body.name === "handles.resolve") {
        return Response.json({
          ok: true,
          data: { handle: "uh1.dl-1", kind: "owned_download", revision: 2, expires_at: "2030-01-01T00:00:00Z" },
        });
      }
      if (url.endsWith("/commands")) {
        if (body.kind === "downloader.prepare-cleanup") {
          const key = new Headers(init?.headers).get("Idempotency-Key");
          assert.ok(key);
          if (!accepted) {
            accepted = key;
            throw new TypeError("response lost after acceptance");
          }
          if (key !== accepted) {
            return Response.json(
              { ok: false, error: { code: "revision-conflict", message: "old handle" } },
              { status: 409 },
            );
          }
          return Response.json({ ok: true, data: { operation_id: "op-prep-1", state: "queued" } });
        }
        return Response.json({ ok: true, data: { operation_id: "op-del-1", state: "queued" } });
      }
      if (url.includes("/plugin-operations/op-prep-1")) {
        return Response.json({
          ok: true,
          data: { operation_id: "op-prep-1", state: "succeeded", result: { plan_handle: "plan-1" } },
        });
      }
      if (url.includes("/brush-cleanup-preview")) {
        previewCalls += 1;
        return Response.json({
          ok: true,
          data: {
            plan_handle: "plan-1",
            revision: 3,
            confirmation_token: `tok-${previewCalls}`,
            total_retained_bytes: 512,
            tasks: [{ paths: ["/tmp/movie.mkv"] }],
          },
        });
      }
      throw new Error(`Unexpected fetch: ${url}`);
    },
  });

  try {
    const task = await h.sdk.objects.resolve("owned_download", "tf-1");
    const run = () => h.sdk.downloads.cleanup({ owned_task_handles: [task.handle], mode: "files" });
    await assert.rejects(run, (err: unknown) => (err as { code?: string }).code === "result-unknown");
    assert.ok(accepted);
    const result = await run();
    assert.equal(result.status, "submitted");
    if (result.status === "submitted") assert.equal(result.operation.operation_id, "op-del-1");
  } finally {
    h.dispose();
  }
});

test("g4_delete_task_and_delete_files_coalesce_double_click_and_reconcile_lost_acceptance", async () => {
  const modeCases = ["task-only", "files"] as const;
  for (const mode of modeCases) {
    let deletePosts = 0;
    let firstKey: string | null = null;
    let firstToken: string | null = null;
    let releaseFirst!: () => void;
    const firstGate = new Promise<void>((r) => {
      releaseFirst = r;
    });

    const h = createPluginHostSdk({
      descriptor: makeDescriptor(),
      surfaceId: "main",
      session: ADMIN_SESSION,
      loginEpoch: `user-admin-1:epoch-${mode}`,
      theme: "silver",
      getPluginRevision: () => "9",
      navigate: () => {},
      notifyToast: () => {},
      openConfirm: async () => true,
      openDialog: () => () => {},
      fetchImpl: async (input, init) => {
        const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : {};
        if (url.endsWith("/ui/query") && body.name === "handles.resolve") {
          return Response.json({
            ok: true,
            data: { handle: `uh1.${mode}`, kind: "owned_download", revision: 2, expires_at: "2030-01-01T00:00:00Z" },
          });
        }
        if (url.endsWith("/commands")) {
          if (body.kind === "downloader.prepare-cleanup") {
            return Response.json({ ok: true, data: { operation_id: "op-p", state: "succeeded" } });
          }
          deletePosts += 1;
          const key = new Headers(init?.headers).get("Idempotency-Key");
          assert.ok(key);
          const payload = (body.payload ?? {}) as Record<string, unknown>;
          if (deletePosts === 1) {
            firstKey = key;
            if (mode === "files") firstToken = String(payload.confirmation_token ?? "");
            await firstGate;
            throw new TypeError("network drop after delete accepted");
          }
          assert.equal(key, firstKey, `${mode} retry must reuse exact idempotency key`);
          if (mode === "files") {
            assert.equal(payload.confirmation_token, firstToken, "never swap confirmation_token under old key");
          }
          return Response.json({ ok: true, data: { operation_id: `op-del-${mode}`, state: "queued" } });
        }
        if (url.includes("/plugin-operations/op-p")) {
          return Response.json({
            ok: true,
            data: { operation_id: "op-p", state: "succeeded", result: { plan_handle: "plan-x" } },
          });
        }
        if (url.includes("/brush-cleanup-preview")) {
          return Response.json({
            ok: true,
            data: {
              plan_handle: "plan-x",
              revision: 5,
              confirmation_token: "tok-original",
              total_retained_bytes: 128,
              tasks: [{ paths: ["/tmp/x.mkv"] }],
            },
          });
        }
        throw new Error(`Unexpected fetch: ${url}`);
      },
    });

    try {
      const task = await h.sdk.objects.resolve("owned_download", "tf-x");
      const run = () => h.sdk.downloads.cleanup({ owned_task_handles: [task.handle], mode });
      const p1 = run();
      await Promise.resolve();
      await Promise.resolve();
      const p2 = run();
      releaseFirst();
      const [r1, r2] = await Promise.allSettled([p1, p2]);
      assert.equal(r1.status, "rejected", mode);
      assert.equal(r2.status, "rejected", mode);
      assert.equal(deletePosts, 1, `${mode} double click must coalesce to one in-flight POST`);

      const recovered = await run();
      assert.equal(recovered.status, "submitted", mode);
      if (recovered.status === "submitted") {
        assert.equal(recovered.operation.operation_id, `op-del-${mode}`);
      }
      assert.equal(deletePosts, 2);
    } finally {
      h.dispose();
    }
  }
});

test("g4_cancel_preview_reuses_prepare_and_refetches_preview_and_confirm", async () => {
  let prepCalls = 0;
  let previewCalls = 0;
  let confirmCalls = 0;
  let confirmAnswer = false;
  const h = createPluginHostSdk({
    descriptor: makeDescriptor(),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "user-admin-1:epoch-cancel",
    theme: "silver",
    getPluginRevision: () => "9",
    navigate: () => {},
    notifyToast: () => {},
    openConfirm: async () => {
      confirmCalls += 1;
      return confirmAnswer;
    },
    openDialog: () => () => {},
    fetchImpl: async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : {};
      if (url.endsWith("/ui/query") && body.name === "handles.resolve") {
        return Response.json({
          ok: true,
          data: { handle: "uh1.cancel", kind: "owned_download", revision: 2, expires_at: "2030-01-01T00:00:00Z" },
        });
      }
      if (url.endsWith("/commands")) {
        if (body.kind === "downloader.prepare-cleanup") {
          prepCalls += 1;
          return Response.json({ ok: true, data: { operation_id: "op-prep-c", state: "succeeded" } });
        }
        return Response.json({ ok: true, data: { operation_id: "op-del-c", state: "queued" } });
      }
      if (url.includes("/plugin-operations/op-prep-c")) {
        return Response.json({
          ok: true,
          data: { operation_id: "op-prep-c", state: "succeeded", result: { plan_handle: "plan-c" } },
        });
      }
      if (url.includes("/brush-cleanup-preview")) {
        previewCalls += 1;
        return Response.json({
          ok: true,
          data: {
            plan_handle: "plan-c",
            revision: 3,
            confirmation_token: `tok-c-${previewCalls}`,
            total_retained_bytes: 64,
            tasks: [{ paths: ["/tmp/c.mkv"] }],
          },
        });
      }
      throw new Error(`Unexpected fetch: ${url}`);
    },
  });

  try {
    const task = await h.sdk.objects.resolve("owned_download", "tf-c");
    const first = await h.sdk.downloads.cleanup({ owned_task_handles: [task.handle], mode: "files" });
    assert.equal(first.status, "cancelled");
    assert.equal(prepCalls, 1);
    assert.equal(previewCalls, 1);
    assert.equal(confirmCalls, 1);

    confirmAnswer = true;
    const second = await h.sdk.downloads.cleanup({ owned_task_handles: [task.handle], mode: "files" });
    assert.equal(second.status, "submitted");
    assert.equal(prepCalls, 1, "reuse valid prepare operation after cancel");
    assert.equal(previewCalls, 2, "must re-fetch preview on retry");
    assert.equal(confirmCalls, 2, "must ask confirmation again on retry");
  } finally {
    h.dispose();
  }
});

test("g4_refresh_never_persists_confirmation_token_and_returns_result_unknown", async () => {
  const prevStorage = Object.getOwnPropertyDescriptor(globalThis, "sessionStorage");
  const storage = makeMemoryStorage();
  Object.defineProperty(globalThis, "sessionStorage", { value: storage, configurable: true });
  try {
    const makeHost = () =>
      createPluginHostSdk({
        descriptor: makeDescriptor(),
        surfaceId: "main",
        session: ADMIN_SESSION,
        loginEpoch: "user-admin-1:epoch-refresh",
        theme: "silver",
        getPluginRevision: () => "9",
        navigate: () => {},
        notifyToast: () => {},
        openConfirm: async () => true,
        openDialog: () => () => {},
        fetchImpl: async (input, init) => {
          const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
          const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : {};
          if (url.endsWith("/ui/query") && body.name === "handles.resolve") {
            return Response.json({
              ok: true,
              data: { handle: "uh1.rf", kind: "owned_download", revision: 2, expires_at: "2030-01-01T00:00:00Z" },
            });
          }
          if (url.endsWith("/commands")) {
            if (body.kind === "downloader.prepare-cleanup") {
              return Response.json({ ok: true, data: { operation_id: "op-rf-prep", state: "succeeded" } });
            }
            throw new TypeError("response lost after delete-files accepted");
          }
          if (url.includes("/plugin-operations/op-rf-prep")) {
            return Response.json({
              ok: true,
              data: { operation_id: "op-rf-prep", state: "succeeded", result: { plan_handle: "plan-rf" } },
            });
          }
          if (url.includes("/brush-cleanup-preview")) {
            return Response.json({
              ok: true,
              data: {
                plan_handle: "plan-rf",
                revision: 3,
                confirmation_token: "secret-confirm-token-never-persist",
                total_retained_bytes: 512,
                tasks: [{ paths: ["/tmp/rf.mkv"] }],
              },
            });
          }
          throw new Error(`Unexpected fetch: ${url}`);
        },
      });

    const h1 = makeHost();
    const t1 = await h1.sdk.objects.resolve("owned_download", "tf-rf");
    await assert.rejects(
      () => h1.sdk.downloads.cleanup({ owned_task_handles: [t1.handle], mode: "files" }),
      (err: unknown) => (err as { code?: string }).code === "result-unknown",
    );
    // Verify confirmation_token was NEVER persisted.
    for (let i = 0; i < storage.length; i += 1) {
      const k = storage.key(i)!;
      const v = storage.getItem(k) ?? "";
      assert.ok(!v.includes("secret-confirm-token-never-persist"), `token leaked into storage key ${k}`);
    }
    h1.dispose();

    // Simulate page refresh: new SDK instance loads persisted metadata without in-memory token.
    const h2 = makeHost();
    const t2 = await h2.sdk.objects.resolve("owned_download", "tf-rf");
    await assert.rejects(
      () => h2.sdk.downloads.cleanup({ owned_task_handles: [t2.handle], mode: "files" }),
      (err: unknown) => (err as { code?: string }).code === "result-unknown",
    );
    h2.dispose();
  } finally {
    if (prevStorage) {
      Object.defineProperty(globalThis, "sessionStorage", prevStorage);
    } else {
      delete (globalThis as { sessionStorage?: Storage }).sessionStorage;
    }
  }
});

test("review_d9_truncated_202", async () => {
  let previewCalls = 0;
  let accepted: string | null = null;
  const h = createPluginHostSdk({
    descriptor: makeDescriptor(),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "user-admin-1:epoch-1",
    theme: "silver",
    getPluginRevision: () => "9",
    navigate: () => {},
    notifyToast: () => {},
    openConfirm: async () => true,
    openDialog: () => () => {},
    fetchImpl: async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : {};
      if (url.endsWith("/ui/query") && body.name === "handles.resolve") {
        return Response.json({
          ok: true,
          data: { handle: "uh1.dl-1", kind: "owned_download", target_id: "tf-1", target_kind: "task_fact", revision: 2, expires_at: "2030-01-01T00:00:00Z" },
        });
      }
      if (url.endsWith("/commands")) {
        if (body.kind === "downloader.prepare-cleanup") {
          const key = new Headers(init?.headers).get("Idempotency-Key");
          assert.ok(key);
          if (!accepted) {
            accepted = key;
            return new Response('{"ok":true,"da', { status: 202 });
          }
          if (key !== accepted) {
            return Response.json(
              { ok: false, error: { code: "revision-conflict", message: "old handle" } },
              { status: 409 },
            );
          }
          return Response.json({ ok: true, data: { operation_id: "op-prep-1", state: "queued" } });
        }
        return Response.json({ ok: true, data: { operation_id: "op-del-1", state: "queued" } });
      }
      if (url.includes("/plugin-operations/op-prep-1")) {
        return Response.json({
          ok: true,
          data: { operation_id: "op-prep-1", state: "succeeded", result: { plan_handle: "plan-1" } },
        });
      }
      if (url.includes("/brush-cleanup-preview")) {
        previewCalls += 1;
        return Response.json({
          ok: true,
          data: {
            plan_handle: "plan-1",
            revision: 3,
            confirmation_token: `tok-${previewCalls}`,
            total_retained_bytes: 512,
            tasks: [{ paths: ["/tmp/movie.mkv"] }],
          },
        });
      }
      throw new Error(`Unexpected fetch: ${url}`);
    },
  });

  try {
    const task = await h.sdk.objects.resolve("owned_download", "tf-1");
    const run = () => h.sdk.downloads.cleanup({ owned_task_handles: [task.handle], mode: "files" });
    await assert.rejects(run, (err: unknown) => (err as { code?: string }).code === "result-unknown");
    assert.ok(accepted);
    const result = await run();
    assert.equal(result.status, "submitted");
    if (result.status === "submitted") assert.equal(result.operation.operation_id, "op-del-1");
  } finally {
    h.dispose();
  }
});

test("review_d9_malformed_200_202_command_responses_are_result_unknown", async () => {
  const cases: Array<() => Response> = [
    () => new Response("", { status: 200 }),
    () => new Response("", { status: 202 }),
    () => Response.json({ ok: true, data: {} }, { status: 200 }),
    () => Response.json({ ok: true, data: { operation_id: "  ", state: "queued" } }, { status: 202 }),
    () => Response.json({ ok: true, data: { operation_id: "op-no-state" } }, { status: 202 }),
  ];
  for (const [idx, makeResp] of cases.entries()) {
    const h = createPluginHostSdk({
      descriptor: makeDescriptor(),
      surfaceId: "main",
      session: ADMIN_SESSION,
      loginEpoch: `user-admin-1:mal-${idx}`,
      theme: "silver",
      getPluginRevision: () => "9",
      navigate: () => {},
      notifyToast: () => {},
      openConfirm: async () => true,
      openDialog: () => () => {},
      fetchImpl: async (input) => {
        const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        if (url.endsWith("/commands")) return makeResp();
        throw new Error(`Unexpected fetch: ${url}`);
      },
    });
    try {
      await assert.rejects(
        () => h.sdk.commands.submit("site.check-in", { site_id: "s-1" } as never, { idempotencyKey: `ik-${idx}`, expectedRevision: "1" }),
        (err: unknown) => (err as { code?: string }).code === "result-unknown",
        `case ${idx} must throw result-unknown`,
      );
    } finally {
      h.dispose();
    }
  }
});

test("review_d9_refresh_renews_handle", async () => {
  const prevStorage = Object.getOwnPropertyDescriptor(globalThis, "sessionStorage");
  const storage = makeMemoryStorage();
  Object.defineProperty(globalThis, "sessionStorage", { value: storage, configurable: true });
  try {
    let serial = 0;
    let rev = 2;
    let second = false;
    const makeHost = () =>
      createPluginHostSdk({
        descriptor: makeDescriptor(),
        surfaceId: "main",
        session: ADMIN_SESSION,
        loginEpoch: "user-admin-1:epoch-refresh",
        theme: "silver",
        getPluginRevision: () => "9",
        navigate: () => {},
        notifyToast: () => {},
        openConfirm: async () => true,
        openDialog: () => () => {},
        fetchImpl: async (input, init) => {
          const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
          const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : {};
          if (url.endsWith("/ui/query") && body.name === "handles.resolve") {
            return Response.json({
              ok: true,
              data: {
                handle: `uh1.rf-${++serial}`,
                kind: "owned_download",
                target_id: "tf-rf",
                target_kind: "task_fact",
                revision: rev,
                expires_at: "2030-01-01T00:00:00Z",
              },
            });
          }
          if (url.endsWith("/commands")) {
            if (body.kind === "downloader.prepare-cleanup") {
              return Response.json({ ok: true, data: { operation_id: "op-rf-prep", state: "succeeded" } });
            }
            if (second) return Response.json({ ok: true, data: { operation_id: "unexpected-new-deletion", state: "queued" } });
            throw new TypeError("response lost after delete-files accepted");
          }
          if (url.includes("/plugin-operations/op-rf-prep")) {
            return Response.json({
              ok: true,
              data: { operation_id: "op-rf-prep", state: "succeeded", result: { plan_handle: "plan-rf" } },
            });
          }
          if (url.includes("/brush-cleanup-preview")) {
            return Response.json({
              ok: true,
              data: {
                plan_handle: "plan-rf",
                revision: 3,
                confirmation_token: "secret-confirm-token-never-persist",
                total_retained_bytes: 512,
                tasks: [{ paths: ["/tmp/rf.mkv"] }],
              },
            });
          }
          throw new Error(`Unexpected fetch: ${url}`);
        },
      });

    const h1 = makeHost();
    const t1 = await h1.sdk.objects.resolve("owned_download", "tf-rf");
    await assert.rejects(
      () => h1.sdk.downloads.cleanup({ owned_task_handles: [t1.handle], mode: "files" }),
      (err: unknown) => (err as { code?: string }).code === "result-unknown",
    );
    for (let i = 0; i < storage.length; i += 1) {
      const k = storage.key(i)!;
      const v = storage.getItem(k) ?? "";
      assert.ok(!v.includes("secret-confirm-token-never-persist"), `token leaked into storage key ${k}`);
    }
    h1.dispose();

    // Simulate page refresh with both a renewed handle AND a bumped revision.
    second = true;
    rev = 4;
    const h2 = makeHost();
    const t2 = await h2.sdk.objects.resolve("owned_download", "tf-rf");
    await assert.rejects(
      () => h2.sdk.downloads.cleanup({ owned_task_handles: [t2.handle], mode: "files" }),
      (err: unknown) => (err as { code?: string }).code === "result-unknown",
    );
    h2.dispose();
  } finally {
    if (prevStorage) {
      Object.defineProperty(globalThis, "sessionStorage", prevStorage);
    } else {
      delete (globalThis as { sessionStorage?: Storage }).sessionStorage;
    }
  }
});

test("review_d9_accepted_delete_still_pending", async () => {
  let nextId = 0;
  let opState = "running";
  const host = createPluginHostSdk({
    descriptor: makeDescriptor(), surfaceId: "main", session: ADMIN_SESSION,
    loginEpoch: "user-admin-1:session", theme: "silver", getPluginRevision: () => "9",
    navigate: () => {}, notifyToast: () => {}, openDialog: () => () => {}, openConfirm: async () => true,
    fetchImpl: async (input) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.endsWith("/ui/query")) {
        return Response.json({
          ok: true,
          data: { handle: "uh1.task", kind: "owned_download", target_id: "tf-task", target_kind: "task_fact", revision: 2, expires_at: "2030-01-01T00:00:00Z" },
        });
      }
      if (url.endsWith("/commands")) {
        return Response.json({ ok: true, data: { operation_id: "op-" + (++nextId), state: "queued" } }, { status: 202 });
      }
      if (url.includes("/plugin-operations/op-1")) {
        return Response.json({ ok: true, data: { operation_id: "op-1", state: opState } });
      }
      throw new Error(url);
    },
  });
  try {
    const task = await host.sdk.objects.resolve("owned_download", "tf-task");
    const run = () => host.sdk.downloads.cleanup({ owned_task_handles: [task.handle], mode: "task-only" });
    const first = await run();
    const second = await run();
    assert.equal(first.status, "submitted");
    assert.equal(second.status, "submitted");
    if (first.status === "submitted" && second.status === "submitted") {
      assert.equal(second.operation.operation_id, first.operation.operation_id);
    }

    // Once terminal settlement is observed, the entry is released and a new write is allowed.
    opState = "succeeded";
    const settled = await run();
    assert.equal(settled.status, "submitted");
    if (settled.status === "submitted") {
      assert.equal(settled.operation.state, "succeeded");
    }
    const fresh = await run();
    assert.equal(fresh.status, "submitted");
    if (fresh.status === "submitted") {
      assert.equal(fresh.operation.operation_id, "op-2");
    }
  } finally {
    host.dispose();
  }
});

function makeReview38Host(
  loginEpoch: string,
  nextRevision: () => number,
  onDelete: (call: { key: string; payload: Record<string, unknown>; index: number }) => Promise<Response> | Response,
  previewToken = "tok-original",
) {
  let resolves = 0;
  let deletes = 0;
  return createPluginHostSdk({
    descriptor: makeDescriptor(), surfaceId: "main", session: ADMIN_SESSION, loginEpoch,
    theme: "silver", getPluginRevision: () => "9",
    navigate: () => {}, notifyToast: () => {}, openConfirm: async () => true, openDialog: () => () => {},
    fetchImpl: async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : {};
      if (url.endsWith("/ui/query") && body.name === "handles.resolve") {
        return Response.json({ ok: true, data: { handle: `uh1.files-${resolves++}`, kind: "owned_download", target_id: "tf-x", target_kind: "task_fact", revision: nextRevision(), expires_at: "2030-01-01T00:00:00Z" } });
      }
      if (url.endsWith("/commands")) {
        if (body.kind === "downloader.prepare-cleanup") {
          return Response.json({ ok: true, data: { operation_id: "op-p", state: "succeeded" } });
        }
        const key = new Headers(init?.headers).get("Idempotency-Key");
        assert.ok(key);
        return onDelete({ key, payload: (body.payload ?? {}) as Record<string, unknown>, index: ++deletes });
      }
      if (url.includes("/plugin-operations/op-p")) {
        return Response.json({ ok: true, data: { operation_id: "op-p", state: "succeeded", result: { plan_handle: "plan-x" } } });
      }
      if (url.includes("/plugin-operations/op-del-files")) {
        return Response.json({ ok: true, data: { operation_id: "op-del-files", state: "running" } });
      }
      if (url.includes("/brush-cleanup-preview")) {
        return Response.json({ ok: true, data: { plan_handle: "plan-x", revision: 5, confirmation_token: previewToken, total_retained_bytes: 128, tasks: [{ paths: ["/tmp/x.mkv"] }] } });
      }
      throw new Error(`Unexpected fetch: ${url}`);
    },
  });
}

test("review_38_reresolve_after_prepare", async () => {
  let deletePosts = 0;
  let firstKey: string | null = null;
  let firstPayload: Record<string, unknown> | null = null;
  let releaseFirst!: () => void;
  const firstGate = new Promise<void>((r) => { releaseFirst = r; });

  const h = makeReview38Host("user-admin-1:epoch-r38-files", () => (deletePosts ? 5 : 4), async ({ key, payload, index }) => {
    deletePosts = index;
    if (index === 1) {
      firstKey = key;
      firstPayload = structuredClone(payload);
      await firstGate;
      throw new TypeError("network drop after delete accepted");
    }
    assert.equal(key, firstKey, "retry must reuse exact idempotency key");
    assert.deepEqual(payload, firstPayload, "retry must replay exact payload and confirmation_token");
    return Response.json({ ok: true, data: { operation_id: "op-del-files", state: "queued" } });
  });
  try {
    const task = await h.sdk.objects.resolve("owned_download", "tf-x");
    const p1 = h.sdk.downloads.cleanup({ owned_task_handles: [task.handle], mode: "files" });
    await Promise.resolve();
    await Promise.resolve();
    const p2 = h.sdk.downloads.cleanup({ owned_task_handles: [task.handle], mode: "files" });
    releaseFirst();
    const [r1, r2] = await Promise.allSettled([p1, p2]);
    assert.equal(r1.status, "rejected");
    assert.equal(r2.status, "rejected");
    assert.equal(deletePosts, 1, "double click must coalesce to one in-flight POST");

    const renewed = await h.sdk.objects.resolve("owned_download", "tf-x");
    const recovered = await h.sdk.downloads.cleanup({ owned_task_handles: [renewed.handle], mode: "files" });
    assert.equal(recovered.status, "submitted");
    if (recovered.status === "submitted") assert.equal(recovered.operation.operation_id, "op-del-files");
    assert.equal(deletePosts, 2);

    const polled = await h.sdk.downloads.cleanup({ owned_task_handles: [renewed.handle], mode: "files" });
    assert.equal(polled.status, "submitted");
    if (polled.status === "submitted") assert.equal(polled.operation.operation_id, "op-del-files");
    assert.equal(deletePosts, 2, "accepted operation must poll without re-POSTing");
  } finally {
    h.dispose();
  }
});

test("review_38_unrelated_revision", async () => {
  let deletePosts = 0;
  const h = makeReview38Host("user-admin-1:epoch-r38-rev6", () => (deletePosts ? 6 : 4), ({ index }) => {
    deletePosts = index;
    throw new TypeError("network drop after delete accepted");
  });
  try {
    const task = await h.sdk.objects.resolve("owned_download", "tf-x");
    await assert.rejects(() => h.sdk.downloads.cleanup({ owned_task_handles: [task.handle], mode: "files" }), { code: "result-unknown" });
    const renewed = await h.sdk.objects.resolve("owned_download", "tf-x");
    await assert.rejects(() => h.sdk.downloads.cleanup({ owned_task_handles: [renewed.handle], mode: "files" }), { code: "result-unknown" });
    assert.equal(deletePosts, 1);
  } finally {
    h.dispose();
  }
});

test("review_38_renew_reload", async () => {
  const prevStorage = Object.getOwnPropertyDescriptor(globalThis, "sessionStorage");
  const storage = makeMemoryStorage();
  Object.defineProperty(globalThis, "sessionStorage", { value: storage, configurable: true });
  try {
    let deletePosts = 0;
    const token = "secret-confirm-token-r38";
    const mk = () => makeReview38Host("user-admin-1:epoch-r38-reload", () => (deletePosts ? 5 : 4), ({ index }) => {
      deletePosts = index;
      throw new TypeError("network drop after delete accepted");
    }, token);
    const h1 = mk();
    const t1 = await h1.sdk.objects.resolve("owned_download", "tf-x");
    await assert.rejects(() => h1.sdk.downloads.cleanup({ owned_task_handles: [t1.handle], mode: "files" }), { code: "result-unknown" });
    for (let i = 0; i < storage.length; i += 1) {
      const k = storage.key(i)!;
      assert.ok(!(storage.getItem(k) ?? "").includes(token), `token leaked into ${k}`);
    }
    h1.dispose();

    const h2 = mk();
    try {
      const t2 = await h2.sdk.objects.resolve("owned_download", "tf-x");
      await assert.rejects(() => h2.sdk.downloads.cleanup({ owned_task_handles: [t2.handle], mode: "files" }), { code: "result-unknown" });
      assert.equal(deletePosts, 1);
    } finally {
      h2.dispose();
    }
  } finally {
    if (prevStorage) Object.defineProperty(globalThis, "sessionStorage", prevStorage);
    else delete (globalThis as { sessionStorage?: Storage }).sessionStorage;
  }
});
