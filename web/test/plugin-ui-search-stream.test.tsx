import "./plugin-ui-env";

import assert from "node:assert/strict";
import test from "node:test";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import React from "react";
import { MemoryRouter } from "react-router-dom";

import { FeedbackProvider } from "../components/feedback";
import { SearchResults } from "../components/search-results";
import { SessionProvider } from "../lib/session";
import {
  ADMIN_SESSION,
  createControlledSse,
  installFetchEnv,
  makeHit,
  renderSearch,
  renderStreamHook,
  siteA,
  siteB,
  type ControlledSse,
} from "./support/search-stream";

test("primary EOF before done rolls back only unfinished hits and leaves a completed retry intact", async (t) => {
  const { result, streams, restore } = renderStreamHook();
  t.after(restore);
  const [primary] = streams;
  const retryHit = makeHit("site-a", "a", "A-final");
  const provisional = makeHit("site-b", "b", "B-unfiltered");
  primary.push("start", { keyword: "dune", sites: [siteA, siteB, { site_id: "site-c", site_name: "SiteC" }] });
  primary.push("site_error", { ...siteA, error: "timeout", elapsed_ms: 1 });
  primary.push("site_result", { ...siteB, count: 1, items: [provisional], elapsed_ms: 2 });
  await waitFor(() => assert.deepEqual(result.current.items, [provisional]));

  act(() => result.current.retrySite("site-a"));
  const retry = streams[1];
  retry.push("site_result", { ...siteA, count: 1, items: [retryHit], elapsed_ms: 1 });
  retry.push("done", { total: 1, items: [retryHit], elapsed_ms: 2, sites: [] });
  retry.close();
  await waitFor(() => assert.deepEqual(result.current.items, [provisional, retryHit]));
  primary.close();

  await waitFor(() => assert.equal(result.current.phase, "error"));
  assert.ok(result.current.fatalError);
  assert.deepEqual(result.current.items, [retryHit]);
  assert.deepEqual(result.current.siteProgress.map((s) => s.phase), ["ok", "error", "error"]);
});

test("retry EOF after site_result reports failure without replacing finalized primary hits", async (t) => {
  const { result, streams, restore } = renderStreamHook();
  t.after(restore);
  const [primary] = streams;
  const finalHit = makeHit("site-b", "b", "B-final");
  const provisional = makeHit("site-a", "a", "A-unfiltered");
  primary.push("start", { keyword: "dune", sites: [siteA, siteB] });
  primary.push("site_error", { ...siteA, error: "timeout", elapsed_ms: 1 });
  primary.push("site_result", { ...siteB, count: 1, items: [finalHit], elapsed_ms: 2 });
  primary.push("done", { total: 1, items: [finalHit], elapsed_ms: 3, sites: [] });
  primary.close();
  await waitFor(() => assert.equal(result.current.phase, "done"));
  act(() => result.current.retrySite("site-a"));
  const retry = streams[1];
  retry.push("site_result", { ...siteA, count: 1, items: [provisional], elapsed_ms: 1 });
  await waitFor(() => assert.deepEqual(result.current.items, [finalHit, provisional]));
  retry.close();

  await waitFor(() => assert.equal(result.current.siteProgress[0].phase, "error"));
  assert.ok(result.current.siteProgress[0].error);
  assert.equal(result.current.siteProgress[0].count, 0);
  assert.equal(result.current.phase, "done");
  assert.equal(result.current.fatalError, null);
  assert.deepEqual(result.current.items, [finalHit]);
});

test("aborted query EOF does not disturb the next query's results", async (t) => {
  const { result, streams, restore, query, rerender } = renderStreamHook();
  t.after(restore);
  streams[0].push("start", { keyword: query.keyword, sites: [siteA] });
  await waitFor(() => assert.equal(result.current.phase, "streaming"));
  rerender({ ...query, keyword: "matrix" });
  const finalHit = makeHit("site-a", "a", "Matrix-only");
  streams[1].push("start", { keyword: "matrix", sites: [siteA] });
  streams[1].push("done", { total: 1, items: [finalHit], elapsed_ms: 1, sites: [] });
  streams[1].close();
  await waitFor(() => assert.equal(result.current.phase, "done"));
  assert.equal(result.current.fatalError, null);
  assert.deepEqual(result.current.items, [finalHit]);
});

