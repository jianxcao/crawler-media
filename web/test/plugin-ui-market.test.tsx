import "./plugin-ui-env";

import assert from "node:assert/strict";
import test, { type TestContext } from "node:test";
import { cleanup, fireEvent, screen, waitFor, within } from "@testing-library/react";
import React from "react";
import { MemoryRouter } from "react-router-dom";

import { FeedbackProvider } from "../components/feedback";
import {
  PluginAdvancedSettingsModal,
  resolvePluginRepositoryHref,
} from "../components/plugins/PluginAdvancedSettingsModal";
import { PluginManagerView } from "../components/plugins/PluginManagerView";
import { PluginMarketTab } from "../components/plugins/PluginMarketTab";
import { PluginUploadModal, prepareUpgradeWithSavedConfig } from "../components/plugins/PluginUploadModal";
import type { PluginRepositoryView, PluginSummaryView } from "../lib/api/plugins";
import { jsonResp } from "./plugin-ui-live-server";
import { ADMIN_SESSION, makeSummary, makeCatalogEntry, renderWithProviders } from "./plugin-ui-market-fixtures";
import { SessionProvider } from "../lib/session";

test("PluginManagerView repository settings modal manages custom repositories and hides internal builtin drivers", async () => {
  const origFetch = globalThis.fetch;
  let repos: PluginRepositoryView[] = [
    {
      id: "official",
      name: "crawler-media Official Plugins",
      index_url: "https://raw.githubusercontent.com/jianxcao/crawler-media-plugins/main/registry/index.json",
      enabled: true,
      builtin: true,
    },
  ];
  const savedRepoPayloads: Array<{ repos: PluginRepositoryView[]; idempotencyKey: string | null }> = [];

  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    const pathname = new URL(url, "http://localhost").pathname;
    const method = (init?.method ?? "GET").toUpperCase();
    const headers = new Headers(init?.headers);
    const body = typeof init?.body === "string" ? JSON.parse(init.body) : null;

    if (pathname === "/api/v1/plugins" && method === "GET") {
      return jsonResp([makeSummary({ id: "builtin.nexusphp-maintenance", name: "NexusPHP Site Maintenance", source: "builtin", enabled: true, lifecycle: "enabled" })]);
    }
    if (pathname === "/api/v1/plugin-repositories/official/catalog" && method === "GET") {
      return jsonResp({ repo_id: "official", repo_name: "crawler-media Official Plugins", plugins: [] });
    }
    if (pathname === "/api/v1/plugin-repositories/community/catalog" && method === "GET") {
      return jsonResp({ repo_id: "community", repo_name: "社区插件源", plugins: [] });
    }
    if (pathname === "/api/v1/plugin-repositories" && method === "GET") {
      return jsonResp({ repositories: repos });
    }
    if (pathname === "/api/v1/plugin-repositories" && method === "PUT") {
      repos = body.repositories;
      savedRepoPayloads.push({ repos, idempotencyKey: headers.get("Idempotency-Key") });
      return jsonResp({ repositories: repos });
    }
    throw new Error(`Unexpected fetch ${method} ${url}`);
  }) as typeof fetch;

  try {
    renderWithProviders(<PluginManagerView />);
    // Internal builtin driver MUST NOT appear in the user installed list
    await waitFor(() => assert.ok(screen.getByText(/已安装 \(0\)/)));
    assert.equal(screen.queryByText("NexusPHP Site Maintenance"), null);

    fireEvent.click(screen.getByRole("button", { name: "仓库源" }));
    const advDialog = await screen.findByRole("dialog", { name: "插件仓库与本地安装" });
    await waitFor(() => {
      assert.ok(within(advDialog).getAllByText("crawler-media Official Plugins").length >= 1);
      const toggleBtn = within(advDialog).getAllByRole("button", { name: "已启用" })[0] as HTMLButtonElement;
      assert.equal(toggleBtn.disabled, false);
    });
    assert.equal(within(advDialog).queryByText("Ed25519 信任密钥"), null);
    assert.equal(within(advDialog).queryByText("开发者模式"), null);

    fireEvent.change(within(advDialog).getByPlaceholderText("仓库 ID (如 community)"), { target: { value: "community" } });
    fireEvent.change(within(advDialog).getByPlaceholderText("显示名称"), { target: { value: "社区插件源" } });
    fireEvent.change(within(advDialog).getByPlaceholderText("https://.../registry/index.json"), {
      target: { value: "https://community.example.test/registry/index.json" },
    });
    fireEvent.click(within(advDialog).getByRole("button", { name: "添加仓库源" }));

    await waitFor(() => assert.equal(savedRepoPayloads.length, 1));
    assert.ok(savedRepoPayloads[0].idempotencyKey, "PUT /plugin-repositories must send Idempotency-Key");
    assert.equal(savedRepoPayloads[0].repos.length, 2);
    assert.equal(savedRepoPayloads[0].repos[1].id, "community");
    await waitFor(() => assert.ok(within(advDialog).getByText("社区插件源")));

    // Toggle custom repository off
    const toggleButtons = within(advDialog).getAllByRole("button", { name: "已启用" });
    fireEvent.click(toggleButtons[1]);
    await waitFor(() => assert.equal(savedRepoPayloads.length, 2));
    assert.equal(savedRepoPayloads[1].repos[1].enabled, false);
  } finally {
    cleanup();
    globalThis.fetch = origFetch;
  }
});

