import "./plugin-ui-env";

import assert from "node:assert/strict";
import test from "node:test";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import React from "react";
import { MemoryRouter } from "react-router-dom";

import { FeedbackProvider } from "../components/feedback";
import { PluginConfigHost } from "../components/plugins/PluginConfigHost";
import type { SessionView } from "../lib/api/auth";
import { updatePluginConfig } from "../lib/api/plugins";
import { SessionProvider } from "../lib/session";

const ADMIN_SESSION: SessionView = {
  id: "user-admin-1",
  username: "admin",
  nickname: "Admin",
  avatar_url: null,
  role: "admin",
  capabilities: { allow_subscribe: true, allow_search: true, allow_direct_download: true },
};

test("Round 3 Slice F: clearing optional integer / site_id / downloader_id omits keys from PUT /config", async () => {
  const origFetch = globalThis.fetch;
  try {
    const putBodies: Array<Record<string, unknown>> = [];
    let currentRev = 1;
    let storedValues: Record<string, unknown> = {
      title: "keep-me",
      max_retries: 5,
      ratio_floor: null,
      site_id: "site-1",
      downloader_id: "dl-1",
    };
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      const method = init?.method ?? "GET";
      if (url.endsWith("/plugins/org.example.round3/ui")) {
        return new Response(
          JSON.stringify({ ok: false, error: { code: "plugin.no_ui", message: "headless" } }),
          { status: 404, headers: { "Content-Type": "application/json" } },
        );
      }
      if (url.endsWith("/config-schema")) {
        return new Response(
          JSON.stringify({
            ok: true,
            data: {
              plugin_id: "org.example.round3",
              schema_revision: "s-r3",
              schema: {
                type: "object",
                required: ["title"],
                properties: {
                  title: { type: "string", title: "标题" },
                  max_retries: { type: "integer", title: "最大重试", minimum: 1 },
                  ratio_floor: { type: "number", title: "最低分享率", minimum: 0.5 },
                  site_id: { type: "string", title: "目标站点", "x-ui": { widget: "site" } },
                  downloader_id: { type: "string", title: "下载器", "x-ui": { widget: "downloader" } },
                },
              },
            },
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      if (url.endsWith("/config") && method === "GET") {
        return new Response(
          JSON.stringify({
            ok: true,
            data: {
              plugin_id: "org.example.round3",
              revision: currentRev,
              config_revision: 1,
              schema_revision: "s-r3",
              tasks: [], values: storedValues,
            },
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      if (url.endsWith("/config") && method === "PUT") {
        const parsed = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        putBodies.push(parsed);
        currentRev += 1;
        storedValues = (parsed.values as Record<string, unknown>) ?? {};
        return new Response(
          JSON.stringify({
            ok: true,
            data: {
              plugin_id: "org.example.round3",
              revision: currentRev,
              config_revision: 2,
              schema_revision: "s-r3",
              tasks: [], values: storedValues,
            },
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      if (url.endsWith("/sites")) {
        return new Response(
          JSON.stringify({ ok: true, data: [{ id: "site-1", name: "Alpha PT" }] }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      if (url.endsWith("/downloaders")) {
        return new Response(
          JSON.stringify({ ok: true, data: [{ id: "dl-1", name: "qB Primary" }] }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      return new Response(JSON.stringify({ ok: true, data: [] }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    }) as typeof fetch;

    render(
      <MemoryRouter>
        <FeedbackProvider>
          <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "ep-1" }}>
            <PluginConfigHost
              pluginId="org.example.round3"
              credentialBound
              pluginEditable={true}
            />
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>,
    );

    const retriesInput = await waitFor(() => screen.getByLabelText("最大重试"));
    fireEvent.change(retriesInput, { target: { value: "" } });
    fireEvent.change(screen.getByLabelText("目标站点"), { target: { value: "" } });
    fireEvent.change(screen.getByLabelText("下载器"), { target: { value: "" } });
    fireEvent.click(screen.getByRole("button", { name: /保存配置/ }));

    await waitFor(() => assert.equal(putBodies.length, 1));
    const sentValues = putBodies[0].values as Record<string, unknown>;
    assert.deepEqual(sentValues, { title: "keep-me" });
    assert.deepEqual(putBodies[0], { schema_revision: "s-r3", expected_tasks: [], values: { title: "keep-me" } });
    assert.equal("max_retries" in sentValues, false);
    assert.equal("ratio_floor" in sentValues, false);
    assert.equal("site_id" in sentValues, false);
    assert.equal("downloader_id" in sentValues, false);

    await updatePluginConfig("org.example.round3", {
      schema_revision: "s-r3",
      expected_tasks: [],
      values: { title: "keep-me", site_id: "site-1" },
    }, currentRev);
    assert.deepEqual(putBodies[1], {
      schema_revision: "s-r3",
      expected_tasks: [],
      values: { title: "keep-me", site_id: "site-1" },
    });
  } finally {
    globalThis.fetch = origFetch;
    cleanup();
  }
});
