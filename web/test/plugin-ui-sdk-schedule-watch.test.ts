import "./plugin-ui-env";

import assert from "node:assert/strict";
import test from "node:test";

import { isSdkError } from "@crawler-media/plugin-ui-sdk";
import { createPluginHostSdk } from "../lib/plugins/sdk";
import { ADMIN_SESSION, makeDescriptor } from "./plugin-ui-sdk-host-fixture";

function deferred<T>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function setDocumentVisibility(state: "visible" | "hidden") {
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => state,
  });
}

function emitVisibilityChange() {
  document.dispatchEvent(new Event("visibilitychange"));
}

async function flushMicrotasks() {
  for (let i = 0; i < 4; i += 1) {
    await new Promise<void>((resolve) => setImmediate(resolve));
  }
}

test("schedule commands match host payloads", async () => {
  const calls: Array<{ url: string; method: string; headers: Headers; body: unknown }> = [];
  const handle = createPluginHostSdk({
    descriptor: makeDescriptor(),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "user-admin-1:epoch-1",
    theme: "silver",
    navigate: () => {},
    notifyToast: () => {},
    openConfirm: async () => true,
    openDialog: () => () => {},
    getPluginRevision: () => "4",
    fetchImpl: async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      calls.push({
        url,
        method: init?.method ?? "GET",
        headers: new Headers(init?.headers),
        body: typeof init?.body === "string" ? JSON.parse(init.body) : null,
      });
      return Response.json({ ok: true, data: { operation_id: "op-sched", state: "queued" } }, { status: 202 });
    },
  });

  try {
    await handle.sdk.commands.submit(
      "schedule.set",
      {
        task_id: "sync",
        interval_secs: 900,
        enabled: true,
        expected_revision: 3,
      },
      { expectedRevision: "4", idempotencyKey: "k-set" },
    );
    await handle.sdk.commands.submit(
      "schedule.disable",
      {
        handle: "sync",
        revision: 3,
      },
      { expectedRevision: "4", idempotencyKey: "k-disable" },
    );

    assert.equal(calls.length, 2);
    assert.equal(calls[0].method, "POST");
    assert.equal(calls[0].headers.get("If-Match"), '"4"');
    assert.equal(calls[0].headers.get("Idempotency-Key"), "k-set");
    assert.deepEqual(calls[0].body, {
      kind: "schedule.set",
      payload: {
        task_id: "sync",
        interval_secs: 900,
        enabled: true,
        expected_revision: 3,
      },
    });
    assert.equal(calls[1].headers.get("If-Match"), '"4"');
    assert.equal(calls[1].headers.get("Idempotency-Key"), "k-disable");
    assert.deepEqual(calls[1].body, {
      kind: "schedule.disable",
      payload: {
        handle: "sync",
        revision: 3,
      },
    });

    // Host rejects unsafe or non-integer schedule revisions/intervals before sending HTTP.
    const unsafeCases: Array<{ kind: "schedule.set" | "schedule.disable"; payload: unknown }> = [
      {
        kind: "schedule.set",
        payload: { task_id: "sync", interval_secs: 900, enabled: true, expected_revision: Number.MAX_SAFE_INTEGER + 1 },
      },
      {
        kind: "schedule.set",
        payload: { task_id: "sync", interval_secs: 900, enabled: true, expected_revision: 1.5 },
      },
      {
        kind: "schedule.set",
        payload: { task_id: "sync", interval_secs: 900, enabled: true, expected_revision: -1 },
      },
      {
        kind: "schedule.set",
        payload: { task_id: "sync", interval_secs: 900, enabled: true, expected_revision: "3" },
      },
      {
        kind: "schedule.set",
        payload: { task_id: "sync", interval_secs: Number.MAX_SAFE_INTEGER + 1, enabled: true, expected_revision: 0 },
      },
      {
        kind: "schedule.set",
        payload: { task_id: "sync", interval_secs: 120.5, enabled: true, expected_revision: 0 },
      },
      {
        kind: "schedule.disable",
        payload: { handle: "sync", revision: Number.MAX_SAFE_INTEGER + 1 },
      },
      {
        kind: "schedule.disable",
        payload: { handle: "sync", revision: 2.25 },
      },
      {
        kind: "schedule.disable",
        payload: { handle: "sync", revision: -1 },
      },
      {
        kind: "schedule.disable",
        payload: { handle: "sync", revision: "3" },
      },
    ];
    for (const bad of unsafeCases) {
      await assert.rejects(
        () => handle.sdk.commands.submit(bad.kind, bad.payload as never, { expectedRevision: "4", idempotencyKey: "k-bad" }),
        (err: unknown) => isSdkError(err) && err.code === "request-failed",
      );
    }
    assert.equal(calls.length, 2, "unsafe payloads must not reach fetch");
  } finally {
    handle.dispose();
  }
});