test("PluginMarketTab supports repo switching, filtering, reviewed install, and upgrade with state-reset retry", async () => {
  const origFetch = globalThis.fetch;
  let installed: PluginSummaryView[] = [
    makeSummary({ id: "cm.boost", name: "自动刷流", version: "1.0.0", lifecycle: "enabled", enabled: true, revision: 2 }),
  ];
  let prepareUpgradeAttempts = 0;
  let changedCalls = 0;
  const apiCalls: Array<{ method: string; url: string; body: unknown }> = [];

  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    const method = (init?.method ?? "GET").toUpperCase();
    const body = typeof init?.body === "string" ? JSON.parse(init.body) : null;
    apiCalls.push({ method, url, body });

    if (url.endsWith("/api/v1/plugin-repositories")) {
      return jsonResp({
        repositories: [
          { id: "official", name: "crawler-media Official Plugins", index_url: "https://plugins.example.test/index.json", enabled: true, builtin: true },
          { id: "mirror", name: "Mirror Repo", index_url: "https://mirror.example.test/index.json", enabled: true, builtin: false },
        ],
      });
    }
    if (url.endsWith("/api/v1/plugin-repositories/official/catalog")) {
      return jsonResp({
        repo_id: "official",
        repo_name: "crawler-media Official Plugins",
        plugins: [
          makeCatalogEntry({ id: "cm.checkin", name: "站点自动签到", version: "1.0.0" }),
          makeCatalogEntry({
            id: "cm.boost",
            name: "自动刷流",
            description: "自动管理 PT 刷流配额与磁盘水位。",
            version: "1.1.0",
            installed_version: "1.0.0",
            lifecycle: "enabled",
            update_available: true,
            capabilities: ["read:sites", "read:boost", "command:downloader.delete-files"],
          }),
        ],
      });
    }
    if (url.endsWith("/api/v1/plugin-repositories/mirror/catalog")) {
      return jsonResp({
        repo_id: "mirror",
        repo_name: "Mirror Repo",
        plugins: [makeCatalogEntry({ id: "org.mirror.notifier", name: "Mirror Notifier", version: "0.9.0", capabilities: ["kv"] })],
      });
    }
    if (url.endsWith("/api/v1/plugin-installations/prepare")) {
      return jsonResp({
        operation_id: "op-prep-inst",
        state: "succeeded",
        result: {
          preparation_id: "prep-inst-1",
          plugin_id: "cm.checkin",
          version: "1.0.0",
          package_hash: makeCatalogEntry().sha256, base_revision: 0,
          signature_status: "signed",
          signing_key_id: "860ADD6B5472C243",
          fingerprint: "f".repeat(64),
          consent_token: "consent-inst-1",
          expires_at: new Date(Date.now() + 60_000).toISOString(),
          grant_diff: {
            added: [{ capability: "read:sites", scope: "Global", sensitive: false }],
            kept: [],
            removed: [],
            required: ["read:sites"],
          },
          impact: { summary: "将安装官方签名插件 cm.checkin", requires_reauth: false, requires_drain: false, resets_state: false },
        },
      }, 202);
    }
    if (url.endsWith("/api/v1/plugin-installations")) {
      installed = [...installed, makeSummary({ id: "cm.checkin", version: "1.0.0", revision: 1 })];
      return jsonResp({ operation_id: "op-exec-inst", state: "succeeded" }, 202);
    }
    if (url.endsWith("/api/v1/plugins/cm.checkin") && method === "GET") {
      return jsonResp(installed.find((p) => p.id === "cm.checkin"));
    }
    if (url.endsWith("/api/v1/plugins/cm.checkin/enable")) {
      installed = installed.map((p) => (p.id === "cm.checkin" ? { ...p, enabled: true, lifecycle: "enabled", revision: 2 } : p));
      return jsonResp({ operation_id: "op-enable-chk", state: "succeeded" }, 202);
    }
    if (url.includes("/api/v1/plugins/cm.checkin/tasks?") || url.includes("/api/v1/plugins/cm.boost/tasks?")) {
      return jsonResp([]);
    }
    if (url.endsWith("/api/v1/plugins/cm.boost") && method === "GET") {
      return jsonResp({ ...installed.find((p) => p.id === "cm.boost"), task_count: 0 });
    }
    if (url.endsWith("/api/v1/plugins/cm.boost/config")) {
      return jsonResp({ plugin_id: "cm.boost", schema_revision: "s1", revision: 2, config_revision: 1, values: { dry_run: true }, secrets: {} });
    }
    if (url.endsWith("/api/v1/plugins/cm.boost/upgrades/prepare")) {
      prepareUpgradeAttempts += 1;
      if (prepareUpgradeAttempts === 1) {
        return new Response(
          JSON.stringify({ ok: false, error: { code: "plugin.state_schema_incompatible", message: "State schema 1 -> 2 需重置私有状态" } }),
          { status: 409, headers: { "Content-Type": "application/json" } },
        );
      }
      return jsonResp({
        operation_id: "op-prep-up",
        state: "succeeded",
        result: {
          preparation_id: "prep-up-1",
          plugin_id: "cm.boost",
          target_version: "1.1.0",
          version: "1.1.0",
          package_hash: makeCatalogEntry().sha256, base_revision: 2,
          signature_status: "signed",
          signing_key_id: "860ADD6B5472C243",
          state_policy: body.state_policy,
          target_config_digest: "d".repeat(64),
          consent_token: "consent-up-1",
          expires_at: new Date(Date.now() + 60_000).toISOString(),
          state_diff: { old_state_schema: 1, new_state_schema: 2, incompatible: true, reset_preview: { kv_entries: 3, blob_entries: 0 } },
          config_diff: { old_schema_revision: "abcd1234", new_schema_revision: "ef567890", existing_valid: true, errors: [] },
          grant_diff: { added: [], kept: [{ capability: "read:boost", scope: "Global", sensitive: false }], removed: [], required: ["read:boost"] },
          impact: { summary: "升级 cm.boost 至 v1.1.0", requires_reauth: true, requires_drain: true, resets_state: true },
        },
      }, 202);
    }
    if (url.endsWith("/api/v1/plugin-reauth")) {
      if (body.password === "wrong-pw") {
        return new Response(
          JSON.stringify({ ok: false, error: { code: "auth.invalid_credentials", message: "管理员密码错误" } }),
          { status: 401, headers: { "Content-Type": "application/json" } },
        );
      }
      return jsonResp({ reauth_token: "reauth-upgrade-1", expires_at: new Date(Date.now() + 60_000).toISOString(), purpose: body.purpose });
    }
    if (url.endsWith("/api/v1/plugins/cm.boost/upgrade")) {
      const result = { plugin_id: "cm.boost", package_hash: makeCatalogEntry().sha256,
        version: "1.1.0", revision: 5, generation: 2 };
      installed = installed.map((p) => p.id === "cm.boost" ? { ...p, ...result, enabled: false, lifecycle: "disabled" } : p);
      return jsonResp({ operation_id: "op-exec-up", state: "succeeded", result }, 202);
    }
    if (url.endsWith("/api/v1/plugins/cm.boost/enable")) {
      installed = installed.map((p) => p.id === "cm.boost"
        ? { ...p, enabled: true, lifecycle: "enabled", revision: 7, generation: 3 } : p);
      return jsonResp({ operation_id: "op-restart", state: "succeeded" }, 202);
    }
    throw new Error(`Unexpected fetch ${method} ${url}`);
  }) as typeof fetch;

  try {
    renderWithProviders(
      <PluginMarketTab installedPlugins={installed} onChanged={() => { changedCalls += 1; }} onOpenSources={() => {}} />,
    );

    await waitFor(() => assert.ok(screen.getByText("站点自动签到")));
    assert.ok(screen.getByText("自动刷流"));
    assert.ok(screen.getByText("可更新 v1.0.0 → v1.1.0"));

    // 1. Switch repository and search
    fireEvent.change(screen.getByLabelText("选择插件仓库"), { target: { value: "mirror" } });
    await waitFor(() => assert.ok(screen.getByText("Mirror Notifier")));
    fireEvent.change(screen.getByLabelText("选择插件仓库"), { target: { value: "official" } });
    await waitFor(() => assert.ok(screen.getByText("站点自动签到")));
    fireEvent.change(screen.getByPlaceholderText("搜索插件名称或说明…"), { target: { value: "签到" } });
    assert.ok(screen.getByText("站点自动签到"));
    assert.equal(screen.queryByText("自动刷流") === null, true);

    // 2. Installation waits for an explicit grant and leaves the plugin disabled.
    fireEvent.click(screen.getByRole("button", { name: "安装" }));
    const installDialog = await screen.findByRole("dialog", { name: "安装 站点自动签到" });
    const grant = within(installDialog).getByRole("checkbox", { name: /read:sites/ }) as HTMLInputElement;
    assert.equal(grant.checked, false);
    assert.equal(changedCalls, 0);
    fireEvent.click(grant);
    fireEvent.click(within(installDialog).getByRole("button", { name: "确认安装" }));
    await waitFor(() => assert.equal(changedCalls, 1));

    const prepInstCall = apiCalls.find((c) => c.url.endsWith("/api/v1/plugin-installations/prepare"));
    assert.deepEqual(prepInstCall?.body, { repo_id: "official", plugin_id: "cm.checkin", version: "1.0.0" });
    const execInstCall = apiCalls.find((c) => c.url.endsWith("/api/v1/plugin-installations"));
    assert.equal((execInstCall?.body as { trust_ui?: boolean })?.trust_ui, false);
    assert.equal(installed.find((p) => p.id === "cm.checkin")?.enabled, false);

    // 3. Reviewed upgrade with incompatible state retry + wrong password keeps form visible + valid reset reauth
    fireEvent.change(screen.getByPlaceholderText("搜索插件名称或说明…"), { target: { value: "" } });
    fireEvent.click(await screen.findByRole("button", { name: "更新到 v1.1.0" }));
    const upDialog = await screen.findByRole("dialog", { name: "更新 自动刷流" });
    await waitFor(() => assert.ok(within(upDialog).getByRole("alert")));
    fireEvent.click(within(upDialog).getByRole("button", { name: "以重置状态模式重试" }));
    await waitFor(() => assert.ok(within(upDialog).getByPlaceholderText("管理员密码二次验证")));
    fireEvent.change(within(upDialog).getByPlaceholderText("管理员密码二次验证"), { target: { value: "wrong-pw" } });
    fireEvent.click(within(upDialog).getByRole("button", { name: "确认更新" }));
    await waitFor(() => assert.ok(within(upDialog).getByText("管理员密码错误")));
    // Password input and submit button must remain visible after reauth error
    assert.ok(within(upDialog).getByPlaceholderText("管理员密码二次验证"));
    assert.ok(within(upDialog).getByRole("button", { name: "确认更新" }));
    fireEvent.change(within(upDialog).getByPlaceholderText("管理员密码二次验证"), { target: { value: "admin-pw" } });
    fireEvent.click(within(upDialog).getByRole("button", { name: "确认更新" }));
    await waitFor(() => assert.equal(screen.queryByRole("dialog", { name: "更新 自动刷流" }) === null, true));
    assert.equal(changedCalls, 2);
    assert.equal(installed.find((p) => p.id === "cm.boost")?.enabled, true);
  } finally {
    cleanup();
    globalThis.fetch = origFetch;
  }
});

