import "./plugin-ui-env";

import assert from "node:assert/strict";
import test from "node:test";
import React from "react";
import { cleanup, fireEvent, render, waitFor, within } from "@testing-library/react";

import { PluginProcessBanner, PluginProcessPanel } from "../components/plugins/PluginProcessPanel";
import { parseProcessLogLine } from "../components/plugins/processLogFormat";

const PLUGIN_ID = "cm.pan115";
const PKG_SHA = "a".repeat(64);
const BIN_SHA = "b".repeat(64);

function okEnvelope(data: unknown): Response {
  return new Response(JSON.stringify({ ok: true, data }), {
    status: 200,
    headers: { "content-type": "application/json" },
  });
}

test("PluginProcessPanel requires password reauth and hash confirmation before granting process trust", async (t) => {
  const calls: Array<{ url: string; method: string; body: Record<string, unknown> | null }> = [];
  let trusted = false;
  let trustRevision = 0;

  const origFetch = globalThis.fetch;
  globalThis.fetch = async (input, init) => {
    const url = typeof input === "string" ? input : input.toString();
    const method = (init?.method ?? "GET").toUpperCase();
    const body =
      typeof init?.body === "string" ? (JSON.parse(init.body) as Record<string, unknown>) : null;
    calls.push({ url, method, body });

    if (url.endsWith(`/plugins/${PLUGIN_ID}/process/status`)) {
      return okEnvelope({
        status: {
          plugin_id: PLUGIN_ID,
          state: trusted ? "ready" : "stopped",
          pid: trusted ? 4321 : null,
          platform: "darwin-arm64",
          socket_path: null,
          restart_count: 0,
          last_exit_code: null,
          last_error: null,
          active_jobs: 0,
          started_at: null,
        },
        trust: {
          platform: "darwin-arm64",
          binary_path: "bin/pan115",
          binary_sha256: BIN_SHA,
          package_sha256: PKG_SHA,
          trusted,
          trust_revision: trustRevision,
        },
      });
    }
    if (url.endsWith("/plugin-reauth")) {
      return okEnvelope({
        reauth_token: "reauth-proc-123",
        expires_at: new Date(Date.now() + 60_000).toISOString(),
        purpose: "plugin-process-trust",
      });
    }
    if (url.endsWith(`/plugins/${PLUGIN_ID}/process-trust/grant`)) {
      trusted = true;
      trustRevision += 1;
      return okEnvelope({ revision: trustRevision });
    }
    if (url.endsWith(`/plugins/${PLUGIN_ID}/process-trust/revoke`)) {
      trusted = false;
      trustRevision += 1;
      return okEnvelope({ revision: trustRevision });
    }
    if (url.includes(`/plugins/${PLUGIN_ID}/process/logs`)) {
      return okEnvelope({ lines: ["1000 [stdout] ready"] });
    }
    throw new Error(`Unexpected fetch: ${method} ${url}`);
  };

  let changedCount = 0;
  t.after(() => {
    globalThis.fetch = origFetch;
    cleanup();
  });

  const view = render(
    <PluginProcessPanel
      pluginId={PLUGIN_ID}
      writableDirSlots={["cache_dir"]}
      onChanged={() => {
        changedCount += 1;
      }}
    />,
  );

  const grantBtn = await view.findByRole("button", { name: "授予执行信任" });
  fireEvent.click(grantBtn);

  // Clicking grant must open the password confirmation dialog instead of immediately POSTing grant.
  assert.equal(
    calls.some((c) => c.url.endsWith("/process-trust/grant")),
    false,
    "grant must not fire before admin reauth password confirmation",
  );
  const dialog = await view.findByRole("dialog");
  assert.ok(dialog.textContent?.includes(PKG_SHA));
  assert.ok(dialog.textContent?.includes(BIN_SHA));

  const pwInput = within(dialog).getByLabelText(/管理员密码|密码/);
  fireEvent.change(pwInput, { target: { value: "admin-secret-pw" } });
  fireEvent.click(within(dialog).getByRole("button", { name: /确认授予|确认信任/ }));

  await waitFor(() => {
    assert.ok(calls.some((c) => c.url.endsWith("/process-trust/grant")));
  });

  const reauthCall = calls.find((c) => c.url.endsWith("/plugin-reauth"));
  assert.deepEqual(reauthCall?.body, {
    password: "admin-secret-pw",
    purpose: "plugin-process-trust",
  });
  const grantCall = calls.find((c) => c.url.endsWith("/process-trust/grant"));
  assert.deepEqual(grantCall?.body, {
    expected_revision: 0,
    reauth_token: "reauth-proc-123",
    package_sha256: PKG_SHA,
    binary_sha256: BIN_SHA,
  });
  assert.equal(changedCount, 1);

  const revokeBtn = await view.findByRole("button", { name: "撤销执行信任" });
  fireEvent.click(revokeBtn);
  await waitFor(() => {
    assert.ok(calls.some((c) => c.url.endsWith("/process-trust/revoke")));
  });
  assert.equal(changedCount, 2);

  fireEvent.click(view.getByRole("button", { name: "查看日志" }));
  await view.findByText("ready");
  assert.equal(view.container.textContent?.includes("1000 [stdout]"), false);
});