test("watch stops on stale-generation after 1 request and notifies once", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  setDocumentVisibility("visible");
  const received: string[] = [];
  const toasts: Array<{ message: string; level?: string }> = [];
  const generations: string[] = [];

  const handle = createPluginHostSdk({
    descriptor: makeDescriptor(),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "user-admin-1:epoch-1",
    theme: "silver",
    navigate: () => {},
    notifyToast: (msg) => toasts.push(msg),
    openConfirm: async () => true,
    openDialog: () => () => {},
    getPluginRevision: () => "4",
    fetchImpl: async (_, init) => {
      generations.push(new Headers(init?.headers).get("X-Plugin-Generation") ?? "");
      return Response.json(
        { ok: false, error: { code: "plugin.stale_generation", message: "stale generation" } },
        { status: 409 },
      );
    },
  });

  const stop = handle.sdk.operations.watch("op-99", (op) => received.push(op.state));
  try {
    await flushMicrotasks();
    t.mock.timers.tick(2000);
    await flushMicrotasks();
    assert.equal(generations.length, 1);
    assert.equal(received.length, 0);
    assert.equal(toasts.length, 1);
    assert.equal(toasts[0].level, "error");
    assert.match(toasts[0].message, /重新加载|刷新/);
  } finally {
    stop();
    handle.dispose();
  }
});

test("watch stops on permanent errors (401, 404, permission-denied, stale-handle)", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  setDocumentVisibility("visible");
  const cases = [
    { name: "401", status: 401, code: "auth.unauthorized", message: "unauthorized" },
    { name: "404", status: 404, code: "plugin.operation_missing", message: "not found" },
    { name: "permission-denied", status: 403, code: "plugin.permission_denied", message: "denied" },
    { name: "stale-handle", status: 409, code: "plugin.stale_handle", message: "stale handle" },
  ];

  for (const item of cases) {
    let calls = 0;
    const toasts: Array<{ message: string; level?: string }> = [];
    const received: string[] = [];
    const handle = createPluginHostSdk({
      descriptor: makeDescriptor(),
      surfaceId: "main",
      session: ADMIN_SESSION,
      loginEpoch: "user-admin-1:epoch-1",
      theme: "silver",
      navigate: () => {},
      notifyToast: (msg) => toasts.push(msg),
      openConfirm: async () => true,
      openDialog: () => () => {},
      fetchImpl: async () => {
        calls += 1;
        return Response.json(
          { ok: false, error: { code: item.code, message: item.message } },
          { status: item.status },
        );
      },
    });
    const stop = handle.sdk.operations.watch(`op-${item.name}`, (op) => received.push(op.state));
    try {
      await flushMicrotasks();
      t.mock.timers.tick(2000);
      await flushMicrotasks();
      assert.equal(calls, 1, `${item.name} should stop after 1 request`);
      assert.equal(received.length, 0, `${item.name} must not emit fake terminal state`);
      assert.equal(toasts.length, 1, `${item.name} should notify once`);
    } finally {
      stop();
      handle.dispose();
    }
  }
});

