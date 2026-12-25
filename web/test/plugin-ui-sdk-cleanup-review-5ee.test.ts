import "./plugin-ui-env";
import assert from "node:assert/strict";
import test from "node:test";
import { createPluginHostSdk } from "../lib/plugins/sdk";
import { ADMIN_SESSION, makeDescriptor } from "./plugin-ui-sdk-host-fixture";

function gate() {
  let release!: () => void;
  const promise = new Promise<void>((resolve) => {
    release = resolve;
  });
  return { promise, release };
}

function host(surfaceId: string, epoch: string, fetchCommand: () => Promise<Response>) {
  return createPluginHostSdk({
    descriptor: makeDescriptor(),
    surfaceId,
    session: ADMIN_SESSION,
    loginEpoch: epoch,
    theme: "silver",
    getPluginRevision: () => "9",
    navigate: () => {},
    notifyToast: () => {},
    openDialog: () => () => {},
    openConfirm: async () => true,
    fetchImpl: async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.endsWith("/ui/query")) {
        const id = JSON.parse(String(init?.body)).input.id;
        return Response.json({
          ok: true,
          data: {
            handle: "uh1." + id,
            kind: "owned_download",
            target_id: id,
            target_kind: "task_fact",
            revision: 2,
            expires_at: "2030-01-01T00:00:00Z",
          },
        });
      }
      if (url.endsWith("/commands")) return fetchCommand();
      throw new Error(url);
    },
  });
}

const accepted = (id: string) =>
  Response.json(
    {
      ok: true,
      data: { operation_id: id, state: "queued" },
    },
    { status: 202 },
  );

test("review_5ee_joiner_disposed", async () => {
  const sent = gate(),
    reply = gate();
  const fetchCommand = async () => {
    sent.release();
    await reply.promise;
    return accepted("op-first");
  };
  const a = host("main", "joiner", fetchCommand);
  const b = host("widget", "joiner", fetchCommand);
  try {
    const tA = await a.sdk.objects.resolve("owned_download", "shared");
    const tB = await b.sdk.objects.resolve("owned_download", "shared");
    const first = a.sdk.downloads.cleanup({ owned_task_handles: [tA.handle], mode: "task-only" });
    await sent.promise;
    const second = b.sdk.downloads.cleanup({ owned_task_handles: [tB.handle], mode: "task-only" });
    b.dispose();
    reply.release();
    const outcomes = await Promise.allSettled([first, second]);
    assert.equal(outcomes[0].status, "fulfilled");
    assert.equal(outcomes[1].status, "rejected", JSON.stringify(outcomes));
    assert.equal((outcomes[1].reason as { code?: string }).code, "host-disposed");
  } finally {
    a.dispose();
    b.dispose();
  }
});

test("review_5ee_joiner_switched_and_initiator_disposed", async () => {
  const sent = gate(),
    reply = gate();
  const fetchCommand = async () => {
    sent.release();
    await reply.promise;
    return accepted("op-shared-2");
  };
  const a = host("main", "joiner2", fetchCommand);
  const b = host("widget", "joiner2", fetchCommand);
  try {
    const tA = await a.sdk.objects.resolve("owned_download", "shared2");
    const tB = await b.sdk.objects.resolve("owned_download", "shared2");
    const first = a.sdk.downloads.cleanup({ owned_task_handles: [tA.handle], mode: "task-only" });
    await sent.promise;
    const second = b.sdk.downloads.cleanup({ owned_task_handles: [tB.handle], mode: "task-only" });
    a.dispose();
    b.notifyEnvironmentChange({ user: { id: "user-b", name: "User B" } });
    reply.release();
    const outcomes = await Promise.allSettled([first, second]);
    assert.equal(outcomes[0].status, "rejected");
    assert.equal((outcomes[0].reason as { code?: string }).code, "host-disposed");
    assert.equal(outcomes[1].status, "rejected");
    assert.equal((outcomes[1].reason as { code?: string }).code, "host-disposed");
  } finally {
    a.dispose();
    b.dispose();
  }
});

