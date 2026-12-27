import "./plugin-ui-env";

import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import type { PluginSurfaceProps } from "@crawler-media/plugin-ui-sdk";
import React from "react";
import { MemoryRouter, Route, Routes } from "react-router-dom";

import { AppShell } from "../components/app-shell";
import { FeedbackProvider } from "../components/feedback";
import { PluginDetailView } from "../components/plugins/PluginDetailView";
import { PluginManagerView } from "../components/plugins/PluginManagerView";
import { PluginMarketTab } from "../components/plugins/PluginMarketTab";
import type { SessionView } from "../lib/api/auth";
import type {
  PluginCatalogEntryView,
  PluginSummaryView,
  UiDescriptorView,
} from "../lib/api/plugins";
import { DownloadTasksProvider } from "../lib/download-tasks";
import { JobsProvider } from "../lib/jobs";
import { accessiblePathFor } from "../lib/permissions";
import { clearFederationCache, loadFederatedSurface } from "../lib/plugins/federation-loader";
import { SessionProvider } from "../lib/session";
import { UiPrefsProvider } from "../lib/ui-prefs";

const ADMIN_SESSION: SessionView = {
  id: "user-admin-rem",
  username: "admin",
  nickname: "Admin",
  avatar_url: null,
  role: "admin",
  capabilities: { allow_subscribe: true, allow_search: true, allow_direct_download: true },
};

const MEMBER_SESSION: SessionView = {
  id: "user-member-rem",
  username: "member",
  nickname: "Member",
  avatar_url: null,
  role: "member",
  capabilities: { allow_subscribe: true, allow_search: true, allow_direct_download: false },
};