test("PluginUploadModal stages local unsigned .cmplugin multipart upload and supports switching to upgrade", async () => {
  const origFetch = globalThis.fetch;
  const uploadState: {
    captured: { fields: string[]; hasFile: boolean; hasSig: boolean; ifMatch: string | null; idem: string | null } | null;
  } = { captured: null };
  let completedCalls = 0;

  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    const method = (init?.method ?? "GET").toUpperCase();
    const headers = new Headers(init?.headers);
    const body = typeof init?.body === "string" ? JSON.parse(init.body) : null;

    if (url.endsWith("/api/v1/plugin-reauth")) {
      return jsonResp({ reauth_token: `tok-${body.purpose}`, expires_at: new Date(Date.now() + 60_000).toISOString(), purpose: body.purpose });
    }
    if (url.endsWith("/api/v1/plugin-uploads")) {
      const form = init?.body as FormData;
      const fields: string[] = [];
      form.forEach((_v, k) => fields.push(k));
      uploadState.captured = {
        fields,
        hasFile: form.get("file") instanceof Blob,
        hasSig: form.get("signature") instanceof Blob,
        ifMatch: headers.get("If-Match"),
        idem: headers.get("Idempotency-Key"),
      };
      return jsonResp({
        upload_id: form.get("upload_id"),
        hash: "9".repeat(64),
        signature_status: "local",
        signing_key_id: null,
        fingerprint: "e".repeat(64),
        expires_at: new Date(Date.now() + 60_000).toISOString(),
      }, 201);
    }
    if (url.endsWith("/api/v1/plugin-installations/prepare")) {
      return jsonResp({
        operation_id: "op-up-inst-prep",
        state: "succeeded",
        result: {
          preparation_id: "prep-u-1", base_revision: 0,
          plugin_id: "cm.checkin",
          version: "1.2.0",
          package_hash: "9".repeat(64),
          signature_status: "local",
          signing_key_id: null,
          fingerprint: "e".repeat(64),
          consent_token: "consent-u-1",
          expires_at: new Date(Date.now() + 60_000).toISOString(),
          grant_diff: { added: [], kept: [{ capability: "read:sites", scope: "Global", sensitive: false }], removed: [], required: ["read:sites"] },
          impact: { summary: "本地包预检通过", requires_reauth: false, requires_drain: false, resets_state: false },
        },
      }, 202);
    }
    if (url.endsWith("/api/v1/plugins/cm.checkin") && method === "GET") {
      return jsonResp(makeSummary({ id: "cm.checkin", version: "1.0.0", revision: 4 }));
    }
    if (url.endsWith("/api/v1/plugins/cm.checkin/config")) {
      return jsonResp({ plugin_id: "cm.checkin", schema_revision: "s1", revision: 4, config_revision: 1, values: { interval_secs: 86400 }, secrets: {} });
    }
    if (url.endsWith("/api/v1/plugins/cm.checkin/upgrades/prepare")) {
      return jsonResp({
        operation_id: "op-u-up-prep",
        state: "succeeded",
        result: {
          preparation_id: "prep-u-up-1", base_revision: 4,
          plugin_id: "cm.checkin",
          target_version: "1.2.0",
          version: "1.2.0",
          package_hash: "9".repeat(64),
          signature_status: "local",
          signing_key_id: null,
          state_policy: "preserve",
          target_config_digest: "c".repeat(64),
          consent_token: "consent-u-up-1",
          expires_at: new Date(Date.now() + 60_000).toISOString(),
          state_diff: { old_state_schema: 1, new_state_schema: 1, incompatible: false },
          config_diff: { old_schema_revision: "11112222", new_schema_revision: "33334444", existing_valid: true, errors: [] },
          grant_diff: { added: [], kept: [{ capability: "read:sites", scope: "Global", sensitive: false }], removed: [], required: ["read:sites"] },
          impact: { summary: "升级到 v1.2.0", requires_reauth: false, requires_drain: false, resets_state: false },
        },
      }, 202);
    }
    if (url.endsWith("/api/v1/plugins/cm.checkin/upgrade")) {
      return jsonResp({ operation_id: "op-u-up-exec", state: "succeeded" }, 202);
    }
    if (url.endsWith("/api/v1/plugins/cm.checkin/enable")) {
      return jsonResp({ operation_id: "op-u-en", state: "succeeded" }, 202);
    }
    throw new Error(`Unexpected fetch ${method} ${url}`);
  }) as typeof fetch;

  try {
    renderWithProviders(
      <PluginUploadModal
        open={true}
        onClose={() => {}}
        installedPlugins={[makeSummary({ id: "cm.checkin", version: "1.0.0", revision: 4 })]}
        onCompleted={() => { completedCalls += 1; }}
      />,
    );

    const dialog = await screen.findByRole("dialog", { name: "本地上传安装或升级插件" });
    const fileInputs = dialog.querySelectorAll('input[type="file"]');
    assert.equal(fileInputs.length, 1);

    const pkgFile = new File(["PK\x03\x04dummy"], "cm.checkin-1.2.0.cmplugin", { type: "application/zip" });
    fireEvent.change(fileInputs[0], { target: { files: [pkgFile] } });
    fireEvent.change(within(dialog).getByLabelText(/管理员密码二次验证/), { target: { value: "admin-pw" } });
    fireEvent.submit(within(dialog).getByRole("button", { name: "上传并预检" }).closest("form")!);

    await waitFor(() => assert.ok(within(dialog).getByText(/插件 cm.checkin 已存在/)));
    assert.ok(within(dialog).getByText("本地上传"));
    assert.ok(within(dialog).getByText(/密钥指纹：/));
    const captured = uploadState.captured;
    assert.ok(captured);
    assert.equal(captured.ifMatch, '"0"');
    assert.ok(captured.idem);
    assert.equal(captured.hasFile, true);
    assert.equal(captured.hasSig, false);
    assert.ok(captured.fields.includes("upload_id"));
    assert.ok(captured.fields.includes("reauth_token"));

    fireEvent.click(within(dialog).getByRole("button", { name: "转为升级预览" }));
    await waitFor(() => assert.ok(within(dialog).getByText("状态与配置迁移预览")));
    assert.ok(within(dialog).getByText(/状态结构版本：/));
    assert.ok(within(dialog).getByText(/配置结构版本：/));
    fireEvent.click(within(dialog).getByRole("button", { name: "确认升级" }));
    await waitFor(() => assert.equal(completedCalls, 1));
  } finally {
    cleanup();
    globalThis.fetch = origFetch;
  }
});

