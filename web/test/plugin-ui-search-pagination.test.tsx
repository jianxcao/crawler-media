import "./plugin-ui-env";

import assert from "node:assert/strict";
import test from "node:test";
import { act, fireEvent, screen, waitFor } from "@testing-library/react";

import type { SearchStreamSite, SiteSearchStatus, TorrentHit } from "../lib/api/search";
import {
  createControlledSse,
  installFetchEnv,
  makeHit,
  renderSearch,
  renderStreamHook,
  siteA,
  siteB,
  type ControlledSse,
} from "./support/search-stream";

const first = makeHit(siteA.site_id, "first", "First-page-hit");
const secondA = makeHit(siteA.site_id, "second", "Second-page-alpha");
const secondB = makeHit(siteB.site_id, "second", "Second-page-beta");

const ok = (site: SearchStreamSite, count: number) => ({ ...site, count, error: null, elapsed_ms: 1 });
const timedOut = (site: SearchStreamSite) => ({ ...site, count: 0, error: "响应超时", elapsed_ms: 42 });
const start = (stream: ControlledSse, sites: SearchStreamSite[], keyword = "dune") =>
  stream.push("start", { keyword, sites });
const siteResult = (stream: ControlledSse, site: SearchStreamSite, ...items: TorrentHit[]) =>
  stream.push("site_result", { ...ok(site, items.length), items });
const finish = (stream: ControlledSse, items: TorrentHit[], sites: SiteSearchStatus[]) =>
  stream.push("done", { items, sites, total: items.length, elapsed_ms: 42 });

for (const source of ["site_error", "done-only", "missing site status", "missing start"] as const) {
  test(`Round 29 failed next page: ${source} cannot advance the cursor`, async (t) => {
    const { result, streams, restore } = renderStreamHook();
    t.after(restore);
    // Page one and page two have different effective scopes after search.before.
    start(streams[0], [siteA]);
    finish(streams[0], [first], [ok(siteA, 1)]);
    await waitFor(() => assert.equal(result.current.phase, "done"));

    act(() => result.current.loadMore());
    const next = streams[1];
    if (source !== "missing start") start(next, [siteB]);
    if (source === "site_error") next.push("site_error", timedOut(siteB));
    // A site_error must not be erased by an inconsistent success summary.
    const statuses = source === "done-only" ? [timedOut(siteB)]
      : source === "missing site status" ? [] : [ok(siteB, 0)];
    finish(next, [], statuses);
    await waitFor(() => assert.equal(result.current.loadingMore, false));

    assert.equal(result.current.page, 1);
    assert.equal(result.current.exhausted, false);
    assert.deepEqual(result.current.items, [first]);
    assert.equal(result.current.siteProgress[0].phase, "ok");
    assert.ok(result.current.pageError);
    if (source !== "missing start") assert.match(result.current.pageError, /SiteB/);
  });
}

test("Round 29 partial page failure offers a full-page retry and retains committed hits in policy order", async (t) => {
  const streams: ControlledSse[] = [];
  t.after(installFetchEnv((url, init) => {
    const stream = createControlledSse(url, init?.signal);
    streams.push(stream);
    return stream.response;
  }));
  const firstB = makeHit(siteB.site_id, "first-b", "First-page-retry");
  renderSearch();
  const primary = streams.at(-1)!;
  start(primary, [siteA, siteB]);
  siteResult(primary, siteA, first);
  primary.push("site_error", timedOut(siteB));
  finish(primary, [first], [ok(siteA, 1), timedOut(siteB)]);
  await screen.findByRole("button", { name: "加载更多（第 2 页）" });

  fireEvent.click(screen.getByTitle("查看各站点的搜索详情"));
  fireEvent.click(screen.getByRole("button", { name: "重试该站" }));
  const firstPageRetry = streams.at(-1)!;
  start(firstPageRetry, [siteB]);
  finish(firstPageRetry, [firstB], [ok(siteB, 1)]);
  await screen.findByText(firstB.title);
  fireEvent.click(screen.getByTitle("查看各站点的搜索详情"));

  fireEvent.click(screen.getByRole("button", { name: "加载更多（第 2 页）" }));
  const failed = streams.at(-1)!;
  start(failed, [siteA, siteB]);
  siteResult(failed, siteA, first, secondA);
  await screen.findByText(secondA.title);
  failed.push("site_error", timedOut(siteB));
  finish(failed, [secondA], [ok(siteA, 2), timedOut(siteB)]);

  const retry = await screen.findByRole("button", { name: "重试第 2 页" });
  assert.match(screen.getByRole("alert").textContent ?? "", /SiteB.*响应超时/);
  assert.ok(screen.getByText(first.title));
  assert.ok(screen.getByText(firstB.title));
  assert.equal(screen.queryByText(secondA.title), null);
  fireEvent.click(retry);

  const retried = streams.at(-1)!;
  const params = new URL(retried.url, window.location.href).searchParams;
  assert.equal(params.get("page"), "2");
  assert.deepEqual(params.getAll("sites"), []);
  assert.equal(params.get("save_history"), null);
  start(retried, [siteA, siteB]);
  siteResult(retried, siteA, first, secondA);
  siteResult(retried, siteB, secondB);
  finish(retried, [secondB, first, secondA], [ok(siteA, 2), ok(siteB, 1)]);
  await screen.findByRole("button", { name: "加载更多（第 3 页）" });

  assert.equal(screen.queryByRole("alert"), null);
  const titles = [first.title, firstB.title, secondB.title, secondA.title];
  const rows = [...document.querySelectorAll("ul.space-y-2 > li")];
  assert.deepEqual(rows.map((row) => titles.find((title) => row.textContent?.includes(title))), titles);
});