test("parseProcessLogLine strips legacy stdout prefix and extracts level and fields", () => {
  const legacy = parseProcessLogLine(
    "1798289860569 [stdout] 2026-12-26T12:57:40.569502Z  INFO cookie fast two-stage sync completed cloud_dir=/test dirs=5 files=3",
  );
  assert.equal(legacy.stream, "stdout");
  assert.equal(legacy.timestamp, "2026-12-26T12:57:40.569502Z");
  assert.ok(legacy.localTime);
  assert.equal(legacy.level, "INFO");
  assert.equal(legacy.message, "cookie fast two-stage sync completed");
  assert.deepEqual(legacy.fields, [
    { key: "cloud_dir", value: "/test" },
    { key: "dirs", value: "5" },
    { key: "files", value: "3" },
  ]);

  const stderr = parseProcessLogLine("[stderr] 2026-12-26T12:57:40.000Z  WARN something failed reason=\"timeout\"");
  assert.equal(stderr.stream, "stderr");
  assert.equal(stderr.level, "WARN");
  assert.equal(stderr.message, "something failed");
  assert.deepEqual(stderr.fields, [{ key: "reason", value: "timeout" }]);

  const quoted = parseProcessLogLine(
    '2026-12-26T12:57:36.920080Z  INFO starting cm.pan115 process plugin listen=Unix("/tmp/cm-psock/a.sock")',
  );
  assert.equal(quoted.level, "INFO");
  assert.equal(quoted.message, "starting cm.pan115 process plugin");
  assert.deepEqual(quoted.fields, [{ key: "listen", value: 'Unix("/tmp/cm-psock/a.sock")' }]);

  const plain = parseProcessLogLine("plain unstructured output");
  assert.equal(plain.stream, "stdout");
  assert.equal(plain.level, null);
  assert.equal(plain.timestamp, null);
  assert.equal(plain.message, "plain unstructured output");
  assert.deepEqual(plain.fields, []);
});

test("PluginProcessPanel log viewer filters by level and keyword", async (t) => {
  const origFetch = globalThis.fetch;
  globalThis.fetch = async (input) => {
    const url = typeof input === "string" ? input : input.toString();
    if (url.endsWith(`/plugins/${PLUGIN_ID}/process/status`)) {
      return okEnvelope({
        status: {
          plugin_id: PLUGIN_ID,
          state: "ready",
          pid: 123,
          platform: "darwin-arm64",
          socket_path: null,
          restart_count: 0,
          last_exit_code: null,
          last_error: null,
          active_jobs: 0,
          started_at: null,
        },
        trust: null,
      });
    }
    if (url.includes(`/plugins/${PLUGIN_ID}/process/logs`)) {
      return okEnvelope({
        lines: [
          "1798289860569 [stdout] 2026-12-26T12:57:40Z  INFO sync completed cloud_dir=/test files=3",
          "2026-12-26T12:57:41Z  WARN retrying request code=502",
        ],
      });
    }
    throw new Error(`Unexpected fetch: ${url}`);
  };
  t.after(() => {
    globalThis.fetch = origFetch;
    cleanup();
  });

  const view = render(<PluginProcessPanel pluginId={PLUGIN_ID} pluginEnabled />);
  fireEvent.click(await view.findByRole("button", { name: "查看日志" }));
  await view.findByText("sync completed");
  assert.ok(view.getByText("retrying request"));
  assert.equal(view.container.textContent?.includes("1798289860569"), false);

  fireEvent.click(view.getByRole("button", { name: "WARN" }));
  assert.equal(view.queryByText("sync completed"), null);
  assert.ok(view.getByText("retrying request"));

  fireEvent.click(view.getByRole("button", { name: "全部" }));
  fireEvent.change(view.getByLabelText("过滤日志关键词"), { target: { value: "/test" } });
  assert.ok(view.getByText("sync completed"));
  assert.equal(view.queryByText("retrying request"), null);
});