test("PluginMarketTab clears loading state when all repos are disabled mid-fetch and toasts on 500 upgrade error instead of opening recovery modal", async () => {
  const origFetch = globalThis.fetch;
  let allDisabled = false;
  const slowCatalogState: { resolve: ((res: Response) => void) | null } = { resolve: null };
  const installed: PluginSummaryView[] = [
    makeSummary({ id: "cm.boost", name: "自动刷流", version: "1.0.0", lifecycle: "enabled", enabled: true, revision: 2 }),
  ];

  globalThis.fetch = ((input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    const method = (init?.method ?? "GET").toUpperCase();

    if (url.endsWith("/api/v1/plugin-repositories")) {
      return Promise.resolve(
        jsonResp({
          repositories: [
            {
              id: "official",
              name: "crawler-media Official Plugins",
              index_url: "https://plugins.example.test/index.json",
              enabled: !allDisabled,
              builtin: true,
            },
          ],
        }),
      );
    }
    if (url.endsWith("/api/v1/plugin-repositories/official/catalog")) {
      return new Promise<Response>((resolve, reject) => {
        slowCatalogState.resolve = resolve;
        init?.signal?.addEventListener("abort", () => {
          reject(new DOMException("Aborted", "AbortError"));
        });
      });
    }
    if (url.endsWith("/api/v1/plugins/cm.boost") && method === "GET") {
      return Promise.resolve(jsonResp(installed[0]));
    }
    if (url.endsWith("/api/v1/plugins/cm.boost/config") && method === "GET") {
      return Promise.resolve(
        jsonResp({ plugin_id: "cm.boost", schema_revision: "s1", revision: 2, config_revision: 1, values: {}, secrets: {} }),
      );
    }
    if (url.endsWith("/api/v1/plugins/cm.boost/upgrades/prepare") && method === "POST") {
      return Promise.resolve(
        new Response(
          JSON.stringify({ ok: false, error: { code: "internal.error", message: "市场上游 500 故障" } }),
          { status: 500, headers: { "Content-Type": "application/json" } },
        ),
      );
    }
    return Promise.reject(new Error(`Unexpected fetch ${method} ${url}`));
  }) as typeof fetch;

  try {
    // Part 1: Disable all repos while catalog request is still pending
    const view = renderWithProviders(
      <PluginMarketTab installedPlugins={installed} refreshKey={0} onChanged={() => {}} onOpenSources={() => {}} />,
    );
    await waitFor(() => assert.ok(slowCatalogState.resolve !== null));
    assert.ok(screen.getByText("正在获取插件市场目录…"));

    allDisabled = true;
    view.rerender(
      <MemoryRouter initialEntries={["/settings/plugins"]}>
        <FeedbackProvider>
          <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "mkt-1" }}>
            <PluginMarketTab installedPlugins={installed} refreshKey={1} onChanged={() => {}} onOpenSources={() => {}} />
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>,
    );

    await waitFor(() => assert.ok(screen.getByText("当前没有已启用的插件仓库源。")));
    assert.equal(screen.queryByText("正在获取插件市场目录…"), null);

    // Part 2: Re-enable repo, resolve catalog, and verify 500 error on 1-click upgrade toasts instead of opening UpgradeRecoveryModal
    allDisabled = false;
    slowCatalogState.resolve = null;
    view.rerender(
      <MemoryRouter initialEntries={["/settings/plugins"]}>
        <FeedbackProvider>
          <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "mkt-1" }}>
            <PluginMarketTab installedPlugins={installed} refreshKey={2} onChanged={() => {}} onOpenSources={() => {}} />
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>,
    );
    await waitFor(() => assert.ok(slowCatalogState.resolve !== null));
    const resolveCatalog = slowCatalogState.resolve as ((res: Response) => void) | null;
    assert.ok(resolveCatalog);
    resolveCatalog(
      jsonResp({
        repo_id: "official",
        repo_name: "crawler-media Official Plugins",
        plugins: [
          makeCatalogEntry({
            id: "cm.boost",
            name: "自动刷流",
            version: "1.1.0",
            installed_version: "1.0.0",
            lifecycle: "enabled",
            update_available: true,
          }),
        ],
      }),
    );

    const upgradeBtn = await screen.findByRole("button", { name: "更新到 v1.1.0" });
    fireEvent.click(upgradeBtn);
    await waitFor(() => assert.ok(screen.getByText("市场上游 500 故障")));
    assert.equal(screen.queryByRole("dialog", { name: "更新 自动刷流" }), null);
  } finally {
    cleanup();
    globalThis.fetch = origFetch;
  }
});