test("done reports deadline-only statuses without overwriting a retry; missing retry site settles", async (t) => {
  const { result, streams, restore } = renderStreamHook();
  t.after(restore);
  const [primary] = streams;
  primary.push("start", { keyword: "dune", sites: [siteA, siteB] });
  primary.push("site_error", { ...siteA, error: "timeout", elapsed_ms: 1 });
  await waitFor(() => assert.equal(result.current.siteProgress[0].phase, "error"));
  act(() => result.current.retrySite("site-a"));
  primary.push("done", {
    total: 0, items: [], elapsed_ms: 12_000,
    sites: [
      { ...siteA, count: 0, error: "timeout", elapsed_ms: 1 },
      { ...siteB, count: 0, error: "deadline", elapsed_ms: 0 },
    ],
  });
  primary.close();
  await waitFor(() => assert.equal(result.current.phase, "done"));
  assert.equal(result.current.siteProgress[0].phase, "searching");
  assert.equal(result.current.siteProgress[1].error, "deadline");

  const retry = streams[1];
  retry.push("start", { keyword: "dune", sites: [] });
  retry.push("done", { total: 0, items: [], elapsed_ms: 1, sites: [] });
  retry.close();
  await waitFor(() => assert.equal(result.current.siteProgress[0].phase, "error"));
  assert.ok(result.current.siteProgress[0].error);
});

test("a malformed done cannot promote provisional hits to filtered results", async (t) => {
  const { result, streams, restore } = renderStreamHook();
  t.after(restore);
  const [primary] = streams;
  const hit = makeHit("site-a", "a1", "A-unfiltered");
  primary.push("start", { keyword: "dune", sites: [siteA] });
  primary.push("site_result", { ...siteA, count: 1, items: [hit], elapsed_ms: 1 });
  await waitFor(() => assert.deepEqual(result.current.items, [hit]));
  primary.push("done", { total: 0, elapsed_ms: 2, sites: [] });
  primary.close();
  await waitFor(() => assert.equal(result.current.phase, "error"));
  assert.deepEqual(result.current.items, []);
});

test("a failed page can be retried and done commits it even before the connection closes", async (t) => {
  const { result, streams, restore } = renderStreamHook();
  t.after(restore);
  const [primary] = streams;
  const first = makeHit("site-a", "a1", "First");
  const second = makeHit("site-a", "a2", "Second");
  primary.push("start", { keyword: "dune", sites: [siteA] });
  primary.push("done", { total: 1, items: [first], elapsed_ms: 1, sites: [] });
  primary.close();
  await waitFor(() => assert.equal(result.current.phase, "done"));
  act(() => result.current.loadMore());
  streams[1].push("site_result", { ...siteA, count: 1, items: [second], elapsed_ms: 1 });
  await waitFor(() => assert.deepEqual(result.current.items, [first, second]));
  streams[1].close();
  await waitFor(() => assert.equal(result.current.loadingMore, false));
  assert.equal(result.current.page, 1);
  assert.deepEqual(result.current.items, [first]);
  act(() => result.current.loadMore());
  streams[2].push("start", { keyword: "dune", sites: [siteA] });
  streams[2].push("done", {
    total: 1, items: [second], elapsed_ms: 2,
    sites: [{ ...siteA, count: 1, error: null, elapsed_ms: 1 }],
  });
  await waitFor(() => assert.equal(result.current.page, 2));
  assert.equal(result.current.loadingMore, false);
  assert.equal(result.current.exhausted, false);
  assert.deepEqual(result.current.items, [first, second]);
});