function jsonResp(data: unknown, status = 200): Response {
  return new Response(JSON.stringify({ ok: true, data }), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

function makeSummary(overrides: Partial<PluginSummaryView> = {}): PluginSummaryView {
  return {
    id: "cm.checkin",
    name: "站点自动签到",
    version: "1.0.0",
    package_hash: "a".repeat(64),
    source: "external",
    revision: 2,
    config_revision: 1,
    generation: 1,
    enabled: true,
    lifecycle: "enabled",
    health: "ok",
    required_grants: ["read:sites"],
    effective_grants: [],
    active_operation_id: null,
    failure_reason: null,
    ...overrides,
  };
}

function makeDetail(overrides: Record<string, unknown> = {}) {
  return {
    ...makeSummary(),
    state_schema: 1,
    credential_bound: false,
    task_count: 0,
    version_count: 1,
    ...overrides,
  };
}

function makeCatalogEntry(overrides: Partial<PluginCatalogEntryView> = {}): PluginCatalogEntryView {
  return {
    id: "cm.checkin",
    name: "站点自动签到",
    version: "2.0.0",
    description: "每日自动签到",
    authors: ["crawler-media"],
    license: "MIT",
    package_url: "https://plugins.example.test/cm.checkin-2.0.0.cmplugin",
    sha256: "b".repeat(64),
    capabilities: ["read:sites"],
    homepage: null,
    installed_version: "1.0.0",
    lifecycle: "enabled",
    update_available: true,
    ...overrides,
  };
}

function makeUiDescriptor(overrides: Partial<UiDescriptorView> = {}): UiDescriptorView {
  return {
    plugin_id: "cm.checkin",
    plugin_name: "站点自动签到",
    version: "1.0.0",
    generation: 1,
    lifecycle: "enabled",
    source: "external",
    package_hash: "a".repeat(64),
    package_sha256: "a".repeat(64),
    bundle_sha256: "c".repeat(64),
    subject_user_id: ADMIN_SESSION.id,
    subject_role: "admin",
    ui_mode: "federation-react",
    ui_assets_present: true,
    remote_name: "remCheckinRemote",
    entry: "ui/assets/remoteEntry.js",
    entry_url: "/api/v1/plugin-ui-assets/cm.checkin/" + "a".repeat(64) + "/ui/assets/remoteEntry.js",
    asset_base_url: "/api/v1/plugin-ui-assets/cm.checkin/" + "a".repeat(64),
    contract: "1.0.0",
    react: "19.3.0",
    react_dom: "19.3.0",
    ui_trusted: true,
    trust: {
      status: "granted",
      revision: 1,
      granted_at: "2026-12-01T00:00:00Z",
      granted_by_user_id: ADMIN_SESSION.id,
      revoked_at: null,
    },
    capabilities: ["read:sites"],
    styles: [],
    surfaces: [
      {
        id: "primary",
        kind: "page",
        expose: "./Primary",
        title: "主视图",
        icon: null,
        location: "/settings/plugins/cm.checkin?tab=page&view=primary",
        mountable: true,
        editable: false,
        required_role: "admin",
      },
      {
        id: "secondary",
        kind: "page",
        expose: "./Secondary",
        title: "次视图",
        icon: null,
        location: "/settings/plugins/cm.checkin?tab=page&view=secondary",
        mountable: true,
        editable: false,
        required_role: "admin",
      },
    ],
    ...overrides,
  };
}

function makeUpgradePrepResult(requiresReauth: boolean) {
  return {
    preparation_id: "prep-up-rem-1", base_revision: 2,
    runtime: "wasm", process_preview: null,
    plugin_id: "cm.checkin",
    target_version: "2.0.0",
    version: "2.0.0",
    package_hash: "b".repeat(64),
    state_policy: "preserve",
    target_config_digest: "d".repeat(64),
    consent_token: "consent-up-rem-1",
    expires_at: new Date(Date.now() + 60_000).toISOString(),
    state_diff: { old_state_schema: 1, new_state_schema: 1, incompatible: false, reset_preview: null },
    config_diff: { old_schema_revision: "s1", new_schema_revision: "s1", existing_valid: true, errors: [] },
    grant_diff: {
      added: [],
      kept: [{ capability: "read:sites", scope: "Global", sensitive: false }],
      removed: [],
      required: ["read:sites"],
    },
    impact: { summary: "升级 cm.checkin 至 v2.0.0", requires_reauth: requiresReauth, requires_drain: true, resets_state: false },
  };
}

function stubMatchMedia() {
  const orig = window.matchMedia;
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
  return () => {
    window.matchMedia = orig;
  };
}

test("P1 #1: Plugin routes, links, active nav highlight, and permission guards use /plugin-apps/:pluginId instead of /plugins/:pluginId", async () => {
  // 1. main.tsx route registration check
  const mainTsx = fs.readFileSync(path.resolve(import.meta.dirname, "../src/main.tsx"), "utf8");
  assert.match(mainTsx, /path="plugin-apps\/:pluginId"/);
  assert.doesNotMatch(mainTsx, /path="plugins\/:pluginId"/);

  // 2. Permission guard checks
  assert.equal(accessiblePathFor(MEMBER_SESSION, "/plugin-apps/cm.checkin"), "/library");
  assert.equal(accessiblePathFor(MEMBER_SESSION, "/plugin-apps"), "/library");
  assert.equal(accessiblePathFor(MEMBER_SESSION, "/plugin-apps/cm.checkin?tab=config"), "/library");
  assert.equal(accessiblePathFor(MEMBER_SESSION, "/plugin-apps/cm.checkin/main"), "/library");
  assert.equal(accessiblePathFor(MEMBER_SESSION, "/settings/plugins"), "/library");
  assert.equal(accessiblePathFor(MEMBER_SESSION, "/settings/plugins/cm.checkin"), "/library");
  assert.equal(accessiblePathFor(ADMIN_SESSION, "/plugin-apps/cm.checkin"), "/plugin-apps/cm.checkin");

  // 3. Sidebar links & AppShell active highlight on /plugin-apps/cm.checkin
  const origFetch = globalThis.fetch;
  const restoreMedia = stubMatchMedia();
  const plugin = makeSummary();
  globalThis.fetch = (async (input: string | URL | Request) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    const pathname = new URL(url, "http://localhost").pathname;
    if (pathname === "/api/v1/plugins") return jsonResp([plugin]);
    if (pathname === "/api/v1/plugin-repositories") {
      return jsonResp({
        repositories: [{ id: "official", name: "Official", index_url: "https://example.test/index.json", enabled: true, builtin: true }],
      });
    }
    if (pathname === "/api/v1/plugin-repositories/official/catalog") {
      return jsonResp({
        repo_id: "official",
        repo_name: "Official",
        plugins: [makeCatalogEntry({ update_available: false, version: "1.0.0" })],
      });
    }
    return new Response(
      JSON.stringify({ ok: false, error: { code: "not_found", message: "not found" } }),
      { status: 404, headers: { "Content-Type": "application/json" } },
    );
  }) as typeof fetch;

  try {
    render(
      <MemoryRouter initialEntries={["/plugin-apps/cm.checkin"]}>
        <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "p1-1" }}>
          <JobsProvider>
            <DownloadTasksProvider>
              <AppShell>
                <div>PLUGIN_APP_BODY</div>
              </AppShell>
            </DownloadTasksProvider>
          </JobsProvider>
        </SessionProvider>
      </MemoryRouter>,
    );
    const pluginLink = await screen.findByRole("link", { name: /站点自动签到/ });
    assert.equal(pluginLink.getAttribute("href"), "/plugin-apps/cm.checkin");
    assert.equal(pluginLink.getAttribute("data-active"), "true");
    assert.ok(screen.getByText("PLUGIN_APP_BODY"));
    cleanup();

    // 4. PluginManagerView links
    render(
      <MemoryRouter initialEntries={["/settings/plugins"]}>
        <FeedbackProvider>
          <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "p1-2" }}>
            <PluginManagerView />
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>,
    );
    const titleLink = await screen.findByRole("link", { name: "站点自动签到" });
    assert.equal(titleLink.getAttribute("href"), "/plugin-apps/cm.checkin");
    assert.equal(screen.getByRole("link", { name: "打开" }).getAttribute("href"), "/plugin-apps/cm.checkin");
    assert.equal(screen.getByRole("link", { name: "配置" }).getAttribute("href"), "/plugin-apps/cm.checkin?tab=config");
    cleanup();

    // 5. PluginMarketTab "打开" link
    render(
      <MemoryRouter initialEntries={["/settings/plugins?tab=market"]}>
        <FeedbackProvider>
          <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "p1-3" }}>
            <PluginMarketTab installedPlugins={[plugin]} onChanged={() => {}} onOpenSources={() => {}} />
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>,
    );
    const marketOpenLink = await screen.findByRole("link", { name: "打开" });
    assert.equal(marketOpenLink.getAttribute("href"), "/plugin-apps/cm.checkin");
  } finally {
    cleanup();
    restoreMedia();
    globalThis.fetch = origFetch;
  }
});

