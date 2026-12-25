import "../plugin-ui-env";

import { cleanup, render, renderHook } from "@testing-library/react";
import React from "react";
import { MemoryRouter } from "react-router-dom";

import { FeedbackProvider } from "../../components/feedback";
import { SearchResults } from "../../components/search-results";
import { useSearchStream } from "../../components/search/use-search-stream";
import type { SessionView } from "../../lib/api/auth";
import type { TorrentHit } from "../../lib/api/search";
import type { SearchQuery } from "../../lib/search-url";
import { SessionProvider } from "../../lib/session";

export const ADMIN_SESSION: SessionView = {
  id: "user-admin-1",
  username: "admin",
  nickname: "Admin",
  avatar_url: null,
  role: "admin",
  capabilities: { allow_subscribe: true, allow_search: true, allow_direct_download: true },
};

export function makeHit(
  siteId: string,
  id: string,
  title: string,
  overrides: Partial<TorrentHit> = {},
): TorrentHit {
  return {
    site_id: siteId,
    site_name: siteId.toUpperCase(),
    id,
    title,
    enclosure: `https://example.test/${siteId}/${id}.torrent`,
    size_bytes: 1_000_000_000,
    seeders: 10,
    leechers: 1,
    snatched: 5,
    free: true,
    hr: false,
    upload_time: "2026-12-01T00:00:00Z",
    detail_url: null,
    category: "Movie",
    poster_url: null,
    imdb_id: null,
    release: {
      title,
      year: 2026,
      season: null,
      episode: null,
      episode_to: null,
      resolution: "1080p",
      source: "WEB-DL",
      codec: "H.265",
      hdr: null,
      group: "GRP",
      confidence: "high",
    },
    ...overrides,
  };
}

export interface ControlledSse {
  url: string;
  response: Response;
  push(event: string, data: unknown): void;
  close(): void;
}

export function createControlledSse(url: string, signal?: AbortSignal | null): ControlledSse {
  const encoder = new TextEncoder();
  let controller!: ReadableStreamDefaultController<Uint8Array>;
  const stream = new ReadableStream<Uint8Array>({
    start(ctrl) { controller = ctrl; },
  });
  let closed = false;
  const closeNow = () => {
    if (closed) return;
    closed = true;
    controller.close();
  };
  if (signal) {
    if (signal.aborted) closeNow();
    else signal.addEventListener("abort", closeNow, { once: true });
  }
  const response = new Response(stream, {
    status: 200,
    headers: { "Content-Type": "text/event-stream" },
  });
  return {
    url,
    response,
    push(event: string, data: unknown) {
      if (closed) return;
      const chunk = encoder.encode(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`);
      controller.enqueue(chunk);
    },
    close: closeNow,
  };
}

export function installFetchEnv(
  handler: (url: string, init?: RequestInit) => Response | Promise<Response>,
) {
  const origFetch = globalThis.fetch;
  const origWinFetch = window.fetch;
  const origRaf = globalThis.requestAnimationFrame;
  const origCaf = globalThis.cancelAnimationFrame;
  window.history.replaceState(null, "", "/search?q=dune&view=list");
  globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) =>
    setTimeout(() => cb(0), 0) as unknown as number) as typeof requestAnimationFrame;
  globalThis.cancelAnimationFrame = ((id: number) => clearTimeout(id)) as typeof cancelAnimationFrame;
  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url =
      typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    if (url.includes("/search/torrents/stream") || url.includes("/search/history/")) {
      return await handler(url, init);
    }
    return new Response(JSON.stringify({ ok: true, data: [] }), {
      status: 200,
      headers: { "Content-Type": "application/json" },
    });
  }) as typeof fetch;
  window.fetch = globalThis.fetch;
  return () => {
    globalThis.requestAnimationFrame = origRaf;
    globalThis.cancelAnimationFrame = origCaf;
    globalThis.fetch = origFetch;
    window.fetch = origWinFetch;
    cleanup();
    window.history.replaceState(null, "", "/search");
  };
}

export function renderSearch(keyword = "dune") {
  return render(
    <React.StrictMode>
      <MemoryRouter initialEntries={[`/search?q=${encodeURIComponent(keyword)}&view=list`]}>
        <FeedbackProvider>
          <SessionProvider
            value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "ep-1" }}
          >
            <SearchResults
              query={{
                keyword,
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
}

export const siteA = { site_id: "site-a", site_name: "SiteA" };
export const siteB = { site_id: "site-b", site_name: "SiteB" };

export function renderStreamHook() {
  const streams: ControlledSse[] = [];
  const restore = installFetchEnv((url, init) => {
    const sse = createControlledSse(url, init?.signal);
    streams.push(sse);
    return sse.response;
  });
  const query: SearchQuery = {
    keyword: "dune",
    scope: { label: null, categories: [], siteIds: [], posterMode: false, skipHistory: false },
  };
  const hook = renderHook((q: SearchQuery) => useSearchStream(q, () => {}), { initialProps: query });
  return { ...hook, streams, restore, query };
}
