import "./plugin-ui-env";

import assert from "node:assert/strict";
import test from "node:test";

import { streamSearchTorrents } from "../lib/api/search";
import { HttpError } from "../lib/http";

function withMockFetch(fn: typeof fetch, run: () => Promise<void>): Promise<void> {
  const prevGlobal = globalThis.fetch;
  const prevWin = window.fetch;
  globalThis.fetch = fn;
  window.fetch = fn;
  return run().finally(() => {
    globalThis.fetch = prevGlobal;
    window.fetch = prevWin;
  });
}

test("streamSearchTorrents surfaces nested API envelope error.message on non-2xx responses", async () => {
  await withMockFetch(
    async () =>
      new Response(
        JSON.stringify({
          ok: false,
          error: { code: "search.blocked", message: "blocked by search.before hook" },
        }),
        {
          status: 403,
          headers: { "Content-Type": "application/json" },
        },
      ),
    async () => {
      await assert.rejects(
        () => streamSearchTorrents({ keyword: "test" }, () => {}),
        (err) => {
          assert.ok(err instanceof HttpError);
          assert.equal(err.status, 403);
          assert.equal(err.message, "blocked by search.before hook");
          return true;
        },
      );
    },
  );
});

test("streamSearchTorrents falls back to top-level message when error object is absent", async () => {
  await withMockFetch(
    async () =>
      new Response(JSON.stringify({ message: "top-level error" }), {
        status: 400,
        headers: { "Content-Type": "application/json" },
      }),
    async () => {
      await assert.rejects(
        () => streamSearchTorrents({ keyword: "test" }, () => {}),
        (err) => {
          assert.ok(err instanceof HttpError);
          assert.equal(err.status, 400);
          assert.equal(err.message, "top-level error");
          return true;
        },
      );
    },
  );
});