test("P2 #11a: PluginManagerView and PluginDetailView open password confirmation modal when one-click upgrade requires_reauth", async () => {
  const origFetch = globalThis.fetch;
  const upgradePayloads: Array<{ reauth_token?: string | null }> = [];
  let reauthCalls = 0;

  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    const pathname = new URL(url, "http://localhost").pathname;
    const method = (init?.method ?? "GET").toUpperCase();
    const body = typeof init?.body === "string" ? JSON.parse(init.body) : null;

    if (pathname === "/api/v1/plugins" && method === "GET") return jsonResp([makeSummary()]);
    if (pathname === "/api/v1/plugins/cm.checkin" && method === "GET") return jsonResp(makeDetail());
    if (pathname === "/api/v1/plugins/cm.checkin/config" && method === "GET") {
      return jsonResp({ plugin_id: "cm.checkin", schema_revision: "s1", revision: 2, config_revision: 1, tasks: [], values: {} });
    }
    if (pathname === "/api/v1/plugins/cm.checkin/ui" && method === "GET") {
      return new Response(JSON.stringify({ ok: false, error: { code: "plugin.no_ui", message: "none" } }), {
        status: 404,
        headers: { "Content-Type": "application/json" },
      });
    }
    if (pathname === "/api/v1/plugins/cm.checkin/config-schema" && method === "GET") {
      return jsonResp({ plugin_id: "cm.checkin", schema_revision: "s1", schema: { type: "object", properties: {} } });
    }
    if (pathname === "/api/v1/plugin-repositories" && method === "GET") {
      return jsonResp({
        repositories: [{ id: "official", name: "Official", index_url: "https://example.test/index.json", enabled: true, builtin: true }],
      });
    }
    if (pathname === "/api/v1/plugin-repositories/official/catalog" && method === "GET") {
      return jsonResp({ repo_id: "official", repo_name: "Official", plugins: [makeCatalogEntry()] });
    }
    if (pathname === "/api/v1/plugins/cm.checkin/upgrades/prepare" && method === "POST") {
      return jsonResp({ operation_id: "op-prep-1", state: "succeeded", result: makeUpgradePrepResult(true) }, 202);
    }
    if (pathname === "/api/v1/plugin-reauth" && method === "POST") {
      reauthCalls += 1;
      if (body.password === "bad-pw") {
        return new Response(
          JSON.stringify({ ok: false, error: { code: "auth.invalid", message: "管理员密码错误" } }),
          { status: 401, headers: { "Content-Type": "application/json" } },
        );
      }
      return jsonResp({ reauth_token: "reauth-ok-1", expires_at: "2026-12-31T00:00:00Z", purpose: body.purpose });
    }
    if (pathname === "/api/v1/plugins/cm.checkin/upgrade" && method === "POST") {
      upgradePayloads.push(body);
      return jsonResp({ operation_id: "op-up-1", state: "succeeded" }, 202);
    }
    if (pathname === "/api/v1/plugins/cm.checkin/enable" && method === "POST") {
      return jsonResp({ operation_id: "op-en-1", state: "succeeded" }, 202);
    }
    return jsonResp([]);
  }) as typeof fetch;

  try {
    // 1. PluginManagerView
    render(
      <MemoryRouter initialEntries={["/settings/plugins"]}>
        <FeedbackProvider>
          <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "reauth-1" }}>
            <PluginManagerView />
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>,
    );
    const updateBtn = await screen.findByRole("button", { name: "更新" });
    fireEvent.click(updateBtn);

    const mgrDialog = await screen.findByRole("dialog", { name: "更新 站点自动签到" });
    assert.equal(upgradePayloads.length, 0, "must NOT execute upgrade before password confirmation");

    const pwInput = within(mgrDialog).getByPlaceholderText("管理员密码二次验证");
    fireEvent.change(pwInput, { target: { value: "bad-pw" } });
    fireEvent.click(within(mgrDialog).getByRole("button", { name: "确认更新" }));
    await waitFor(() => assert.ok(within(mgrDialog).getByText("管理员密码错误")));
    assert.equal(upgradePayloads.length, 0);

    fireEvent.change(pwInput, { target: { value: "good-pw" } });
    fireEvent.click(within(mgrDialog).getByRole("button", { name: "确认更新" }));
    await waitFor(() => assert.ok(screen.queryByRole("dialog", { name: "更新 站点自动签到" }) === null));
    assert.equal(upgradePayloads.length, 1);
    assert.equal(upgradePayloads[0].reauth_token, "reauth-ok-1");
    cleanup();

    // 2. PluginDetailView
    upgradePayloads.length = 0;
    reauthCalls = 0;
    render(
      <MemoryRouter initialEntries={["/plugin-apps/cm.checkin"]}>
        <FeedbackProvider>
          <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "reauth-2" }}>
            <UiPrefsProvider>
              <PluginDetailView pluginId="cm.checkin" />
            </UiPrefsProvider>
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>,
    );
    const detailUpgradeBtn = await screen.findByRole("button", { name: "更新到 v2.0.0" });
    fireEvent.click(detailUpgradeBtn);

    const detDialog = await screen.findByRole("dialog", { name: "更新 站点自动签到" });
    assert.equal(upgradePayloads.length, 0);
    fireEvent.change(within(detDialog).getByPlaceholderText("管理员密码二次验证"), { target: { value: "good-pw" } });
    fireEvent.click(within(detDialog).getByRole("button", { name: "确认更新" }));
    await waitFor(() => assert.ok(screen.queryByRole("dialog", { name: "更新 站点自动签到" }) === null));
    assert.equal(reauthCalls, 1);
    assert.equal(upgradePayloads.length, 1);
    assert.equal(upgradePayloads[0].reauth_token, "reauth-ok-1");
  } finally {
    cleanup();
    globalThis.fetch = origFetch;
  }
});