test("resolvePluginRepositoryHref derives repository URLs safely and PluginAdvancedSettingsModal renders open-repo links", async () => {
  assert.equal(
    resolvePluginRepositoryHref(
      "https://raw.githubusercontent.com/jianxcao/crawler-media-plugins/main/registry/index.json",
    ),
    "https://github.com/jianxcao/crawler-media-plugins",
  );
  assert.equal(
    resolvePluginRepositoryHref(
      "https://github.com/jianxcao/crawler-media-plugins/raw/main/registry/index.json",
    ),
    "https://github.com/jianxcao/crawler-media-plugins",
  );
  assert.equal(
    resolvePluginRepositoryHref(
      "https://cdn.jsdelivr.net/gh/jianxcao/crawler-media-plugins@main/registry/index.json",
    ),
    "https://github.com/jianxcao/crawler-media-plugins",
  );
  assert.equal(
    resolvePluginRepositoryHref("https://gitlab.com/org/sub/plugins/-/raw/main/index.json"),
    "https://gitlab.com/org/sub/plugins",
  );
  assert.equal(
    resolvePluginRepositoryHref("https://gitee.com/owner/plugins/raw/master/index.json"),
    "https://gitee.com/owner/plugins",
  );
  assert.equal(
    resolvePluginRepositoryHref("https://community.example.test/registry/index.json"),
    "https://community.example.test/registry/index.json",
  );
  assert.equal(resolvePluginRepositoryHref("javascript:alert(1)"), null);

  const origFetch = globalThis.fetch;
  globalThis.fetch = (async (input: string | URL | Request) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    if (url.endsWith("/api/v1/plugin-repositories")) {
      return jsonResp({
        repositories: [
          {
            id: "official",
            name: "crawler-media Official Plugins",
            index_url: "https://raw.githubusercontent.com/jianxcao/crawler-media-plugins/main/registry/index.json",
            enabled: true,
            builtin: true,
          },
          {
            id: "community",
            name: "社区插件源",
            index_url: "https://community.example.test/registry/index.json",
            enabled: true,
            builtin: false,
          },
        ],
      });
    }
    throw new Error(`Unexpected fetch ${url}`);
  }) as typeof fetch;

  try {
    renderWithProviders(
      <PluginAdvancedSettingsModal
        open
        onClose={() => {}}
        onOpenUpload={() => {}}
        onChanged={() => {}}
      />,
    );
    const dialog = await screen.findByRole("dialog", { name: "插件仓库与本地安装" });
    const links = await waitFor(() => {
      const found = within(dialog).getAllByRole("link", { name: /打开仓库/ });
      assert.equal(found.length, 2);
      return found as HTMLAnchorElement[];
    });
    assert.equal(links[0].getAttribute("href"), "https://github.com/jianxcao/crawler-media-plugins");
    assert.equal(links[0].getAttribute("target"), "_blank");
    assert.equal(links[0].getAttribute("rel"), "noopener noreferrer");
    assert.equal(links[1].getAttribute("href"), "https://community.example.test/registry/index.json");
  } finally {
    cleanup();
    globalThis.fetch = origFetch;
  }
});

