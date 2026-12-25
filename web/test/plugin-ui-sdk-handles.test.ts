import "./plugin-ui-env";

import assert from "node:assert/strict";
import test from "node:test";

import { createPluginHostSdk } from "../lib/plugins/sdk";
import { ADMIN_SESSION, makeDescriptor } from "./plugin-ui-sdk-host-fixture";

test("cleanup_matches_resolved_revision_in_both_modes", async () => {
  const resolveModes = ["query", "objects"] as const;
  const cleanupModes = ["task-only", "files"] as const;

  for (const resolveMode of resolveModes) {
    for (const cleanupMode of cleanupModes) {
      const calls: Array<{ url: string; headers: Headers; body: Record<string, unknown> }> = [];
      let confirmCount = 0;

      const handle = createPluginHostSdk({
        descriptor: makeDescriptor(),
        surfaceId: "main",
        session: ADMIN_SESSION,
        loginEpoch: `user-admin-1:epoch-${resolveMode}-${cleanupMode}`,
        theme: "silver",
        getPluginRevision: () => "9",
        navigate: () => {},
        notifyToast: () => {},
        openConfirm: async () => {
          confirmCount += 1;
          return true;
        },
        openDialog: () => () => {},
        fetchImpl: async (input, init) => {
          const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
          const headers = new Headers(init?.headers);
          const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : {};
          calls.push({ url, headers, body });

          if (url.endsWith("/ui/query") && body.name === "handles.resolve") {
            return Response.json({
              ok: true,
              data: {
                handle: "uh1.download-4",
                kind: "owned_download",
                revision: 4,
                expires_at: "2030-01-01T00:00:00Z",
              },
            });
          }
          if (url.endsWith("/commands")) {
            return Response.json({
              ok: true,
              data: { operation_id: "op-1", state: body.kind === "downloader.prepare-cleanup" ? "succeeded" : "queued" },
            });
          }
          if (url.includes("/plugin-operations/op-1")) {
            return Response.json({
              ok: true,
              data: { operation_id: "op-1", state: "succeeded", result: { plan_handle: "plan-1" } },
            });
          }
          if (url.includes("/brush-cleanup-preview")) {
            return Response.json({
              ok: true,
              data: {
                plan_handle: "plan-1",
                revision: 7,
                confirmation_token: "tok-1",
                total_retained_bytes: 1024,
                tasks: [{ paths: ["/tmp/a.mkv"] }],
              },
            });
          }
          throw new Error(`Unexpected fetch: ${url}`);
        },
      });

      try {
        const task =
          resolveMode === "query"
            ? await handle.sdk.query("handles.resolve", { kind: "owned_download", id: "task-1" })
            : await handle.sdk.objects.resolve("owned_download", "task-1");
        assert.equal(task.revision, "4", `${resolveMode}/${cleanupMode}`);

        const result = await handle.sdk.downloads.cleanup({
          owned_task_handles: [task.handle],
          mode: cleanupMode,
        });
        assert.equal(result.status, "submitted", `${resolveMode}/${cleanupMode}`);
        assert.equal(confirmCount, 1, `${resolveMode}/${cleanupMode}`);

        const cmdCall = calls.find((c) => c.url.endsWith("/commands"));
        assert.ok(cmdCall, `${resolveMode}/${cleanupMode}`);
        assert.equal(cmdCall.headers.get("If-Match"), '"9"', `${resolveMode}/${cleanupMode}`);
        const payload = cmdCall.body.payload as Record<string, unknown>;
        if (cleanupMode === "task-only") {
          assert.equal(cmdCall.body.kind, "downloader.delete-task");
          assert.equal(String(payload.revision), "4");
        } else {
          assert.equal(cmdCall.body.kind, "downloader.prepare-cleanup");
          assert.equal(String(payload.expected_revision), "4");
        }
      } finally {
        handle.dispose();
      }
    }
  }
});