test("review_5ee_late_response_preserves_new_handle", async () => {
  const sent = gate(),
    reply = gate();
  const a = host("main", "switch", async () => {
    sent.release();
    await reply.promise;
    return accepted("op");
  });
  try {
    const old = await a.sdk.objects.resolve("owned_download", "before");
    const first = a.sdk.downloads.cleanup({ owned_task_handles: [old.handle], mode: "task-only" });
    await sent.promise;
    a.notifyEnvironmentChange({ user: { id: "user-b", name: "User B" } });
    const next = await a.sdk.objects.resolve("owned_download", "after");
    reply.release();
    await assert.rejects(first, { code: "host-disposed" });
    const second = await a.sdk.downloads.cleanup({ owned_task_handles: [next.handle], mode: "task-only" });
    assert.equal(second.status, "submitted");
  } finally {
    a.dispose();
  }
});

test("review_5ee_aba_late_response_preserves_new_handle", async () => {
  let count = 0;
  const sent1 = gate(),
    reply1 = gate();
  const a = host("main", "aba", async () => {
    count += 1;
    if (count === 1) {
      sent1.release();
      await reply1.promise;
      return accepted("op-1");
    }
    return accepted("op-2");
  });
  try {
    const old = await a.sdk.objects.resolve("owned_download", "aba-old");
    const first = a.sdk.downloads.cleanup({ owned_task_handles: [old.handle], mode: "task-only" });
    await sent1.promise;
    a.notifyEnvironmentChange({ user: { id: "user-b", name: "User B" } });
    a.notifyEnvironmentChange({ user: { id: ADMIN_SESSION.id, name: ADMIN_SESSION.nickname } });
    const next = await a.sdk.objects.resolve("owned_download", "aba-new");
    reply1.release();
    await assert.rejects(first, { code: "host-disposed" });
    const second = await a.sdk.downloads.cleanup({ owned_task_handles: [next.handle], mode: "task-only" });
    assert.equal(second.status, "submitted");
  } finally {
    a.dispose();
  }
});

test("review_0d_initiator_disposed", async () => {
  const sent = gate(),
    reply = gate();
  const fetchCommand = async () => {
    sent.release();
    await reply.promise;
    return accepted("op-first");
  };
  const a = host("main", "keepjoiner", fetchCommand);
  const b = host("widget", "keepjoiner", fetchCommand);
  try {
    const tA = await a.sdk.objects.resolve("owned_download", "shared");
    const tB = await b.sdk.objects.resolve("owned_download", "shared");
    const first = a.sdk.downloads.cleanup({ owned_task_handles: [tA.handle], mode: "task-only" });
    await sent.promise;
    const second = b.sdk.downloads.cleanup({ owned_task_handles: [tB.handle], mode: "task-only" });
    a.dispose();
    reply.release();
    const outcomes = await Promise.allSettled([first, second]);
    assert.equal(outcomes[0].status, "rejected");
    assert.equal((outcomes[0].reason as { code?: string }).code, "host-disposed");
    assert.equal(outcomes[1].status, "fulfilled", JSON.stringify(outcomes));
    assert.equal(outcomes[1].value.status, "submitted");
    if (outcomes[1].value.status === "submitted") {
      assert.equal(outcomes[1].value.operation.operation_id, "op-first");
    }
  } finally {
    a.dispose();
    b.dispose();
  }
});