test("hidden_watch_resumes_once", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  setDocumentVisibility("hidden");
  let calls = 0;
  const states: string[] = [];
  const inFlight = deferred<Response>();

  const handle = createPluginHostSdk({
    descriptor: makeDescriptor(),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "user-admin-1:epoch-1",
    theme: "silver",
    navigate: () => {},
    notifyToast: () => {},
    openConfirm: async () => true,
    openDialog: () => () => {},
    fetchImpl: async () => {
      calls += 1;
      if (calls === 1) return inFlight.promise;
      return Response.json({
        ok: true,
        data: { operation_id: "op-vis", state: "succeeded", revision: "2" },
      });
    },
  });

  const stop = handle.sdk.operations.watch("op-vis", (op) => states.push(op.state));
  try {
    await flushMicrotasks();
    t.mock.timers.tick(2000);
    await flushMicrotasks();
    assert.equal(calls, 0, "hidden watch must not poll");

    setDocumentVisibility("visible");
    emitVisibilityChange();
    emitVisibilityChange();
    t.mock.timers.tick(1000);
    await flushMicrotasks();
    assert.equal(calls, 1, "resuming visibility triggers a single in-flight poll");

    inFlight.resolve(
      Response.json({
        ok: true,
        data: { operation_id: "op-vis", state: "running", revision: "1" },
      }),
    );
    await flushMicrotasks();
    assert.deepEqual(states, ["running"]);

    t.mock.timers.tick(500);
    await flushMicrotasks();
    assert.equal(calls, 2);
    assert.deepEqual(states, ["running", "succeeded"]);

    // Stops cleanly after terminal state.
    t.mock.timers.tick(2000);
    await flushMicrotasks();
    assert.equal(calls, 2);
  } finally {
    setDocumentVisibility("visible");
    stop();
    handle.dispose();
  }
});

test("watch_recovers_after_503", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  setDocumentVisibility("visible");
  let calls = 0;
  const states: string[] = [];
  const toasts: Array<{ message: string; level?: string }> = [];

  const handle = createPluginHostSdk({
    descriptor: makeDescriptor(),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "user-admin-1:epoch-1",
    theme: "silver",
    navigate: () => {},
    notifyToast: (msg) => toasts.push(msg),
    openConfirm: async () => true,
    openDialog: () => () => {},
    fetchImpl: async () => {
      calls += 1;
      if (calls === 1) throw new TypeError("network blip");
      if (calls === 2) {
        return Response.json(
          { ok: false, error: { code: "plugin.rate_limited", message: "slow down" } },
          { status: 429 },
        );
      }
      if (calls === 3) {
        return Response.json(
          { ok: false, error: { code: "plugin.busy", message: "temporarily unavailable" } },
          { status: 503 },
        );
      }
      if (calls === 4) {
        return Response.json(
          { ok: false, error: { code: "plugin.operation_not_ready", message: "not ready" } },
          { status: 409 },
        );
      }
      return Response.json({
        ok: true,
        data: { operation_id: "op-rec", state: "succeeded", revision: "5" },
      });
    },
  });

  const stop = handle.sdk.operations.watch("op-rec", (op) => states.push(op.state));
  try {
    await flushMicrotasks();
    for (let i = 0; i < 4; i += 1) {
      t.mock.timers.tick(500);
      await flushMicrotasks();
    }
    assert.equal(calls, 5);
    assert.deepEqual(states, ["succeeded"]);
    assert.equal(toasts.length, 0);

    t.mock.timers.tick(2000);
    await flushMicrotasks();
    assert.equal(calls, 5);
  } finally {
    stop();
    handle.dispose();
  }
});

test("disposed_watch_ignores_late_response", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  setDocumentVisibility("visible");
  const pending = deferred<Response>();
  let calls = 0;
  const states: string[] = [];
  const toasts: Array<{ message: string; level?: string }> = [];

  const handle = createPluginHostSdk({
    descriptor: makeDescriptor(),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "user-admin-1:epoch-1",
    theme: "silver",
    navigate: () => {},
    notifyToast: (msg) => toasts.push(msg),
    openConfirm: async () => true,
    openDialog: () => () => {},
    fetchImpl: async () => {
      calls += 1;
      return pending.promise;
    },
  });

  handle.sdk.operations.watch("op-late", (op) => states.push(op.state));
  await flushMicrotasks();
  assert.equal(calls, 1);

  handle.dispose();
  pending.resolve(
    Response.json(
      { ok: false, error: { code: "plugin.stale_generation", message: "stale generation" } },
      { status: 409 },
    ),
  );
  await flushMicrotasks();
  setDocumentVisibility("hidden");
  emitVisibilityChange();
  setDocumentVisibility("visible");
  emitVisibilityChange();
  t.mock.timers.tick(2000);
  await flushMicrotasks();

  assert.equal(calls, 1);
  assert.equal(states.length, 0);
  assert.equal(toasts.length, 0);
});