test("stale_or_unrecorded_download_handle_is_rejected_without_confirm_or_submit", async () => {
  let confirmCount = 0;
  let commandCalls = 0;
  let resolveResp: Record<string, unknown> = {
    handle: "uh1.bad-rev",
    kind: "owned_download",
    revision: "not-a-number",
    expires_at: "2030-01-01T00:00:00Z",
  };

  const handle = createPluginHostSdk({
    descriptor: makeDescriptor(),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "user-admin-1:epoch-1",
    theme: "silver",
    getPluginRevision: () => "9",
    navigate: () => {},
    notifyToast: () => {},
    openConfirm: async () => {
      confirmCount += 1;
      return true;
    },
    openDialog: () => () => {},
    fetchImpl: async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.endsWith("/commands")) {
        commandCalls += 1;
        return Response.json({ ok: true, data: { operation_id: "op-1", state: "queued" } });
      }
      const body = JSON.parse(String(init?.body ?? "{}"));
      if (body.name === "handles.resolve") {
        return Response.json({ ok: true, data: resolveResp });
      }
      throw new Error(`Unexpected fetch: ${url}`);
    },
  });

  try {
    await assert.rejects(
      () =>
        handle.sdk.downloads.cleanup({
          owned_task_handles: ["uh1.never-resolved" as never],
          mode: "task-only",
        }),
      (err: unknown) => (err as { code?: string }).code === "stale-handle",
    );
    await handle.sdk.query("handles.resolve", { kind: "owned_download", id: "task-bad" });
    await assert.rejects(
      () =>
        handle.sdk.downloads.cleanup({
          owned_task_handles: ["uh1.bad-rev" as never],
          mode: "files",
        }),
      (err: unknown) => (err as { code?: string }).code === "stale-handle",
    );
    resolveResp = {
      handle: "uh1.neg-rev",
      kind: "owned_download",
      revision: -1,
      expires_at: "2030-01-01T00:00:00Z",
    };
    await handle.sdk.query("handles.resolve", { kind: "owned_download", id: "task-neg" });
    await assert.rejects(
      () =>
        handle.sdk.downloads.cleanup({
          owned_task_handles: ["uh1.neg-rev" as never],
          mode: "task-only",
        }),
      (err: unknown) => (err as { code?: string }).code === "stale-handle",
    );
    assert.equal(confirmCount, 0);
    assert.equal(commandCalls, 0);
  } finally {
    handle.dispose();
  }
});

test("review_a633_expired", async () => {
  let confirmCount = 0;
  let commandCalls = 0;
  const resolveResp: Record<string, unknown> = {
    handle: "uh1.expired",
    kind: "owned_download",
    revision: 4,
    expires_at: "2000-01-01T00:00:00Z",
  };

  const handle = createPluginHostSdk({
    descriptor: makeDescriptor(),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "user-admin-1:epoch-1",
    theme: "silver",
    getPluginRevision: () => "9",
    navigate: () => {},
    notifyToast: () => {},
    openConfirm: async () => {
      confirmCount += 1;
      return true;
    },
    openDialog: () => () => {},
    fetchImpl: async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.endsWith("/commands")) {
        commandCalls += 1;
        return Response.json({ ok: true, data: { operation_id: "op-1", state: "queued" } });
      }
      const body = JSON.parse(String(init?.body ?? "{}"));
      if (body.name === "handles.resolve") {
        return Response.json({ ok: true, data: resolveResp });
      }
      throw new Error(`Unexpected fetch: ${url}`);
    },
  });

  try {
    await handle.sdk.query("handles.resolve", { kind: "owned_download", id: "task-bad" });
    await assert.rejects(
      () =>
        handle.sdk.downloads.cleanup({
          owned_task_handles: ["uh1.expired" as never],
          mode: "task-only",
        }),
      (err: unknown) => (err as { code?: string }).code === "stale-handle",
    );
    assert.equal(confirmCount, 0);
    assert.equal(commandCalls, 0);
  } finally {
    handle.dispose();
  }
});