test("review_0d_initiator_disposed_uncertain_persists_unknown_for_joiner", async () => {
  const sent = gate(),
    reply = gate();
  const seenKeys: string[] = [];
  let attempt = 0;
  const makeHost = (surfaceId: string) =>
    createPluginHostSdk({
      descriptor: makeDescriptor(),
      surfaceId,
      session: ADMIN_SESSION,
      loginEpoch: "keepjoiner-unknown",
      theme: "silver",
      getPluginRevision: () => "9",
      navigate: () => {},
      notifyToast: () => {},
      openDialog: () => () => {},
      openConfirm: async () => true,
      fetchImpl: async (input, init) => {
        const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        if (url.endsWith("/ui/query")) {
          const id = JSON.parse(String(init?.body)).input.id;
          return Response.json({
            ok: true,
            data: {
              handle: "uh1." + id,
              kind: "owned_download",
              target_id: id,
              target_kind: "task_fact",
              revision: 2,
              expires_at: "2030-01-01T00:00:00Z",
            },
          });
        }
        if (url.endsWith("/commands")) {
          const headers = new Headers(init?.headers);
          seenKeys.push(headers.get("Idempotency-Key") ?? "");
          attempt += 1;
          if (attempt === 1) {
            sent.release();
            await reply.promise;
            return new Response(JSON.stringify({ ok: false, error: { code: "internal", message: "boom" } }), {
              status: 500,
              headers: { "Content-Type": "application/json" },
            });
          }
          return accepted("op-recovered");
        }
        throw new Error(url);
      },
    });
  const a = makeHost("main");
  const b = makeHost("widget");
  try {
    const tA = await a.sdk.objects.resolve("owned_download", "shared-unk");
    const tB = await b.sdk.objects.resolve("owned_download", "shared-unk");
    const first = a.sdk.downloads.cleanup({ owned_task_handles: [tA.handle], mode: "task-only" });
    await sent.promise;
    const second = b.sdk.downloads.cleanup({ owned_task_handles: [tB.handle], mode: "task-only" });
    a.dispose();
    reply.release();
    const outcomes = await Promise.allSettled([first, second]);
    assert.equal(outcomes[0].status, "rejected");
    assert.equal((outcomes[0].reason as { code?: string }).code, "host-disposed");
    assert.equal(outcomes[1].status, "rejected");
    assert.equal((outcomes[1].reason as { code?: string }).code, "result-unknown");

    const retry = await b.sdk.downloads.cleanup({ owned_task_handles: [tB.handle], mode: "task-only" });
    assert.equal(retry.status, "submitted");
    if (retry.status === "submitted") {
      assert.equal(retry.operation.operation_id, "op-recovered");
    }
    assert.equal(seenKeys.length, 2);
    assert.ok(seenKeys[0] && seenKeys[0] === seenKeys[1], JSON.stringify(seenKeys));
  } finally {
    a.dispose();
    b.dispose();
  }
});

test("review_0d_initiator_disposed_during_prepare_keeps_joiner_alive", async () => {
  const prepSent = gate(),
    prepReply = gate();
  const makeHost = (surfaceId: string) =>
    createPluginHostSdk({
      descriptor: makeDescriptor(),
      surfaceId,
      session: ADMIN_SESSION,
      loginEpoch: "keepjoiner-prep",
      theme: "silver",
      getPluginRevision: () => "9",
      navigate: () => {},
      notifyToast: () => {},
      openDialog: () => () => {},
      openConfirm: async () => false,
      fetchImpl: async (input, init) => {
        const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        const ok = (data: unknown) => Response.json({ ok: true, data });
        if (url.endsWith("/ui/query")) {
          const id = JSON.parse(String(init?.body)).input.id;
          return ok({
            handle: "uh1." + id,
            kind: "owned_download",
            revision: 2,
            target_id: id,
            target_kind: "task_fact",
            expires_at: "2030-01-01T00:00:00Z",
          });
        }
        if (url.endsWith("/commands") && JSON.parse(String(init?.body)).kind === "downloader.prepare-cleanup") {
          prepSent.release();
          await prepReply.promise;
          return Response.json({ ok: true, data: { operation_id: "op-prep-1", state: "succeeded" } }, { status: 202 });
        }
        if (url.includes("/plugin-operations/op-prep-1")) {
          return ok({ operation_id: "op-prep-1", state: "succeeded", result: { plan_handle: "plan-1" } });
        }
        if (url.includes("/brush-cleanup-preview")) {
          return ok({
            plan_handle: "plan-1",
            revision: 5,
            confirmation_token: "fixture",
            total_retained_bytes: 64,
            tasks: [{ paths: ["/tmp/p.mkv"] }],
          });
        }
        throw new Error(url);
      },
    });
  const a = makeHost("main");
  const b = makeHost("widget");
  try {
    const tA = await a.sdk.objects.resolve("owned_download", "shared-prep");
    const tB = await b.sdk.objects.resolve("owned_download", "shared-prep");
    const first = a.sdk.downloads.cleanup({ owned_task_handles: [tA.handle], mode: "files" });
    await prepSent.promise;
    const second = b.sdk.downloads.cleanup({ owned_task_handles: [tB.handle], mode: "files" });
    a.dispose();
    prepReply.release();
    const outcomes = await Promise.allSettled([first, second]);
    assert.equal(outcomes[0].status, "rejected");
    assert.equal((outcomes[0].reason as { code?: string }).code, "host-disposed");
    assert.equal(outcomes[1].status, "fulfilled", JSON.stringify(outcomes));
    assert.equal(outcomes[1].value.status, "cancelled");
  } finally {
    a.dispose();
    b.dispose();
  }
});