const upgradeSource = { repo_id: "official", version: "2.0.0" };

function savedConfigServer(t: TestContext) {
  const saved = { plugin_id: "cm.checkin", revision: 15, config_revision: 4, schema_revision: "s1",
    values: { interval_secs: 3600 }, secrets: {} };
  const server = {
    detail: makeSummary({ revision: 15, config_revision: 4 }),
    config: { ...saved } as Record<string, unknown> | null,
    saved,
    readConfig: false,
    prepared: [] as Array<{ match: string | null; policy: string; values: unknown; secrets: unknown; useSchemaDefaults: unknown }>,
  };
  const orig = globalThis.fetch;
  t.after(() => { globalThis.fetch = orig; });
  globalThis.fetch = async (input, init) => {
    const url = String(input);
    if (url.endsWith("/plugins/cm.checkin")) return jsonResp(server.detail);
    if (url.endsWith("/plugins/cm.checkin/config")) {
      server.readConfig = true;
      return server.config ? jsonResp(server.config) : Response.json(
        { ok: false, error: { code: "unavailable", message: "读取配置失败" } }, { status: 503 });
    }
    if (url.endsWith("/plugins/cm.checkin/upgrades/prepare")) {
      const body = JSON.parse(String(init?.body));
      server.prepared.push({ match: new Headers(init?.headers).get("If-Match"), policy: body.state_policy,
        values: body.target_config.values, secrets: body.target_config.secrets, useSchemaDefaults: body.target_config.use_schema_defaults });
      return jsonResp({ operation_id: "prepared", state: "succeeded", result: {
        plugin_id: saved.plugin_id, base_revision: server.detail.revision, version: upgradeSource.version,
        state_policy: body.state_policy,
      } }, 202);
    }
    throw new Error("Unexpected " + url);
  };
  return server;
}