test("handle_cache_rejects_expired_wrong_kind_invalid_date_and_stale_re_resolve", async () => {
  const realNow = Date.now;
  const nowMs = Date.parse("2026-12-20T12:00:00Z");
  Date.now = () => nowMs;
  try {
    const resolveModes = ["query", "objects"] as const;
    const cleanupModes = ["task-only", "files"] as const;
    const invalidCases: Array<{ name: string; resp: Record<string, unknown> }> = [
      {
        name: "wrong-kind",
        resp: { handle: "uh1.h", kind: "site", revision: 2, expires_at: "2026-12-20T12:10:00Z" },
      },
      {
        name: "zero-rev",
        resp: { handle: "uh1.h", kind: "owned_download", revision: 0, expires_at: "2026-12-20T12:10:00Z" },
      },
      {
        name: "zero-str-rev",
        resp: { handle: "uh1.h", kind: "owned_download", revision: "0", expires_at: "2026-12-20T12:10:00Z" },
      },
      {
        name: "invalid-date",
        resp: { handle: "uh1.h", kind: "owned_download", revision: 2, expires_at: "not-a-date" },
      },
      {
        name: "calendar-rollover",
        resp: { handle: "uh1.h", kind: "owned_download", revision: 2, expires_at: "2026-02-30T00:00:00Z" },
      },
      {
        name: "missing-expires",
        resp: { handle: "uh1.h", kind: "owned_download", revision: 2 },
      },
      {
        name: "exact-expiry",
        resp: { handle: "uh1.h", kind: "owned_download", revision: 2, expires_at: "2026-12-20T12:00:00Z" },
      },
      {
        name: "past-expiry",
        resp: { handle: "uh1.h", kind: "owned_download", revision: 2, expires_at: "2026-12-20T11:59:59Z" },
      },
    ];

    for (const resolveMode of resolveModes) {
      for (const cleanupMode of cleanupModes) {
        for (const tc of invalidCases) {
          let confirmCount = 0;
          let commandCalls = 0;
          let currentResp: Record<string, unknown> = {
            handle: "uh1.h",
            kind: "owned_download",
            revision: 3,
            expires_at: "2026-12-20T12:10:00Z",
          };
          const h = createPluginHostSdk({
            descriptor: makeDescriptor(),
            surfaceId: "main",
            session: ADMIN_SESSION,
            loginEpoch: "user-admin-1:epoch-1",
            theme: "silver",
            getPluginRevision: () => "9",
            navigate: () => {},
            notifyToast: () => {},
            openConfirm: async () => {
              confirmCount += 1;
              return true;
            },
            openDialog: () => () => {},
            fetchImpl: async (input, init) => {
              const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
              if (url.endsWith("/commands")) {
                commandCalls += 1;
                return Response.json({ ok: true, data: { operation_id: "op-1", state: "queued" } });
              }
              const body = JSON.parse(String(init?.body ?? "{}"));
              if (body.name === "handles.resolve") {
                return Response.json({ ok: true, data: currentResp });
              }
              throw new Error(`Unexpected fetch: ${url}`);
            },
          });
          try {
            // Prime cache with a valid handle first, then overwrite with invalid response.
            if (resolveMode === "query") {
              await h.sdk.query("handles.resolve", { kind: "owned_download", id: "t1" });
            } else {
              await h.sdk.objects.resolve("owned_download", "t1");
            }
            currentResp = tc.resp;
            if (resolveMode === "query") {
              await h.sdk.query("handles.resolve", { kind: "owned_download", id: "t1" });
            } else {
              await h.sdk.objects.resolve("owned_download", "t1");
            }
            await assert.rejects(
              () =>
                h.sdk.downloads.cleanup({
                  owned_task_handles: ["uh1.h" as never],
                  mode: cleanupMode,
                }),
              (err: unknown) => (err as { code?: string }).code === "stale-handle",
              `${resolveMode}/${cleanupMode}/${tc.name}`,
            );
            assert.equal(confirmCount, 0, `${resolveMode}/${cleanupMode}/${tc.name}`);
            assert.equal(commandCalls, 0, `${resolveMode}/${cleanupMode}/${tc.name}`);
          } finally {
            h.dispose();
          }
        }
      }
    }
  } finally {
    Date.now = realNow;
  }
});