test("Round 28 retry survives primary done", async () => {
  const streams: ControlledSse[] = [];
  const restore = installFetchEnv((url, init) => {
    const sse = createControlledSse(url, init?.signal);
    if (!init?.signal?.aborted) streams.push(sse);
    return sse.response;
  });
  try {
    // 1. Primary stream: A fails, user retries A (succeeds with A-retry-result),
    //    then slow site B finishes empty and primary done arrives with items=[].
    renderSearch("dune");
    await waitFor(() => assert.ok(streams.length >= 1));
    const primary = streams[streams.length - 1];
    primary.push("start", {
      keyword: "dune",
      sites: [
        { site_id: "site-a", site_name: "SiteA" },
        { site_id: "site-b", site_name: "SiteB" },
      ],
    });
    primary.push("site_error", {
      site_id: "site-a",
      site_name: "SiteA",
      error: "timeout",
      elapsed_ms: 10,
    });

    // Open site status summary popover and click "重试该站".
    const summaryBtn = await waitFor(() =>
      screen.getByRole("button", { name: /站点/ }),
    );
    fireEvent.click(summaryBtn);
    const retryBtn = await waitFor(() =>
      screen.getByRole("button", { name: "重试该站" }),
    );
    const countBeforeRetry = streams.length;
    fireEvent.click(retryBtn);
    await waitFor(() => assert.ok(streams.length > countBeforeRetry));

    const retryA = streams[streams.length - 1];
    const hitA = makeHit("site-a", "a1", "A-retry-result");
    retryA.push("start", {
      keyword: "dune",
      sites: [{ site_id: "site-a", site_name: "SiteA" }],
    });
    retryA.push("site_result", {
      site_id: "site-a",
      site_name: "SiteA",
      count: 1,
      elapsed_ms: 15,
      items: [hitA],
    });
    retryA.push("done", {
      total: 1,
      elapsed_ms: 16,
      sites: [{ site_id: "site-a", site_name: "SiteA", count: 1, error: null, elapsed_ms: 15 }],
      items: [hitA],
    });
    retryA.close();
    await waitFor(() => assert.ok(screen.getByText("A-retry-result")));

    // Slow site B returns empty and primary stream finishes with items=[].
    primary.push("site_result", {
      site_id: "site-b",
      site_name: "SiteB",
      count: 0,
      elapsed_ms: 40,
      items: [],
    });
    primary.push("done", {
      total: 0,
      elapsed_ms: 45,
      sites: [
        { site_id: "site-a", site_name: "SiteA", count: 0, error: "timeout", elapsed_ms: 10 },
        { site_id: "site-b", site_name: "SiteB", count: 0, error: null, elapsed_ms: 40 },
      ],
      items: [],
    });
    primary.close();

    await waitFor(() => assert.ok(screen.getByText("共 1 条结果")));
    assert.ok(screen.getByText("A-retry-result"));
  } finally {
    restore();
  }

  // 2. Reversed completion order (primary done first, then retry finishes with empty done.items)
  //    plus page-2 preservation when SiteA is retried on page 1, and stale-query isolation.
  const streams2: ControlledSse[] = [];
  const restore2 = installFetchEnv((url, init) => {
    const sse = createControlledSse(url, init?.signal);
    if (!init?.signal?.aborted) streams2.push(sse);
    return sse.response;
  });
  try {
    const rendered = renderSearch("dune");
    await waitFor(() => assert.ok(streams2.length >= 1));
    const primary = streams2[streams2.length - 1];
    const hitB = makeHit("site-b", "b1", "B-primary-result");
    primary.push("start", {
      keyword: "dune",
      sites: [
        { site_id: "site-a", site_name: "SiteA" },
        { site_id: "site-b", site_name: "SiteB" },
      ],
    });
    primary.push("site_error", {
      site_id: "site-a",
      site_name: "SiteA",
      error: "timeout",
      elapsed_ms: 10,
    });
    primary.push("site_result", {
      site_id: "site-b",
      site_name: "SiteB",
      count: 1,
      elapsed_ms: 12,
      items: [hitB],
    });
    primary.push("done", {
      total: 1,
      elapsed_ms: 15,
      sites: [
        { site_id: "site-a", site_name: "SiteA", count: 0, error: "timeout", elapsed_ms: 10 },
        { site_id: "site-b", site_name: "SiteB", count: 1, error: null, elapsed_ms: 12 },
      ],
      items: [hitB],
    });
    primary.close();
    await waitFor(() => assert.ok(screen.getByText("B-primary-result")));

    // Load page 2 with SiteA's page-2 item BEFORE retrying SiteA on page 1.
    const countBeforeP2 = streams2.length;
    fireEvent.click(screen.getByRole("button", { name: "加载更多（第 2 页）" }));
    await waitFor(() => assert.ok(streams2.length > countBeforeP2));
    const page2 = streams2[streams2.length - 1];
    const hitA2 = makeHit("site-a", "a2", "A-page2-result");
    page2.push("start", {
      keyword: "dune",
      sites: [{ site_id: "site-a", site_name: "SiteA" }],
    });
    page2.push("site_result", {
      site_id: "site-a",
      site_name: "SiteA",
      count: 1,
      elapsed_ms: 8,
      items: [hitA2],
    });
    page2.push("done", {
      total: 1,
      elapsed_ms: 10,
      sites: [{ site_id: "site-a", site_name: "SiteA", count: 1, error: null, elapsed_ms: 8 }],
      items: [hitA2],
    });
    page2.close();
    await waitFor(() => assert.ok(screen.getByText("A-page2-result")));

    // Retry SiteA on page 1: provisional site_result sends A-retry-result, then done filters it to [].
    fireEvent.click(screen.getByRole("button", { name: /站点/ }));
    const retryBtn = await waitFor(() => screen.getByRole("button", { name: "重试该站" }));
    const countBeforeRetry = streams2.length;
    fireEvent.click(retryBtn);
    await waitFor(() => assert.ok(streams2.length > countBeforeRetry));
    const retryA = streams2[streams2.length - 1];
    const hitA1 = makeHit("site-a", "a1", "A-retry-result");
    retryA.push("start", {
      keyword: "dune",
      sites: [{ site_id: "site-a", site_name: "SiteA" }],
    });
    retryA.push("site_result", {
      site_id: "site-a",
      site_name: "SiteA",
      count: 1,
      elapsed_ms: 6,
      items: [hitA1],
    });
    await waitFor(() => assert.ok(screen.getByText("A-retry-result")));
    retryA.push("done", {
      total: 0,
      elapsed_ms: 8,
      sites: [{ site_id: "site-a", site_name: "SiteA", count: 0, error: null, elapsed_ms: 6 }],
      items: [],
    });
    retryA.close();
    await waitFor(() =>
      assert.equal(screen.queryByText("A-retry-result")?.textContent ?? null, null),
    );
    assert.ok(screen.getByText("B-primary-result"));
    assert.ok(
      screen.getByText("A-page2-result"),
      "page-1 retry must preserve page-2 items from the same site",
    );

    // Query switch isolation: switching keyword ignores late events from old streams.
    const countBeforeSwitch = streams2.length;
    rendered.rerender(
      <React.StrictMode>
        <MemoryRouter initialEntries={["/search?q=matrix&view=list"]}>
          <FeedbackProvider>
            <SessionProvider
              value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "ep-1" }}
            >
              <SearchResults
                query={{
                  keyword: "matrix",
                  scope: {
                    label: null,
                    categories: [],
                    siteIds: [],
                    posterMode: false,
                    skipHistory: false,
                  },
                }}
              />
            </SessionProvider>
          </FeedbackProvider>
        </MemoryRouter>
      </React.StrictMode>,
    );
    await waitFor(() => assert.ok(streams2.length > countBeforeSwitch));
    const matrixStream = streams2[streams2.length - 1];
    const hitMatrix = makeHit("site-b", "m1", "Matrix-only");
    matrixStream.push("start", {
      keyword: "matrix",
      sites: [{ site_id: "site-b", site_name: "SiteB" }],
    });
    matrixStream.push("site_result", {
      site_id: "site-b",
      site_name: "SiteB",
      count: 1,
      elapsed_ms: 5,
      items: [hitMatrix],
    });
    matrixStream.push("done", {
      total: 1,
      elapsed_ms: 6,
      sites: [{ site_id: "site-b", site_name: "SiteB", count: 1, error: null, elapsed_ms: 5 }],
      items: [hitMatrix],
    });
    matrixStream.close();
    await waitFor(() => assert.ok(screen.getByText("Matrix-only")));
    assert.equal(screen.queryByText("B-primary-result"), null);
    assert.equal(screen.queryByText("A-page2-result"), null);
  } finally {
    restore2();
  }
});