test("P2 #11b & P3: PluginDetailView supports ?view=:surfaceId, registerAction/registerTabs, 401 relogin links, disable confirm, and uninstall private-data checkbox", async () => {
  clearFederationCache();
  const origFetch = globalThis.fetch;
  const desc = makeUiDescriptor();
  let actionClicks = 0;
  let tabClicks = 0;

  const SecondarySurface: React.FC<PluginSurfaceProps> = ({ host, surfaceId }) => {
    React.useEffect(() => {
      const d1 = host.shell.registerAction({
        id: "sync",
        label: "插件动作",
        onSelect: () => {
          actionClicks += 1;
        },
      });
      const d2 = host.shell.registerTabs([
        {
          id: "sub-a",
          label: "插件子页签",
          onSelect: () => {
            tabClicks += 1;
          },
        },
      ]);
      return () => {
        d1();
        d2();
      };
    }, [host]);
    return <div>SURFACE_RENDERED:{surfaceId}</div>;
  };

  await loadFederatedSurface(desc, "./Secondary", {
    importRemote: async () => ({
      init: async () => {},
      get: async (expose: string) => () => ({
        default: expose === "./Secondary" ? SecondarySurface : () => <div>SURFACE_RENDERED:primary</div>,
      }),
    }),
  });

  let uiMode: "ok" | "401" = "ok";
  let disableCalls = 0;
  const uninstallPayloads: Array<{ remove_private_data?: boolean }> = [];

  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    const pathname = new URL(url, "http://localhost").pathname;
    const method = (init?.method ?? "GET").toUpperCase();
    const body = typeof init?.body === "string" ? JSON.parse(init.body) : null;

    if (pathname === "/api/v1/plugins/cm.checkin" && method === "GET") return jsonResp(makeDetail());
    if (pathname === "/api/v1/plugins/cm.checkin/ui" && method === "GET") {
      if (uiMode === "401") {
        return new Response(JSON.stringify({ ok: false, error: { code: "auth.required", message: "expired" } }), {
          status: 401,
          headers: { "Content-Type": "application/json" },
        });
      }
      return jsonResp(desc);
    }
    if (pathname === "/api/v1/plugin-ui-contract" && method === "GET") {
      return jsonResp({
        contract: "1.0.0",
        react: "19.3.0",
        react_dom: "19.3.0",
        icons: [],
        sdk_methods: [],
      });
    }
    if (pathname === "/api/v1/plugin-repositories") return jsonResp({ repositories: [] });
    if (pathname === "/api/v1/plugins/cm.checkin/disable" && method === "POST") {
      disableCalls += 1;
      return jsonResp({ operation_id: "op-dis", state: "succeeded" }, 202);
    }
    if (pathname === "/api/v1/plugins/cm.checkin/uninstall" && method === "POST") {
      uninstallPayloads.push(body);
      return jsonResp({ operation_id: "op-un", state: "succeeded" }, 202);
    }
    return jsonResp([]);
  }) as typeof fetch;

  try {
    // 1. ?tab=page&view=secondary selects secondary surface & renders shell actions/tabs
    render(
      <MemoryRouter initialEntries={["/plugin-apps/cm.checkin?tab=page&view=secondary"]}>
        <FeedbackProvider>
          <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "det-1" }}>
            <UiPrefsProvider>
              <Routes>
                <Route path="/plugin-apps/:pluginId" element={<PluginDetailView pluginId="cm.checkin" />} />
                <Route path="/settings/plugins" element={<div>PLUGINS_LIST</div>} />
              </Routes>
            </UiPrefsProvider>
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>,
    );

    await screen.findByText("SURFACE_RENDERED:secondary");
    fireEvent.click(await screen.findByRole("button", { name: "插件动作" }));
    assert.equal(actionClicks, 1);
    fireEvent.click(screen.getByRole("tab", { name: "插件子页签" }));
    assert.equal(tabClicks, 1);

    // 2. Disable asks for confirmation; cancel avoids API call, confirm calls /disable
    fireEvent.click(screen.getByRole("button", { name: "停用" }));
    const disableDialog = await screen.findByRole("dialog");
    assert.ok(within(disableDialog).getByText(/停用插件「站点自动签到」/));
    fireEvent.click(within(disableDialog).getByRole("button", { name: "取消" }));
    await waitFor(() => assert.ok(screen.queryByRole("dialog") === null));
    assert.equal(disableCalls, 0);

    fireEvent.click(screen.getByRole("button", { name: "停用" }));
    const disableDialog2 = await screen.findByRole("dialog");
    fireEvent.click(within(disableDialog2).getByRole("button", { name: "停用" }));
    await waitFor(() => assert.equal(disableCalls, 1));

    // 3. Uninstall modal includes "同时删除插件私有数据" checkbox wired to remove_private_data
    fireEvent.click(screen.getByRole("button", { name: "卸载" }));
    let uninstallDialog = await screen.findByRole("dialog");
    assert.match(uninstallDialog.textContent ?? "", /定时任务和配置将被删除/);
    fireEvent.click(within(uninstallDialog).getByRole("button", { name: "取消" }));
    await waitFor(() => assert.equal(screen.queryByRole("dialog"), null));
    assert.equal(uninstallPayloads.length, 0);

    fireEvent.click(screen.getByRole("button", { name: "卸载" }));
    uninstallDialog = await screen.findByRole("dialog");
    const checkbox = within(uninstallDialog).getByRole("checkbox");
    assert.match(uninstallDialog.textContent ?? "", /定时任务和配置将被删除/);
    assert.equal((checkbox as HTMLInputElement).checked, false);
    assert.ok(within(uninstallDialog).getByText("同时删除插件私有数据"));
    fireEvent.click(checkbox);
    fireEvent.click(within(uninstallDialog).getByRole("button", { name: "卸载" }));
    await waitFor(() => assert.equal(uninstallPayloads.length, 1));
    assert.equal(uninstallPayloads[0].remove_private_data, true);
    cleanup();

    // 4. 401 relogin link in PluginMainPanel & PluginOverviewSection uses current pathname + search
    uiMode = "401";
    render(
      <MemoryRouter initialEntries={["/plugin-apps/cm.checkin?tab=main&view=secondary"]}>
        <FeedbackProvider>
          <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "det-2" }}>
            <UiPrefsProvider>
              <PluginDetailView pluginId="cm.checkin" />
            </UiPrefsProvider>
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>,
    );
    const mainRelogin = await screen.findByRole("link", { name: "重新登录" });
    assert.equal(
      mainRelogin.getAttribute("href"),
      `/login?next=${encodeURIComponent("/plugin-apps/cm.checkin?tab=main&view=secondary")}`,
    );

    // Open "高级" -> "状态与信任" overview section also uses current pathname + search
    fireEvent.click(screen.getByRole("button", { name: "高级" }));
    const advDialog = await screen.findByRole("dialog", { name: "站点自动签到 高级管理" });
    const overviewRelogin = within(advDialog).getByRole("link", { name: "重新登录" });
    assert.equal(
      overviewRelogin.getAttribute("href"),
      `/login?next=${encodeURIComponent("/plugin-apps/cm.checkin?tab=main&view=secondary")}`,
    );
  } finally {
    clearFederationCache();
    cleanup();
    globalThis.fetch = origFetch;
  }
});