test("handle_expiring_during_confirm_skips_submit_and_dispose_clears_cache", async () => {
  const realNow = Date.now;
  let nowMs = Date.parse("2026-12-20T12:00:00Z");
  Date.now = () => nowMs;
  try {
    let confirmCount = 0;
    let commandCalls = 0;
    const h = createPluginHostSdk({
      descriptor: makeDescriptor(),
      surfaceId: "main",
      session: ADMIN_SESSION,
      loginEpoch: "user-admin-1:epoch-1",
      theme: "silver",
      getPluginRevision: () => "9",
      navigate: () => {},
      notifyToast: () => {},
      openConfirm: async () => {
        confirmCount += 1;
        // Advance clock to exact expiry while confirmation dialog is open.
        nowMs = Date.parse("2026-12-20T12:10:00Z");
        return true;
      },
      openDialog: () => () => {},
      fetchImpl: async (input, init) => {
        const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        if (url.endsWith("/commands")) {
          commandCalls += 1;
          return Response.json({ ok: true, data: { operation_id: "op-1", state: "queued" } });
        }
        const body = JSON.parse(String(init?.body ?? "{}"));
        if (body.name === "handles.resolve") {
          return Response.json({
            ok: true,
            data: {
              handle: "uh1.soon",
              kind: "owned_download",
              revision: 5,
              expires_at: "2026-12-20T12:10:00Z",
            },
          });
        }
        throw new Error(`Unexpected fetch: ${url}`);
      },
    });
    try {
      await h.sdk.objects.resolve("owned_download", "task-soon");
      await assert.rejects(
        () =>
          h.sdk.downloads.cleanup({
            owned_task_handles: ["uh1.soon" as never],
            mode: "task-only",
          }),
        (err: unknown) => (err as { code?: string }).code === "stale-handle",
      );
      assert.equal(confirmCount, 1);
      assert.equal(commandCalls, 0);
    } finally {
      h.dispose();
    }
  } finally {
    Date.now = realNow;
  }
});

test("handle_expires_after_resolve_before_files_prepare", async () => {
  const realNow = Date.now;
  let nowMs = Date.parse("2026-12-20T12:00:00Z");
  Date.now = () => nowMs;
  try {
    let commandCalls = 0;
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
        if (url.endsWith("/commands")) {
          commandCalls += 1;
          return Response.json({ ok: true, data: { operation_id: "op-1", state: "queued" } });
        }
        const body = JSON.parse(String(init?.body ?? "{}"));
        if (body.name === "handles.resolve") {
          return Response.json({
            ok: true,
            data: {
              handle: "uh1.files-exp",
              kind: "owned_download",
              revision: 2,
              expires_at: "2026-12-20T12:05:00Z",
            },
          });
        }
        throw new Error(`Unexpected fetch: ${url}`);
      },
    });
    try {
      await h.sdk.query("handles.resolve", { kind: "owned_download", id: "task-files" });
      nowMs = Date.parse("2026-12-20T12:05:00Z");
      await assert.rejects(
        () =>
          h.sdk.downloads.cleanup({
            owned_task_handles: ["uh1.files-exp" as never],
            mode: "files",
          }),
        (err: unknown) => (err as { code?: string }).code === "stale-handle",
      );
      assert.equal(commandCalls, 0);
    } finally {
      h.dispose();
    }
  } finally {
    Date.now = realNow;
  }
});

test("supports_reflects_executable_descriptor_capabilities", () => {
  const withCheckin = createPluginHostSdk({
    descriptor: makeDescriptor({ capabilities: ["command:site.check-in"] }),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "user-admin-1:epoch-1",
    theme: "silver",
    navigate: () => {},
    notifyToast: () => {},
    openConfirm: async () => false,
    openDialog: () => () => {},
  });
  try {
    assert.equal(withCheckin.sdk.supports("command:downloader.add"), false);
    assert.equal(withCheckin.sdk.supports("command:site.check-in"), true);
  } finally {
    withCheckin.dispose();
  }

  const revoked = createPluginHostSdk({
    descriptor: makeDescriptor({ capabilities: [] }),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "user-admin-1:epoch-1",
    theme: "silver",
    navigate: () => {},
    notifyToast: () => {},
    openConfirm: async () => false,
    openDialog: () => () => {},
  });
  try {
    assert.equal(revoked.sdk.supports("command:downloader.add"), false);
    assert.equal(revoked.sdk.supports("command:site.check-in"), false);
  } finally {
    revoked.dispose();
  }
});