test("Round 28 filtered page still permits next page", async () => {
  // 1. Page 1 has A-visible; Page 2 has raw B-filtered dropped by aggregate hook (done.items=[]);
  //    Page 3 has C-visible; Page 4 repeats already-seen items -> stops cleanly.
  const hitA = makeHit("site-a", "a1", "A-visible");
  const hitB = makeHit("site-a", "b1", "B-filtered");
  const hitC = makeHit("site-a", "c1", "C-visible");
  const restore = installFetchEnv((url, init) => {
    const u = new URL(url, "http://localhost");
    const page = u.searchParams.get("page");
    const sse = createControlledSse(url, init?.signal);
    if (!page) {
      sse.push("start", { keyword: "dune", sites: [{ site_id: "site-a", site_name: "SiteA" }] });
      sse.push("site_result", { site_id: "site-a", site_name: "SiteA", count: 1, elapsed_ms: 5, items: [hitA] });
      sse.push("done", { total: 1, elapsed_ms: 6, sites: [{ site_id: "site-a", site_name: "SiteA", count: 1, error: null, elapsed_ms: 5 }], items: [hitA] });
    } else if (page === "2") {
      sse.push("start", { keyword: "dune", sites: [{ site_id: "site-a", site_name: "SiteA" }] });
      sse.push("site_result", { site_id: "site-a", site_name: "SiteA", count: 1, elapsed_ms: 5, items: [hitB] });
      sse.push("done", { total: 0, elapsed_ms: 6, sites: [{ site_id: "site-a", site_name: "SiteA", count: 1, error: null, elapsed_ms: 5 }], items: [] });
    } else if (page === "3") {
      sse.push("start", { keyword: "dune", sites: [{ site_id: "site-a", site_name: "SiteA" }] });
      sse.push("site_result", { site_id: "site-a", site_name: "SiteA", count: 1, elapsed_ms: 5, items: [hitC] });
      sse.push("done", { total: 1, elapsed_ms: 6, sites: [{ site_id: "site-a", site_name: "SiteA", count: 1, error: null, elapsed_ms: 5 }], items: [hitC] });
    } else {
      sse.push("start", { keyword: "dune", sites: [{ site_id: "site-a", site_name: "SiteA" }] });
      sse.push("site_result", { site_id: "site-a", site_name: "SiteA", count: 1, elapsed_ms: 5, items: [hitA] });
      sse.push("done", { total: 1, elapsed_ms: 6, sites: [{ site_id: "site-a", site_name: "SiteA", count: 1, error: null, elapsed_ms: 5 }], items: [hitA] });
    }
    sse.close();
    return sse.response;
  });
  try {
    renderSearch("dune");
    await waitFor(() => assert.ok(screen.getByText("A-visible")));
    fireEvent.click(screen.getByRole("button", { name: "加载更多（第 2 页）" }));

    const loadPage3 = await waitFor(() =>
      screen.getByRole("button", { name: "加载更多（第 3 页）" }),
    );
    assert.equal(screen.queryByText("B-filtered")?.textContent ?? null, null);

    fireEvent.click(loadPage3);
    await waitFor(() => assert.ok(screen.getByText("C-visible")));

    const loadPage4 = await waitFor(() =>
      screen.getByRole("button", { name: "加载更多（第 4 页）" }),
    );
    fireEvent.click(loadPage4);
    await waitFor(() => assert.ok(screen.getByText("已加载全部 4 页结果")));
  } finally {
    restore();
  }

  // 2. First page itself is completely filtered by aggregate hook -> page 2 button is still offered;
  //    then page 3 is truly empty upstream -> stops pagination.
  const hitP1Raw = makeHit("site-a", "p1-raw", "Page1-Filtered-Out");
  const hitP2Ok = makeHit("site-a", "p2-ok", "Page2-Visible");
  const restore2 = installFetchEnv((url, init) => {
    const u = new URL(url, "http://localhost");
    const page = u.searchParams.get("page");
    const sse = createControlledSse(url, init?.signal);
    if (!page) {
      sse.push("start", { keyword: "dune", sites: [{ site_id: "site-a", site_name: "SiteA" }] });
      sse.push("site_result", { site_id: "site-a", site_name: "SiteA", count: 1, elapsed_ms: 5, items: [hitP1Raw] });
      sse.push("done", { total: 0, elapsed_ms: 6, sites: [{ site_id: "site-a", site_name: "SiteA", count: 1, error: null, elapsed_ms: 5 }], items: [] });
    } else if (page === "2") {
      sse.push("start", { keyword: "dune", sites: [{ site_id: "site-a", site_name: "SiteA" }] });
      sse.push("site_result", { site_id: "site-a", site_name: "SiteA", count: 1, elapsed_ms: 5, items: [hitP2Ok] });
      sse.push("done", { total: 1, elapsed_ms: 6, sites: [{ site_id: "site-a", site_name: "SiteA", count: 1, error: null, elapsed_ms: 5 }], items: [hitP2Ok] });
    } else {
      sse.push("start", { keyword: "dune", sites: [{ site_id: "site-a", site_name: "SiteA" }] });
      sse.push("site_result", { site_id: "site-a", site_name: "SiteA", count: 0, elapsed_ms: 5, items: [] });
      sse.push("done", { total: 0, elapsed_ms: 6, sites: [{ site_id: "site-a", site_name: "SiteA", count: 0, error: null, elapsed_ms: 5 }], items: [] });
    }
    sse.close();
    return sse.response;
  });
  try {
    renderSearch("dune");
    const loadPage2 = await waitFor(() =>
      screen.getByRole("button", { name: "加载更多（第 2 页）" }),
    );
    assert.equal(screen.queryByText("Page1-Filtered-Out")?.textContent ?? null, null);
    fireEvent.click(loadPage2);
    await waitFor(() => assert.ok(screen.getByText("Page2-Visible")));

    const loadPage3 = await waitFor(() =>
      screen.getByRole("button", { name: "加载更多（第 3 页）" }),
    );
    fireEvent.click(loadPage3);
    await waitFor(() => assert.ok(screen.getByText("已加载全部 3 页结果")));
  } finally {
    restore2();
  }
});