test("PluginProcessBanner stays hidden when trusted and ready, and exposes compact recovery/grant strips", async (t) => {
  let state: "ready" | "stopped" = "ready";
  let trusted = true;
  let restartCalls = 0;

  const origFetch = globalThis.fetch;
  globalThis.fetch = async (input, init) => {
    const url = typeof input === "string" ? input : input.toString();
    const method = (init?.method ?? "GET").toUpperCase();
    if (url.endsWith(`/plugins/${PLUGIN_ID}/process/status`)) {
      return okEnvelope({
        status: {
          plugin_id: PLUGIN_ID,
          state,
          pid: state === "ready" ? 1234 : null,
          platform: "darwin-arm64",
          socket_path: null,
          restart_count: 0,
          last_exit_code: null,
          last_error: null,
          active_jobs: 0,
          started_at: null,
        },
        trust: {
          platform: "darwin-arm64",
          binary_path: "bin/pan115",
          binary_sha256: BIN_SHA,
          package_sha256: PKG_SHA,
          trusted,
          trust_revision: 1,
        },
      });
    }
    if (method === "POST" && url.endsWith(`/plugins/${PLUGIN_ID}/process/restart`)) {
      restartCalls += 1;
      state = "ready";
      return okEnvelope({ restarted: true });
    }
    throw new Error(`Unexpected fetch: ${method} ${url}`);
  };

  t.after(() => {
    globalThis.fetch = origFetch;
    cleanup();
  });

  // 1. Healthy & trusted -> banner renders nothing
  const healthy = render(
    <PluginProcessBanner pluginId={PLUGIN_ID} pluginEnabled onOpenAdvanced={() => {}} />,
  );
  await waitFor(() => {
    assert.equal(healthy.container.textContent, "");
  });
  healthy.unmount();

  // 2. Enabled but stopped -> compact recovery strip with 重新拉起 button
  state = "stopped";
  const down = render(
    <PluginProcessBanner pluginId={PLUGIN_ID} pluginEnabled onOpenAdvanced={() => {}} />,
  );
  const recoverBtn = await down.findByRole("button", { name: "重新拉起" });
  fireEvent.click(recoverBtn);
  await waitFor(() => {
    assert.equal(restartCalls, 1);
    assert.equal(down.container.textContent, "");
  });
  down.unmount();

  // 3. Untrusted -> compact grant strip
  trusted = false;
  const untrusted = render(
    <PluginProcessBanner pluginId={PLUGIN_ID} pluginEnabled={false} onOpenAdvanced={() => {}} />,
  );
  await untrusted.findByRole("button", { name: "授予执行信任" });
});

test("PluginProcessPanel allows restarting a stopped enabled trusted process and refreshes on refreshKey", async (t) => {
  let statusCalls = 0;
  let state: "stopped" | "ready" = "stopped";
  let restartCalls = 0;

  const origFetch = globalThis.fetch;
  globalThis.fetch = async (input, init) => {
    const url = typeof input === "string" ? input : input.toString();
    const method = (init?.method ?? "GET").toUpperCase();
    if (url.endsWith(`/plugins/${PLUGIN_ID}/process/status`)) {
      statusCalls += 1;
      return okEnvelope({
        status: {
          plugin_id: PLUGIN_ID,
          state,
          pid: state === "ready" ? 8888 : null,
          platform: "darwin-arm64",
          socket_path: null,
          restart_count: 0,
          last_exit_code: null,
          last_error: null,
          active_jobs: 0,
          started_at: null,
        },
        trust: {
          platform: "darwin-arm64",
          binary_path: "bin/pan115",
          binary_sha256: BIN_SHA,
          package_sha256: PKG_SHA,
          trusted: true,
          trust_revision: 1,
        },
      });
    }
    if (method === "POST" && url.endsWith(`/plugins/${PLUGIN_ID}/process/restart`)) {
      restartCalls += 1;
      state = "ready";
      return okEnvelope({ restarted: true });
    }
    throw new Error(`Unexpected fetch: ${method} ${url}`);
  };

  t.after(() => {
    globalThis.fetch = origFetch;
    cleanup();
  });

  const view = render(
    <PluginProcessPanel pluginId={PLUGIN_ID} pluginEnabled refreshKey="k1" />,
  );
  const btn = await view.findByRole("button", { name: "重新拉起" });
  assert.equal((btn as HTMLButtonElement).disabled, false);
  fireEvent.click(btn);
  await waitFor(() => {
    assert.equal(restartCalls, 1);
    assert.ok(view.queryByRole("button", { name: "重启进程" }));
  });

  const before = statusCalls;
  view.rerender(<PluginProcessPanel pluginId={PLUGIN_ID} pluginEnabled refreshKey="k2" />);
  await waitFor(() => {
    assert.ok(statusCalls > before);
  });
});