test("review_925_cleanup_cancel_retry_reuses_operation_and_refetches_preview", async () => {
  const calls: Array<{ url: string; body: Record<string, unknown> }> = [];
  let confirmCalls = 0;
  let previewCalls = 0;
  let prepCalls = 0;
  let delCalls = 0;
  let confirmAnswer = false;

  const h = createPluginHostSdk({
    descriptor: makeDescriptor(),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "user-admin-1:epoch-1",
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
      calls.push({ url, body });
      if (url.endsWith("/ui/query") && body.name === "handles.resolve") {
        return Response.json({
          ok: true,
          data: { handle: "uh1.dl-1", kind: "owned_download", revision: 2, expires_at: "2030-01-01T00:00:00Z" },
        });
      }
      if (url.endsWith("/commands")) {
        if (body.kind === "downloader.prepare-cleanup") {
          prepCalls += 1;
          return Response.json({ ok: true, data: { operation_id: "op-prep-1", state: "queued" } });
        }
        delCalls += 1;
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
    const first = await h.sdk.downloads.cleanup({ owned_task_handles: [task.handle], mode: "files" });
    assert.equal(first.status, "cancelled");
    assert.equal(prepCalls, 1);
    assert.equal(previewCalls, 1);
    assert.equal(confirmCalls, 1);
    assert.equal(delCalls, 0);

    // Retry after cancel must resume the original operation, re-fetch preview, and ask confirmation again.
    confirmAnswer = true;
    const second = await h.sdk.downloads.cleanup({ owned_task_handles: [task.handle], mode: "files" });
    assert.equal(second.status, "submitted");
    assert.equal(prepCalls, 1, "must not submit a second prepare-cleanup");
    assert.equal(previewCalls, 2, "must re-fetch preview on retry");
    assert.equal(confirmCalls, 2, "must require fresh confirmation on retry");
    assert.equal(delCalls, 1);
    const delCall = calls.find((c) => c.url.endsWith("/commands") && c.body.kind === "downloader.delete-files");
    assert.equal((delCall?.body.payload as Record<string, unknown>).confirmation_token, "tok-2");
  } finally {
    h.dispose();
  }
});

test("review_925_cleanup_poll_timeout_retains_operation_and_distinguishes_in_progress", async () => {
  const realSetTimeout = globalThis.setTimeout;
  globalThis.setTimeout = ((fn: () => void) => realSetTimeout(fn, 0)) as typeof setTimeout;
  try {
    let prepCalls = 0;
    let opState = "running";
    let previewCalls = 0;
    let confirmCalls = 0;
    let delCalls = 0;

    const h = createPluginHostSdk({
      descriptor: makeDescriptor(),
      surfaceId: "main",
      session: ADMIN_SESSION,
      loginEpoch: "user-admin-1:epoch-1",
      theme: "silver",
      navigate: () => {},
      notifyToast: () => {},
      openConfirm: async () => {
        confirmCalls += 1;
        return true;
      },
      openDialog: () => () => {},
      fetchImpl: async (input, init) => {
        const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : {};
        if (url.endsWith("/ui/query") && body.name === "handles.resolve") {
          return Response.json({
            ok: true,
            data: { handle: "uh1.dl-poll", kind: "owned_download", revision: 1, expires_at: "2030-01-01T00:00:00Z" },
          });
        }
        if (url.endsWith("/commands")) {
          if (body.kind === "downloader.prepare-cleanup") {
            prepCalls += 1;
            return Response.json({ ok: true, data: { operation_id: "op-poll-1", state: "running" } });
          }
          delCalls += 1;
          return Response.json({ ok: true, data: { operation_id: "op-del-1", state: "queued" } });
        }
        if (url.includes("/plugin-operations/op-poll-1")) {
          return Response.json({
            ok: true,
            data:
              opState === "succeeded"
                ? { operation_id: "op-poll-1", state: "succeeded", result: { plan_handle: "plan-poll" } }
                : { operation_id: "op-poll-1", state: opState, phase: "preparing" },
          });
        }
        if (url.includes("/brush-cleanup-preview")) {
          previewCalls += 1;
          return Response.json({
            ok: true,
            data: {
              plan_handle: "plan-poll",
              revision: 2,
              confirmation_token: "tok-poll",
              total_retained_bytes: 100,
              tasks: [{ paths: ["/tmp/p.mkv"] }],
            },
          });
        }
        throw new Error(`Unexpected fetch: ${url}`);
      },
    });

    try {
      const task = await h.sdk.objects.resolve("owned_download", "tf-poll");
      await assert.rejects(
        () => h.sdk.downloads.cleanup({ owned_task_handles: [task.handle], mode: "files" }),
        (err: unknown) => (err as { code?: string }).code === "operation-not-ready",
      );
      assert.equal(prepCalls, 1);
      assert.equal(previewCalls, 0);
      assert.equal(confirmCalls, 0);
      assert.equal(delCalls, 0);

      // Once original operation finishes, retry resumes it without submitting another prepare.
      opState = "succeeded";
      const res = await h.sdk.downloads.cleanup({ owned_task_handles: [task.handle], mode: "files" });
      assert.equal(res.status, "submitted");
      assert.equal(prepCalls, 1);
      assert.equal(previewCalls, 1);
      assert.equal(confirmCalls, 1);
      assert.equal(delCalls, 1);
    } finally {
      h.dispose();
    }
  } finally {
    globalThis.setTimeout = realSetTimeout;
  }
});

test("review_925_cleanup_preview_failure_expired_and_actor_change", async () => {
  let prepCalls = 0;
  let previewMode: "fail" | "expired" | "ok" = "fail";
  let confirmCalls = 0;
  let delCalls = 0;
  let switchActorInConfirm = false;

  const h = createPluginHostSdk({
    descriptor: makeDescriptor(),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "user-admin-1:epoch-1",
    theme: "silver",
    navigate: () => {},
    notifyToast: () => {},
    openConfirm: async () => {
      confirmCalls += 1;
      if (switchActorInConfirm) {
        h.notifyEnvironmentChange({ user: { id: "user-other-2", name: "Other" } });
      }
      return true;
    },
    openDialog: () => () => {},
    fetchImpl: async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : {};
      if (url.endsWith("/ui/query") && body.name === "handles.resolve") {
        return Response.json({
          ok: true,
          data: { handle: "uh1.dl-err", kind: "owned_download", revision: 1, expires_at: "2030-01-01T00:00:00Z" },
        });
      }
      if (url.endsWith("/commands")) {
        if (body.kind === "downloader.prepare-cleanup") {
          prepCalls += 1;
          return Response.json({ ok: true, data: { operation_id: `op-err-${prepCalls}`, state: "queued" } });
        }
        delCalls += 1;
        return Response.json({ ok: true, data: { operation_id: "op-del-err", state: "queued" } });
      }
      if (url.includes("/plugin-operations/op-err-")) {
        return Response.json({
          ok: true,
          data: { operation_id: url.split("/").pop(), state: "succeeded", result: { plan_handle: `plan-${prepCalls}` } },
        });
      }
      if (url.includes("/brush-cleanup-preview")) {
        if (previewMode === "fail") {
          return Response.json(
            { ok: false, error: { code: "plugin.internal", message: "preview boom" } },
            { status: 500 },
          );
        }
        if (previewMode === "expired") {
          return Response.json(
            { ok: false, error: { code: "plugin.cleanup_plan_expired", message: "expired" } },
            { status: 409 },
          );
        }
        return Response.json({
          ok: true,
          data: {
            plan_handle: `plan-${prepCalls}`,
            revision: 2,
            confirmation_token: "tok-ok",
            total_retained_bytes: 100,
            tasks: [{ paths: ["/tmp/e.mkv"] }],
          },
        });
      }
      throw new Error(`Unexpected fetch: ${url}`);
    },
  });

  try {
    const task = await h.sdk.objects.resolve("owned_download", "tf-err");
    // Transient preview failure keeps op, skips confirm/delete.
    await assert.rejects(() => h.sdk.downloads.cleanup({ owned_task_handles: [task.handle], mode: "files" }));
    assert.equal(prepCalls, 1);
    assert.equal(confirmCalls, 0);
    assert.equal(delCalls, 0);

    // Expired preview clears pending op so next retry prepares a fresh plan.
    previewMode = "expired";
    await assert.rejects(
      () => h.sdk.downloads.cleanup({ owned_task_handles: [task.handle], mode: "files" }),
      (err: unknown) => (err as { code?: string }).code === "stale-handle",
    );
    assert.equal(prepCalls, 1);

    previewMode = "ok";
    switchActorInConfirm = true;
    await assert.rejects(
      () => h.sdk.downloads.cleanup({ owned_task_handles: [task.handle], mode: "files" }),
      (err: unknown) => (err as { code?: string }).code === "host-disposed",
    );
    assert.equal(prepCalls, 2, "expired plan must trigger a fresh prepare-cleanup");
    assert.equal(confirmCalls, 1);
    assert.equal(delCalls, 0, "actor change during confirm must abort delete-files");
  } finally {
    h.dispose();
  }
});
