import "./plugin-ui-env";

import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import React from "react";
import { MemoryRouter, Route, Routes } from "react-router-dom";

import { isSdkError, type UiHandle } from "@crawler-media/plugin-ui-sdk";
import PluginAppRoutePage from "../app/(app)/plugin-apps/[pluginId]/[surfaceId]/page";
import PluginDetailPage from "../app/(app)/settings/plugins/[pluginId]/page";
import { AppShell } from "../components/app-shell";
import { FeedbackProvider } from "../components/feedback";
import { SearchResults } from "../components/search-results";
import type { SessionView } from "../lib/api/auth";
import type { UiDescriptorView } from "../lib/api/plugins";
import { reconcilePagedStreamItems, type TorrentHit } from "../lib/api/search";
import { DownloadTasksProvider } from "../lib/download-tasks";
import { JobsProvider } from "../lib/jobs";
import { createPluginHostSdk } from "../lib/plugins/sdk";
import { SessionProvider } from "../lib/session";

const ADMIN_SESSION: SessionView = {
  id: "user-admin-1",
  username: "admin",
  nickname: "Admin",
  avatar_url: null,
  role: "admin",
  capabilities: { allow_subscribe: true, allow_search: true, allow_direct_download: true },
};

function makeDescriptor(overrides: Partial<UiDescriptorView> = {}): UiDescriptorView {
  return {
    plugin_id: "org.example.cred",
    plugin_name: "Cred Plugin",
    version: "1.0.0",
    generation: 2,
    lifecycle: "disabled",
    source: "external",
    package_hash: "pkg-cred-1",
    package_sha256: "pkg-cred-1",
    bundle_sha256: "bundle-cred-1",
    subject_user_id: "user-admin-1",
    subject_role: "admin",
    ui_mode: "federation-react",
    remote_name: "credRemote",
    entry: "ui/assets/remoteEntry.js",
    entry_url: "/api/v1/plugin-ui-assets/org.example.cred/pkg-cred-1/ui/assets/remoteEntry.js",
    asset_base_url: "/api/v1/plugin-ui-assets/org.example.cred/pkg-cred-1",
    contract: "1.0.0",
    react: "19.3.0",
    react_dom: "19.3.0",
    ui_trusted: true,
    trust: {
      status: "trusted",
      revision: 1,
      granted_at: "2026-11-24T00:00:00Z",
      granted_by_user_id: "user-admin-1",
      revoked_at: null,
    },
    capabilities: ["read:sites"],
    surfaces: [
      {
        id: "settings",
        kind: "config",
        expose: "./Config",
        title: "Cred Settings",
        icon: null,
        location: null,
        mountable: true,
        editable: true,
        required_role: "admin",
      },
    ],
    ...overrides,
  };
}

function makeHit(siteId: string, id: string, title: string): TorrentHit {
  return {
    site_id: siteId,
    site_name: siteId.toUpperCase(),
    id,
    title,
    enclosure: `https://tracker.example/dl/${id}.torrent`,
    size_bytes: 1024 ** 3,
    seeders: 10,
    leechers: 1,
    snatched: 5,
    upload_time: "2026-11-24T00:00:00Z",
    free: false,
    hr: false,
    imdb_id: null,
    detail_url: null,
    category: "Movies",
    release: {
      title,
      year: 2024,
      season: null,
      episode: null,
      episode_to: null,
      resolution: "1080p",
      source: "WEB-DL",
      codec: "H.264",
      hdr: null,
      group: "GRP",
      confidence: "high",
    },
  };
}

