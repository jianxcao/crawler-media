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

test("review_284_invalid_state", async () => {
  const cases: Array<() => Response> = [
    () =>
      Response.json(
        { ok: true, data: { operation_id: "op-test", state: "unexpected-status" } },
        { status: 202 },
      ),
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
        const url =
          typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        if (url.endsWith("/commands")) return makeResp();
        throw new Error(`Unexpected fetch: ${url}`);
      },
    });
    try {
      await assert.rejects(
        () =>
          h.sdk.commands.submit("site.check-in", { site_id: "s-1" } as never, {
            idempotencyKey: `ik-${idx}`,
            expectedRevision: "1",
          }),
        (err: unknown) => (err as { code?: string }).code === "result-unknown",
        `case ${idx} must throw result-unknown`,
      );
    } finally {
      h.dispose();
    }
  }

  // All 10 valid OperationState values (including "unknown") are accepted.
  const validStates = [
    "queued",
    "running",
    "waiting",
    "blocked",
    "succeeded",
    "rejected",
    "deferred",
    "failed",
    "cancelled",
    "unknown",
  ];
  for (const [idx, st] of validStates.entries()) {
    const h = createPluginHostSdk({
      descriptor: makeDescriptor(),
      surfaceId: "main",
      session: ADMIN_SESSION,
      loginEpoch: `user-admin-1:valid-${idx}`,
      theme: "silver",
      getPluginRevision: () => "9",
      navigate: () => {},
      notifyToast: () => {},
      openConfirm: async () => true,
      openDialog: () => () => {},
      fetchImpl: async () =>
        Response.json(
          { ok: true, data: { operation_id: `op-ok-${idx}`, state: st } },
          { status: 202 },
        ),
    });
    try {
      const ref = await h.sdk.commands.submit("site.check-in", { site_id: "s-1" } as never, {
        idempotencyKey: `ik-ok-${idx}`,
        expectedRevision: "1",
      });
      assert.equal(ref.state, st);
    } finally {
      h.dispose();
    }
  }
});

test("review_284_surface_overwrite", async () => {
  const prevStorage = Object.getOwnPropertyDescriptor(globalThis, "sessionStorage");
  Object.defineProperty(globalThis, "sessionStorage", {
    value: makeMemoryStorage(),
    configurable: true,
  });
  const accepted = new Map<string, string>();
  const make = (surfaceId: string) =>
    createPluginHostSdk({
      descriptor: makeDescriptor(),
      surfaceId,
      session: ADMIN_SESSION,
      loginEpoch: "user-admin-1:multi",
      theme: "silver",
      getPluginRevision: () => "9",
      navigate: () => {},
      notifyToast: () => {},
      openDialog: () => () => {},
      openConfirm: async () => true,
      fetchImpl: async (input, init) => {
        const url =
          typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        if (url.endsWith("/ui/query")) {
          const target = JSON.parse(String(init?.body)).input.id;
          assert.ok(target);
          return Response.json({
            ok: true,
            data: {
              handle: "uh1." + target,
              kind: "owned_download",
              target_id: target,
              target_kind: "task_fact",
              revision: 2,
              expires_at: "2030-01-01T00:00:00Z",
            },
          });
        }
        if (url.endsWith("/commands")) {
          const key = new Headers(init?.headers).get("Idempotency-Key");
          assert.ok(key);
          if (!accepted.has(key)) accepted.set(key, "op-" + (accepted.size + 1));
          return Response.json(
            { ok: true, data: { operation_id: accepted.get(key), state: "queued" } },
            { status: 202 },
          );
        }
        if (url.includes("/plugin-operations/")) {
          return Response.json({
            ok: true,
            data: { operation_id: url.split("/").at(-1), state: "running" },
          });
        }
        throw new Error(url);
      },
    });
  async function submit(host: ReturnType<typeof make>, target: string) {
    const task = await host.sdk.objects.resolve("owned_download", target);
    const result = await host.sdk.downloads.cleanup({
      owned_task_handles: [task.handle],
      mode: "task-only",
    });
    if (result.status !== "submitted") throw new Error(result.status);
    return result.operation.operation_id;
  }
  const a = make("main");
  const b = make("widget");
  try {
    await submit(a, "tf-a");
    const original = await submit(b, "tf-b");
    await submit(a, "tf-c");
    a.dispose();
    b.dispose();
    const refreshed = make("widget");
    try {
      assert.equal(await submit(refreshed, "tf-b"), original);
    } finally {
      refreshed.dispose();
    }
  } finally {
    if (prevStorage) Object.defineProperty(globalThis, "sessionStorage", prevStorage);
    else Reflect.deleteProperty(globalThis, "sessionStorage");
  }
});