test("Round 29 failed pages leave raw keys uncommitted, while repeat-only success ends pagination", async (t) => {
  const { result, streams, restore } = renderStreamHook();
  t.after(restore);
  start(streams[0], [siteA]);
  finish(streams[0], [first], [ok(siteA, 1)]);
  await waitFor(() => assert.equal(result.current.phase, "done"));

  act(() => result.current.loadMore());
  start(streams[1], [siteA, siteB]);
  siteResult(streams[1], siteA, secondA);
  finish(streams[1], [secondA], [ok(siteA, 1), timedOut(siteB)]);
  await waitFor(() => assert.equal(result.current.loadingMore, false));
  assert.equal(result.current.page, 1);

  // The same raw hit from the failed attempt is still new when the successful page is filtered out.
  act(() => result.current.loadMore());
  start(streams[2], [siteA]);
  siteResult(streams[2], siteA, secondA);
  finish(streams[2], [], [ok(siteA, 1)]);
  await waitFor(() => assert.equal(result.current.page, 2));
  assert.equal(result.current.exhausted, false);
  assert.deepEqual(result.current.items, [first]);

  // Even with a non-empty upstream page, no new raw key means pagination is exhausted.
  act(() => result.current.loadMore());
  start(streams[3], [siteA]);
  siteResult(streams[3], siteA, secondA);
  finish(streams[3], [], [ok(siteA, 1)]);
  await waitFor(() => assert.equal(result.current.page, 3));
  assert.equal(result.current.exhausted, true);
  assert.deepEqual(result.current.items, [first]);
});

test("Round 29 an overlapping load trigger cannot clear its page's loading state", async (t) => {
  const { result, streams, restore } = renderStreamHook();
  t.after(restore);
  start(streams[0], [siteA]);
  finish(streams[0], [first], [ok(siteA, 1)]);
  await waitFor(() => assert.equal(result.current.phase, "done"));

  await act(async () => {
    result.current.loadMore();
    result.current.loadMore();
  });
  assert.equal(result.current.loadingMore, true, "a superseded stream must not re-enable the control");
  const active = streams.at(-1)!;
  start(active, [siteA]);
  finish(active, [], [ok(siteA, 0)]);
  await waitFor(() => assert.equal(result.current.loadingMore, false));
  assert.equal(result.current.page, 2);
  assert.equal(result.current.exhausted, true);
  assert.deepEqual(result.current.items, [first]);
});

test("Round 29 switching queries drops old retry state without touching a new page", async (t) => {
  const { result, streams, restore, query, rerender } = renderStreamHook();
  t.after(restore);
  start(streams[0], [siteA]);
  finish(streams[0], [first], [ok(siteA, 1)]);
  await waitFor(() => assert.equal(result.current.phase, "done"));

  act(() => result.current.loadMore());
  streams[1].close();
  await waitFor(() => assert.equal(result.current.loadingMore, false));
  assert.ok(result.current.pageError);
  act(() => result.current.loadMore());
  const oldRetry = streams[2];
  start(oldRetry, [siteA]);
  siteResult(oldRetry, siteA, secondA);
  await waitFor(() => assert.deepEqual(result.current.items, [first, secondA]));

  rerender({ ...query, keyword: "matrix" });
  const matrix = makeHit(siteB.site_id, "matrix", "Matrix-first");
  start(streams[3], [siteB], "matrix");
  finish(streams[3], [matrix], [ok(siteB, 1)]);
  await waitFor(() => assert.equal(result.current.phase, "done"));
  act(() => result.current.loadMore());
  await act(async () => { finish(oldRetry, [], [timedOut(siteA)]); });

  assert.equal(result.current.loadingMore, true);
  assert.equal(result.current.pageError, null);
  assert.deepEqual(result.current.items, [matrix]);
  start(streams[4], [siteB], "matrix");
  finish(streams[4], [], [ok(siteB, 0)]);
  await waitFor(() => assert.equal(result.current.page, 2));
  assert.equal(result.current.exhausted, true);
});