test("Defect 2: reconcilePagedStreamItems deduplicates finalItems and SearchResults.loadMore avoids React 19 / StrictMode race", async () => {
  const h1 = makeHit("s1", "t1", "Alpha");
  const h2a = makeHit("s1", "t2", "Beta");
  const h2b = makeHit("s1", "t2", "Beta Duplicate");
  const rec = reconcilePagedStreamItems([h1], new Set(["s1/t2"]), [h1, h2a, h2b]);
  assert.equal(rec.added, 1, "Duplicate keys within finalItems must only count once");
  assert.equal(rec.items.length, 2, "Duplicate keys within finalItems must be deduplicated");

  const origFetch = globalThis.fetch;
  const origWinFetch = window.fetch;
  const origRaf = globalThis.requestAnimationFrame;
  const origCaf = globalThis.cancelAnimationFrame;
  globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) =>
    setTimeout(() => cb(0), 0) as unknown as number) as typeof requestAnimationFrame;
  globalThis.cancelAnimationFrame = ((id: number) => clearTimeout(id)) as typeof cancelAnimationFrame;
  try {
    const encoder = new TextEncoder();
    const sseBody = (events: Array<{ event: string; data: unknown }>) =>
      new ReadableStream({
        start(ctrl) {
          for (const ev of events) {
            ctrl.enqueue(
              encoder.encode(`event: ${ev.event}\ndata: ${JSON.stringify(ev.data)}\n\n`),
            );
          }
          ctrl.close();
        },
      });

    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/search/torrents/stream")) {
        const u = new URL(url, "http://localhost");
        const page = u.searchParams.get("page");
        if (!page) {
          return new Response(
            sseBody([
              { event: "start", data: { keyword: "dune", sites: [{ site_id: "s1", site_name: "S1" }] } },
              {
                event: "site_result",
                data: { site_id: "s1", site_name: "S1", count: 1, elapsed_ms: 5, items: [h1] },
              },
              {
                event: "done",
                data: { total: 1, elapsed_ms: 6, sites: [{ site_id: "s1", site_name: "S1", count: 1, error: null, elapsed_ms: 5 }], items: [h1] },
              },
            ]),
            { status: 200, headers: { "Content-Type": "text/event-stream" } },
          );
        }
        if (page === "2") {
          const h3Filtered = makeHit("s1", "t3", "Gamma Filtered");
          return new Response(
            sseBody([
              { event: "start", data: { keyword: "dune", sites: [{ site_id: "s1", site_name: "S1" }] } },
              {
                event: "site_result",
                data: { site_id: "s1", site_name: "S1", count: 3, elapsed_ms: 5, items: [h1, h2a, h3Filtered] },
              },
              {
                event: "done",
                data: {
                  total: 2,
                  elapsed_ms: 6,
                  sites: [{ site_id: "s1", site_name: "S1", count: 2, error: null, elapsed_ms: 5 }],
                  items: [h1, h2a, h2b],
                },
              },
            ]),
            { status: 200, headers: { "Content-Type": "text/event-stream" } },
          );
        }
        return new Response(
          sseBody([
            { event: "start", data: { keyword: "dune", sites: [{ site_id: "s1", site_name: "S1" }] } },
            {
              event: "site_result",
              data: { site_id: "s1", site_name: "S1", count: 2, elapsed_ms: 4, items: [h1, h2a] },
            },
            {
              event: "done",
              data: {
                total: 2,
                elapsed_ms: 5,
                sites: [{ site_id: "s1", site_name: "S1", count: 2, error: null, elapsed_ms: 4 }],
                items: [h1, h2a],
              },
            },
          ]),
          { status: 200, headers: { "Content-Type": "text/event-stream" } },
        );
      }
      return new Response(JSON.stringify({ ok: true, data: [] }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    }) as typeof fetch;
    window.fetch = globalThis.fetch;

    render(
      <React.StrictMode>
        <MemoryRouter initialEntries={["/search?q=dune&view=list"]}>
          <FeedbackProvider>
            <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "ep-1" }}>
              <SearchResults
                query={{
                  keyword: "dune",
                  scope: { label: null, categories: [], siteIds: [], posterMode: false, skipHistory: false },
                }}
              />
            </SessionProvider>
          </FeedbackProvider>
        </MemoryRouter>
      </React.StrictMode>,
    );

    const loadPage2 = await waitFor(() =>
      screen.getByRole("button", { name: "加载更多（第 2 页）" }),
    );
    fireEvent.click(loadPage2);

    // Page 2 added h2a -> must NOT prematurely mark exhausted even under React 19 deferred batching + StrictMode
    const loadPage3 = await waitFor(() =>
      screen.getByRole("button", { name: "加载更多（第 3 页）" }),
    );
    assert.ok(screen.getByText(/共 2 条结果/));
    assert.equal(screen.queryByText(/Gamma Filtered/), null);

    // Page 3 returns only already-seen items -> now exhausted must become true
    fireEvent.click(loadPage3);
    await waitFor(() => assert.ok(screen.getByText("已加载全部 3 页结果")));
  } finally {
    globalThis.requestAnimationFrame = origRaf;
    globalThis.cancelAnimationFrame = origCaf;
    globalThis.fetch = origFetch;
    window.fetch = origWinFetch;
    cleanup();
  }
});