test("Round 28 default policy order survives rendering", async () => {
  const hitB = makeHit("site-a", "b1", "Hit-Beta", { seeders: 1, release: { ...makeHit("site-a", "b1", "Hit-Beta").release, resolution: "1080p" } });
  const hitA = makeHit("site-a", "a1", "Hit-Alpha", { seeders: 10, release: { ...makeHit("site-a", "a1", "Hit-Alpha").release, resolution: "1080p" } });
  const hitC = makeHit("site-a", "c1", "Hit-Gamma", { seeders: 100, release: { ...makeHit("site-a", "c1", "Hit-Gamma").release, resolution: "2160p" } });

  const readRenderedTitles = () => {
    const list = document.querySelector("ul.space-y-2");
    assert.ok(list, "expected list view ul");
    return [...list.querySelectorAll("li")].map((li) => {
      const text = li.textContent ?? "";
      if (text.includes("Hit-Beta")) return "B";
      if (text.includes("Hit-Alpha")) return "A";
      if (text.includes("Hit-Gamma")) return "C";
      return text;
    });
  };

  const restore = installFetchEnv((url, init) => {
    if (url.includes("/search/history/")) {
      return new Response(
        JSON.stringify({
          ok: true,
          data: {
            items: [hitB, hitA],
            sites: [{ site_id: "site-a", site_name: "SiteA", count: 2, error: null, elapsed_ms: 5 }],
            elapsed_ms: 5,
            snapshot_at: "2026-12-14T00:00:00Z",
          },
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      );
    }
    const sse = createControlledSse(url, init?.signal);
    sse.push("start", { keyword: "dune", sites: [{ site_id: "site-a", site_name: "SiteA" }] });
    sse.push("site_result", {
      site_id: "site-a",
      site_name: "SiteA",
      count: 3,
      elapsed_ms: 5,
      items: [hitB, hitA, hitC],
    });
    sse.push("done", {
      total: 3,
      elapsed_ms: 6,
      sites: [{ site_id: "site-a", site_name: "SiteA", count: 3, error: null, elapsed_ms: 5 }],
      items: [hitB, hitA, hitC],
    });
    sse.close();
    return sse.response;
  });

  try {
    // 1. Default policy order preserves backend order [B, A, C] despite seeders 1 < 10 < 100.
    const rendered = renderSearch("dune");
    await waitFor(() => assert.equal(document.querySelectorAll("ul.space-y-2 li").length, 3));
    assert.deepEqual(readRenderedTitles(), ["B", "A", "C"]);
    assert.equal(new URLSearchParams(window.location.search).get("sort"), null);

    // Filtering preserves relative policy order [B, A].
    fireEvent.click(screen.getByRole("button", { name: /^1080p/ }));
    await waitFor(() => assert.equal(document.querySelectorAll("ul.space-y-2 li").length, 2));
    assert.deepEqual(readRenderedTitles(), ["B", "A"]);

    // 2. Explicit user selection of "做种数" switches order to [A, B] and persists sort=seeders:desc.
    fireEvent.click(screen.getByRole("button", { name: /^排序：/ }));
    fireEvent.click(screen.getByRole("button", { name: "做种数" }));
    await waitFor(() => assert.deepEqual(readRenderedTitles(), ["A", "B"]));
    assert.equal(new URLSearchParams(window.location.search).get("sort"), "seeders:desc");

    // 3. Reloading with ?sort=seeders:desc restores explicit seeder ordering [C, A, B].
    rendered.unmount();
    const rendered2 = render(
      <React.StrictMode>
        <MemoryRouter initialEntries={[`/search${window.location.search}`]}>
          <FeedbackProvider>
            <SessionProvider
              value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "ep-1" }}
            >
              <SearchResults
                query={{
                  keyword: "dune",
                  scope: {
                    label: null,
                    categories: [],
                    siteIds: [],
                    posterMode: false,
                    skipHistory: false,
                  },
                }}
              />
            </SessionProvider>
          </FeedbackProvider>
        </MemoryRouter>
      </React.StrictMode>,
    );
    await waitFor(() => assert.equal(document.querySelectorAll("ul.space-y-2 li").length, 3));
    assert.deepEqual(readRenderedTitles(), ["C", "A", "B"]);

    // 4. Switching back to "默认顺序" removes sort param and restores [B, A, C]; re-clicking does not reverse.
    fireEvent.click(screen.getByRole("button", { name: /^排序：/ }));
    fireEvent.click(screen.getByRole("button", { name: "默认顺序" }));
    await waitFor(() => assert.deepEqual(readRenderedTitles(), ["B", "A", "C"]));
    assert.equal(new URLSearchParams(window.location.search).get("sort"), null);
    fireEvent.click(screen.getByRole("button", { name: "排序：默认顺序" }));
    fireEvent.click(screen.getByRole("button", { name: "默认顺序" }));
    assert.deepEqual(readRenderedTitles(), ["B", "A", "C"]);

    // 5. History snapshot also preserves server order [B, A] under default sort.
    rendered2.unmount();
    render(
      <React.StrictMode>
        <MemoryRouter initialEntries={["/search?q=dune&view=list"]}>
          <FeedbackProvider>
            <SessionProvider
              value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "ep-1" }}
            >
              <SearchResults
                query={{
                  keyword: "dune",
                  snapshotId: "snap-1",
                  scope: {
                    label: null,
                    categories: [],
                    siteIds: [],
                    posterMode: false,
                    skipHistory: false,
                  },
                }}
              />
            </SessionProvider>
          </FeedbackProvider>
        </MemoryRouter>
      </React.StrictMode>,
    );
    await waitFor(() => assert.equal(document.querySelectorAll("ul.space-y-2 li").length, 2));
    assert.deepEqual(readRenderedTitles(), ["B", "A"]);
  } finally {
    restore();
  }
});