for (const [reason, config, detail] of [
  ["503", null], ["old version", { revision: 10, config_revision: 3, values: { interval_secs: 7200 } }],
  ["other plugin", { plugin_id: "cm.other" }], ["other detail", {}, { id: "cm.other" }],
  ["old config", { config_revision: 3 }], ["old revision", { revision: 14 }],
  ["invalid revision", { revision: 0 }, { revision: 0 }],
  ["invalid config revision", { config_revision: -1 }, { config_revision: -1 }],
  ["missing values", { values: undefined }], ["array values", { values: [] }],
  ["null secrets", { secrets: null }], ["array secrets", { secrets: [] }],
  ["reset also needs config", null],
] as const) {
  test("Round 32 saved config snapshot rejects " + reason, async (t) => {
    const server = savedConfigServer(t);
    server.config = config === null ? null : { ...server.saved, ...config };
    Object.assign(server.detail, detail);
    const policy = reason === "reset also needs config" ? "reset" : "preserve";
    await assert.rejects(prepareUpgradeWithSavedConfig("cm.checkin", upgradeSource, policy, false),
      config === null ? /读取配置失败/ : /刷新.*重新/);
    assert.deepEqual(server.prepared, []);
    assert.deepEqual(server.saved.values, { interval_secs: 3600 });
  });
}

for (const kind of ["current", "empty", "secret", "default", "reset"] as const) {
  test("Round 32 saved config snapshot accepts " + kind, async (t) => {
    const server = savedConfigServer(t);
    const defaults = kind === "default";
    const policy = kind === "reset" ? "reset" : "preserve";
    if (kind === "empty") {
      server.detail.config_revision = 0;
      server.config = { ...server.saved, config_revision: 0, values: {} };
    }
    if (kind === "secret") server.config = {
      ...server.saved, secrets: { api_key: { configured: true }, password: { configured: false } },
    };
    const result = await prepareUpgradeWithSavedConfig("cm.checkin", upgradeSource, policy, defaults);
    assert.equal(result.baseRevision, 15);
    assert.equal(server.readConfig, !defaults);
    assert.deepEqual(server.prepared, [{
      match: '"15"', policy, values: defaults || kind === "empty" ? {} : { interval_secs: 3600 },
      secrets: kind === "secret" ? { api_key: { action: "keep" } } : {},
      useSchemaDefaults: defaults ? true : undefined,
    }]);
  });
}