test("Defect 4: AppShell guards malformed URI in navIdFromPath and plugin route pages do not double-decode useParams", async () => {
  const origFetch = globalThis.fetch;
  const origMatchMedia = window.matchMedia;
  window.matchMedia = ((query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addListener: () => {},
    removeListener: () => {},
    addEventListener: () => {},
    removeEventListener: () => {},
    dispatchEvent: () => false,
  })) as typeof window.matchMedia;
  const requestedUrls: string[] = [];
  globalThis.fetch = (async (input: string | URL | Request) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    requestedUrls.push(url);
    return new Response(
      JSON.stringify({ ok: false, error: { code: "plugin.missing", message: "not found" } }),
      { status: 404, headers: { "Content-Type": "application/json" } },
    );
  }) as typeof fetch;

  try {
    // 4a. Malformed percent encoding under /plugin-apps/... must not throw URIError in AppShell
    render(
      <MemoryRouter initialEntries={["/plugin-apps/%E0%A4%A/main"]}>
        <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "ep-1" }}>
          <JobsProvider>
            <DownloadTasksProvider>
              <AppShell>
                <div>SHELL_SURVIVED</div>
              </AppShell>
            </DownloadTasksProvider>
          </JobsProvider>
        </SessionProvider>
      </MemoryRouter>,
    );
    assert.ok(screen.getByText("SHELL_SURVIVED"));
    cleanup();

    // 4b. Literal `%` in pluginId encoded once as `%25` in URL -> useParams yields `org.example.%raw`;
    // route pages must NOT call decodeURIComponent a second time (which throws URIError)!
    requestedUrls.length = 0;
    render(
      <MemoryRouter initialEntries={["/settings/plugins/org.example.%25raw"]}>
        <FeedbackProvider>
          <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "ep-1" }}>
            <Routes>
              <Route path="/settings/plugins/:pluginId" element={<PluginDetailPage />} />
            </Routes>
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>,
    );
    await waitFor(() =>
      assert.ok(requestedUrls.some((u) => u.includes("/plugins/org.example.%25raw"))),
    );
    cleanup();

    requestedUrls.length = 0;
    render(
      <MemoryRouter initialEntries={["/plugin-apps/org.example.%25raw/surf%2520id"]}>
        <FeedbackProvider>
          <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "ep-1" }}>
            <Routes>
              <Route path="/plugin-apps/:pluginId/:surfaceId" element={<PluginAppRoutePage />} />
            </Routes>
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>,
    );
    await waitFor(() =>
      assert.ok(requestedUrls.some((u) => u.includes("/plugins/org.example.%25raw/ui"))),
    );
  } finally {
    window.matchMedia = origMatchMedia;
    globalThis.fetch = origFetch;
    cleanup();
  }
});

test("Defect 5: sdk.tasks.run leaves disabled tasks unchanged, and sdk.downloads.cleanup rejects multiple handles", async () => {
  let taskEnabled = false;
  const taskRev = 1;
  const runCalls: string[] = [];
  let confirmCalls = 0;

  const fakeFetch: typeof fetch = async (input, init) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    const method = init?.method ?? "GET";
    const headers = new Headers(init?.headers);

    if (url.includes("/tasks?") && method === "GET") {
      return new Response(
        JSON.stringify({
          ok: true,
          data: [
            {
              id: "sync-task",
              definition_revision: taskRev,
              enabled: taskEnabled,
              schedule: { interval_secs: 3600 },
              config: {},
            },
          ],
          next_cursor: null,
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      );
    }
    if (url.endsWith("/tasks/sync-task/update") && method === "POST") {
      assert.fail("Manual run must not update the task schedule");
    }
    if (url.endsWith("/tasks/sync-task/run") && method === "POST") {
      runCalls.push(headers.get("If-Match") ?? "");
      return new Response(
        JSON.stringify({ ok: true, data: { operation_id: "op-run-ok", state: "queued" } }),
        { status: 202, headers: { "Content-Type": "application/json" } },
      );
    }
    throw new Error(`Unexpected fetch: ${method} ${url}`);
  };

  const host = createPluginHostSdk({
    descriptor: makeDescriptor({ lifecycle: "enabled" }),
    surfaceId: "main",
    session: ADMIN_SESSION,
    loginEpoch: "ep-5",
    theme: "silver",
    navigate: () => {},
    notifyToast: () => {},
    openConfirm: async () => {
      confirmCalls += 1;
      return true;
    },
    openDialog: () => () => {},
    fetchImpl: fakeFetch,
  });

  try {
    await assert.rejects(
      () => host.sdk.tasks.run("sync-task", {}, { expectedRevision: "0", idempotencyKey: "disabled" }),
      (error) => isSdkError(error) && error.code === "request-failed" && /已停用/.test(error.message),
    );
    assert.deepEqual(runCalls, []);
    taskEnabled = true;
    const okRef = await host.sdk.tasks.run("sync-task", {}, { expectedRevision: "0", idempotencyKey: "enabled" });
    assert.equal(okRef.operation_id, "op-run-ok");
    assert.deepEqual(runCalls, ['"1"']);

    // 5b. Multi-handle cleanup rejected upfront in both modes without prompting confirm
    for (const mode of ["task-only", "files"] as const) {
      await assert.rejects(
        () =>
          host.sdk.downloads.cleanup({
            owned_task_handles: ["uh1.a.1" as UiHandle, "uh1.b.2" as UiHandle],
            mode,
          }),
        (err: unknown) =>
          isSdkError(err) &&
          err.code === "request-failed" &&
          err.message === "cleanup supports one owned_task_handle at a time",
      );
    }
    assert.equal(confirmCalls, 0, "Multi-handle cleanup must fail upfront before openConfirm");
  } finally {
    host.dispose();
  }
});

test("Defect 6: web/lib/api/plugins exposes repository & upload flows without hardcoded builtin UI bundle scripts", async () => {
  const apiSource = fs.readFileSync(
    path.resolve(import.meta.dirname, "../lib/api/plugins.ts"),
    "utf8",
  );
  assert.match(apiSource, /listPluginRepositories/);
  assert.match(apiSource, /savePluginRepositories/);
  assert.match(apiSource, /getPluginRepositoryCatalog/);
  assert.match(apiSource, /stagePluginUpload/);
  assert.equal(apiSource.includes("ui_builtins_assets"), false);
});