test("review_284_surface_coordination_edge_cases", async () => {
  const prevStorage = Object.getOwnPropertyDescriptor(globalThis, "sessionStorage");
  // Unavailable storage must still share state across surfaces in memory.
  Object.defineProperty(globalThis, "sessionStorage", { value: undefined, configurable: true });
  let commandsSubmitted = 0;
  let releaseFirst!: () => void;
  const firstGate = new Promise<void>((resolve) => {
    releaseFirst = resolve;
  });
  const make = (surfaceId: string, userId = "admin-1") =>
    createPluginHostSdk({
      descriptor: makeDescriptor(),
      surfaceId,
      session: { ...ADMIN_SESSION, id: userId },
      loginEpoch: `epoch:${userId}`,
      theme: "silver",
      getPluginRevision: () => "9",
      navigate: () => {},
      notifyToast: () => {},
      openDialog: () => () => {},
      openConfirm: async () => true,
      fetchImpl: async (input, init) => {
        const url =
          typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        if (url.endsWith("/ui/query")) {
          const target = JSON.parse(String(init?.body)).input.id;
          return Response.json({
            ok: true,
            data: {
              handle: "uh1." + target,
              kind: "owned_download",
              target_id: target,
              target_kind: "task_fact",
              revision: 2,
              expires_at: "2030-01-01T00:00:00Z",
            },
          });
        }
        if (url.endsWith("/commands")) {
          commandsSubmitted += 1;
          const opNum = commandsSubmitted;
          if (opNum === 1) await firstGate;
          return Response.json(
            { ok: true, data: { operation_id: `op-${opNum}`, state: "queued" } },
            { status: 202 },
          );
        }
        if (url.includes("/plugin-operations/")) {
          return Response.json({
            ok: true,
            data: { operation_id: url.split("/").at(-1), state: "running" },
          });
        }
        throw new Error(url);
      },
    });

  const a = make("main", "user-a");
  const b = make("widget", "user-a");
  try {
    const tA = await a.sdk.objects.resolve("owned_download", "tf-shared");
    const tB = await b.sdk.objects.resolve("owned_download", "tf-shared");
    // Concurrent same-target calls across A and B coalesce into a single command submission.
    const pA = a.sdk.downloads.cleanup({ owned_task_handles: [tA.handle], mode: "task-only" });
    await Promise.resolve();
    await Promise.resolve();
    const pB = b.sdk.downloads.cleanup({ owned_task_handles: [tB.handle], mode: "task-only" });
    releaseFirst();
    const [rA, rB] = await Promise.all([pA, pB]);
    assert.equal(commandsSubmitted, 1);
    assert.equal(rA.status, "submitted");
    assert.equal(rB.status, "submitted");

    // Disposing A must not clear B's active tracking map.
    a.dispose();
    const afterDispose = await b.sdk.downloads.cleanup({
      owned_task_handles: [tB.handle],
      mode: "task-only",
    });
    assert.equal(commandsSubmitted, 1);
    assert.equal(afterDispose.status, "submitted");
    if (afterDispose.status === "submitted") {
      assert.equal(afterDispose.operation.operation_id, "op-1");
    }

    // Switching actor on B isolates the new user's target map.
    b.notifyEnvironmentChange({ user: { id: "user-b", name: "User B" } });
    const tB2 = await b.sdk.objects.resolve("owned_download", "tf-shared");
    const rUserB = await b.sdk.downloads.cleanup({
      owned_task_handles: [tB2.handle],
      mode: "task-only",
    });
    assert.equal(commandsSubmitted, 2);
    assert.equal(rUserB.status, "submitted");
    if (rUserB.status === "submitted") {
      assert.equal(rUserB.operation.operation_id, "op-2");
    }
  } finally {
    a.dispose();
    b.dispose();
    if (prevStorage) Object.defineProperty(globalThis, "sessionStorage", prevStorage);
    else Reflect.deleteProperty(globalThis, "sessionStorage");
  }
});