test("P3: PluginManagerView avoids duplicate catalog fetch when starting on ?tab=market and aborts listMarketUpdates on unmount", async () => {
  const origFetch = globalThis.fetch;
  let catalogFetchCount = 0;
  const capturedSignals: AbortSignal[] = [];

  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    const pathname = new URL(url, "http://localhost").pathname;

    if (pathname === "/api/v1/plugins") return jsonResp([makeSummary()]);
    if (pathname === "/api/v1/plugin-repositories") {
      if (init?.signal) capturedSignals.push(init.signal);
      return jsonResp({
        repositories: [{ id: "official", name: "Official", index_url: "https://example.test/index.json", enabled: true, builtin: true }],
      });
    }
    if (pathname === "/api/v1/plugin-repositories/official/catalog") {
      catalogFetchCount += 1;
      if (init?.signal) capturedSignals.push(init.signal);
      return jsonResp({ repo_id: "official", repo_name: "Official", plugins: [makeCatalogEntry()] });
    }
    return jsonResp({});
  }) as typeof fetch;

  try {
    // 1. Starting directly on ?tab=market should fetch catalog ONCE (from PluginMarketTab), not twice
    render(
      <MemoryRouter initialEntries={["/settings/plugins?tab=market"]}>
        <FeedbackProvider>
          <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "dup-1" }}>
            <PluginManagerView />
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>,
    );
    await screen.findByText("站点自动签到");
    await new Promise((r) => setTimeout(r, 30));
    assert.equal(catalogFetchCount, 1, `Expected 1 catalog fetch on ?tab=market, got ${catalogFetchCount}`);
    cleanup();

    // 2. Starting on installed tab passes AbortSignal to listMarketUpdates and aborts on unmount
    let pendingAbortSignal: AbortSignal | undefined;
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      const pathname = new URL(url, "http://localhost").pathname;
      if (pathname === "/api/v1/plugins") return jsonResp([makeSummary()]);
      if (pathname === "/api/v1/plugin-repositories") {
        pendingAbortSignal = init?.signal ?? undefined;
        return new Promise<Response>((_resolve, reject) => {
          init?.signal?.addEventListener(
            "abort",
            () => reject(new DOMException("Aborted", "AbortError")),
            { once: true },
          );
        });
      }
      return jsonResp({});
    }) as typeof fetch;

    const { unmount } = render(
      <MemoryRouter initialEntries={["/settings/plugins"]}>
        <FeedbackProvider>
          <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "dup-2" }}>
            <PluginManagerView />
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>,
    );
    await waitFor(() => assert.ok(pendingAbortSignal, "listMarketUpdates must receive an AbortSignal"));
    assert.equal(pendingAbortSignal?.aborted, false);
    unmount();
    assert.equal(pendingAbortSignal?.aborted, true, "listMarketUpdates AbortSignal must abort on unmount");
  } finally {
    cleanup();
    globalThis.fetch = origFetch;
  }
});