test("review_0d_initiator_disposed_during_operation_reconcile_keeps_joiner_alive", async () => {
  const getSent = gate(),
    getReply = gate();
  let getCalls = 0;
  const makeHost = (surfaceId: string) =>
    createPluginHostSdk({
      descriptor: makeDescriptor(),
      surfaceId,
      session: ADMIN_SESSION,
      loginEpoch: "keepjoiner-reconcile",
      theme: "silver",
      getPluginRevision: () => "9",
      navigate: () => {},
      notifyToast: () => {},
      openDialog: () => () => {},
      openConfirm: async () => true,
      fetchImpl: async (input, init) => {
        const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        if (url.endsWith("/ui/query")) {
          const id = JSON.parse(String(init?.body)).input.id;
          return Response.json({
            ok: true,
            data: {
              handle: "uh1." + id,
              kind: "owned_download",
              target_id: id,
              target_kind: "task_fact",
              revision: 2,
              expires_at: "2030-01-01T00:00:00Z",
            },
          });
        }
        if (url.endsWith("/commands")) {
          return accepted("op-reconcile-1");
        }
        if (url.includes("/plugin-operations/op-reconcile-1")) {
          getCalls += 1;
          getSent.release();
          await getReply.promise;
          return Response.json({
            ok: true,
            data: { operation_id: "op-reconcile-1", state: "succeeded", revision: "3" },
          });
        }
        throw new Error(url);
      },
    });
  const a = makeHost("main");
  const b = makeHost("widget");
  try {
    const tA = await a.sdk.objects.resolve("owned_download", "shared-rec");
    const tB = await b.sdk.objects.resolve("owned_download", "shared-rec");
    const submitted = await a.sdk.downloads.cleanup({ owned_task_handles: [tA.handle], mode: "task-only" });
    assert.equal(submitted.status, "submitted");

    const first = a.sdk.downloads.cleanup({ owned_task_handles: [tA.handle], mode: "task-only" });
    await getSent.promise;
    const second = b.sdk.downloads.cleanup({ owned_task_handles: [tB.handle], mode: "task-only" });
    a.dispose();
    getReply.release();
    const outcomes = await Promise.allSettled([first, second]);
    assert.equal(getCalls, 1);
    assert.equal(outcomes[0].status, "rejected");
    assert.equal((outcomes[0].reason as { code?: string }).code, "host-disposed");
    assert.equal(outcomes[1].status, "fulfilled", JSON.stringify(outcomes));
    if (outcomes[1].status === "fulfilled" && outcomes[1].value.status === "submitted") {
      assert.equal(outcomes[1].value.operation.operation_id, "op-reconcile-1");
      assert.equal(outcomes[1].value.operation.state, "succeeded");
    }
  } finally {
    a.dispose();
    b.dispose();
  }
});

test("review_0d_all_disposed_does_not_persist_stale_acceptance", async () => {
  const sent = gate(),
    reply = gate();
  const fetchCommand = async () => {
    sent.release();
    await reply.promise;
    return accepted("op-stale-gone");
  };
  const a = host("main", "allgone", fetchCommand);
  const b = host("widget", "allgone", fetchCommand);
  try {
    const tA = await a.sdk.objects.resolve("owned_download", "shared-gone");
    const tB = await b.sdk.objects.resolve("owned_download", "shared-gone");
    const first = a.sdk.downloads.cleanup({ owned_task_handles: [tA.handle], mode: "task-only" });
    await sent.promise;
    const second = b.sdk.downloads.cleanup({ owned_task_handles: [tB.handle], mode: "task-only" });
    a.dispose();
    b.dispose();
    reply.release();
    const outcomes = await Promise.allSettled([first, second]);
    assert.equal(outcomes[0].status, "rejected");
    assert.equal((outcomes[0].reason as { code?: string }).code, "host-disposed");
    assert.equal(outcomes[1].status, "rejected");
    assert.equal((outcomes[1].reason as { code?: string }).code, "host-disposed");
    for (let i = 0; i < sessionStorage.length; i += 1) {
      const k = sessionStorage.key(i) ?? "";
      if (k.includes("allgone")) {
        const val = sessionStorage.getItem(k) ?? "";
        assert.ok(!val.includes("op-stale-gone"), val);
      }
    }
  } finally {
    a.dispose();
    b.dispose();
  }
});
