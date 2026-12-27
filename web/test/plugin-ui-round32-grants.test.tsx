import "./plugin-ui-env";

import assert from "node:assert/strict";
import test, { type TestContext } from "node:test";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import React from "react";
import { MemoryRouter } from "react-router-dom";

import { FeedbackProvider } from "../components/feedback";
import { PluginDetailView } from "../components/plugins/PluginDetailView";
import { grantKey } from "../components/plugins/plugin-grants";
import { PluginGrantReview } from "../components/plugins/PluginGrantReview";
import { PluginManagerView } from "../components/plugins/PluginManagerView";
import { PluginMarketTab } from "../components/plugins/PluginMarketTab";
import { PluginUploadModal, runPreparedInstallOrUpgrade } from "../components/plugins/PluginUploadModal";
import type {
  ExecuteInstallRequest, ExecuteUpgradeRequest, GrantDiffView, InstallationPreparationView,
  PluginGrantSpec, UpgradePreparationView,
} from "../lib/api/plugins";
import { SessionProvider } from "../lib/session";
import {
  clearFederationCache, evictPluginFederationCache, loadFederatedSurface, setDocumentReloadHandlerForTest,
} from "../lib/plugins/federation-loader";
import { makeDescriptor } from "./plugin-ui-sdk-host-fixture";
import { jsonResp, liveServer, task } from "./plugin-ui-live-server";
import { ADMIN_SESSION, makeSummary, makeCatalogEntry, renderWithProviders } from "./plugin-ui-market-fixtures";

function installationPrep(): InstallationPreparationView {
  return {
    preparation_id: "prep-1", plugin_id: "cm.checkin", version: "2.0.0", package_hash: "b".repeat(64),
    base_revision: 0,
    runtime: "wasm", process_preview: null,
    required_capabilities: [], grant_diff: { required: [], added: [], kept: [], removed: [] },
    config_schema: {}, config_schema_revision: "s1", state_schema: 1,
    impact: { summary: "安装", requires_reauth: false, requires_drain: false, resets_state: false },
    consent_token: "consent-1", expires_at: new Date(Date.now() + 60_000).toISOString(),
  };
}

test("Round 32 partial task enable after explicit startup preserves the installation and reports the failed ID", async (t) => {
  const orig = globalThis.fetch;
  t.after(() => { globalThis.fetch = orig; });
  const prep = installationPrep();
  const detail = { ...makeSummary({ package_hash: prep.package_hash, version: prep.version }), task_count: 1 };
  let installed = false;
  globalThis.fetch = async (input) => {
    const url = String(input);
    if (url.endsWith("/plugin-installations")) {
      installed = true;
      return jsonResp({ operation_id: "install", state: "succeeded", result: {
        plugin_id: detail.id, package_hash: detail.package_hash, version: detail.version, lifecycle: detail.lifecycle,
      } }, 202);
    }
    if (url.endsWith("/plugins/cm.checkin")) return jsonResp(detail);
    if (url.endsWith("/enable")) {
      Object.assign(detail, { enabled: true, lifecycle: "enabled", generation: 1, revision: 3 });
      return jsonResp({ operation_id: "enable", state: "succeeded" }, 202);
    }
    if (url.includes("/tasks?")) return jsonResp([{
      plugin_id: detail.id, id: "check-in", binding_id: "binding-1", enabled: false,
      schedule: { interval_secs: 3600 }, config: {}, definition_revision: 1, projection_pending: false,
    }]);
    if (url.endsWith("/tasks/check-in/update")) return Response.json({ ok: false }, { status: 503 });
    throw new Error("Unexpected " + url);
  };
  const result = await runPreparedInstallOrUpgrade({
    installPrep: prep, upgradePrep: null, upgradeBaseRev: null,
    selectedGrantKeys: new Set(), reauthPassword: "", autoEnable: true,
  });
  assert.equal(installed, true);
  assert.equal(detail.enabled, true);
  assert.match(result.enableWarning ?? "", /插件已启用，任务未全部启动.*check-in/);
});

function upgradePreparation(overrides: Partial<UpgradePreparationView> = {}): UpgradePreparationView {
  return {
    ...installationPrep(), base_revision: 15, state_policy: "preserve", target_config_digest: "d".repeat(64),
    config_diff: { old_schema_revision: "s1", new_schema_revision: "s2",
      target_config_digest: "d".repeat(64), existing_valid: true, validation_errors: [] },
    state_diff: { old_state_schema: 1, new_state_schema: 1, schema_changed: false,
      preserve_allowed: true, reset_preview: null },
    impact: { summary: "升级", requires_reauth: false, requires_drain: false, resets_state: false },
    ...overrides,
  };
}

const siteA: PluginGrantSpec = { capability: "read:sites", scope: { Site: "abcd1234-56ab-4789-beef-123456789abc" }, sensitive: false };
const siteB: PluginGrantSpec = { capability: "read:sites", scope: { Site: "bbbb1234-56ab-4789-beef-123456789abc" }, sensitive: false };
const aliases: PluginGrantSpec[] = ["SITE:ABCD1234-56AB-4789-BEEF-123456789ABC", "abcd123456ab4789beef123456789abc",
  "{abcd1234-56ab-4789-beef-123456789abc}", "urn:uuid:abcd1234-56ab-4789-beef-123456789abc",
].map((id) => ({ ...siteA, scope: { Object: { kind: "site", id } } }));

function grantTarget(kind: string, id: string): PluginGrantSpec {
  return { capability: "read:" + kind, scope: { Object: { kind, id } }, sensitive: false };
}

function captureUpgrade(t: TestContext) {
  const orig = globalThis.fetch;
  t.after(() => { globalThis.fetch = orig; });
  const submitted: ExecuteUpgradeRequest[] = [];
  globalThis.fetch = async (input, init) => {
    if (!String(input).endsWith("/plugins/cm.checkin/upgrade")) throw new Error("Unexpected " + input);
    const headers = new Headers(init?.headers);
    assert.equal(headers.get("If-Match"), '"15"');
    assert.ok(headers.get("Idempotency-Key"));
    submitted.push(JSON.parse(String(init?.body)));
    return jsonResp({ operation_id: "switched", state: "succeeded" }, 202);
  };
  const execute = (diff: GrantDiffView, selected: PluginGrantSpec[]) => runPreparedInstallOrUpgrade({
    installPrep: null, upgradePrep: upgradePreparation({ grant_diff: diff }), upgradeBaseRev: 15,
    selectedGrantKeys: new Set(selected.map(grantKey)), reauthPassword: "", autoEnable: false,
  });
  return { submitted, execute };
}

for (const [label, a, b] of [
  ["sites", siteA, siteB],
  ["downloaders", grantTarget("downloader", "DL-A"), grantTarget("downloader", "DL-B")],
  ["custom IDs differing only by case", grantTarget("channel", "ABC"), grantTarget("channel", "abc")],
] as const) {
  test("Round 32 retains exact scopes for " + label, async (t) => {
    const { submitted, execute } = captureUpgrade(t);
    const removed: PluginGrantSpec = { capability: "legacy", scope: "Global", sensitive: false };
    const diff = { required: [a.capability], kept: [a, b], added: [], removed: [removed] };
    await execute(diff, [a, b, removed]);
    await execute(diff, [b]);
    assert.deepEqual(submitted[0].grants, [a, b]);
    assert.ok(submitted[0].grants.every((grant) => grant.scope !== "Global"));
    assert.deepEqual(submitted[1].grants, [b]);
  });
}

test("Round 32 retains exact scopes once for equivalent representations", async (t) => {
  const { submitted, execute } = captureUpgrade(t);
  const dl = grantTarget("downloader", "DL-A");
  const alias = grantTarget("downloader", " DOWNLOADER:dl-a ");
  const diff = { required: [siteA.capability, dl.capability], kept: [siteA, siteB, ...aliases, dl, alias],
    added: [], removed: [] };
  await execute(diff, [aliases[0], alias, siteB]);
  assert.deepEqual(submitted[0].grants, [siteA, siteB, dl]);
});

for (const [label, kept, selected] of [
  ["absent candidates", [], [siteA]],
  ["all required scopes unchecked", [siteA, siteB], []],
  ["contradictory sensitivity", [siteA, { ...aliases[0], sensitive: true }], [siteA]],
] as const) {
  test("Round 32 retains exact scopes: rejects " + label, async (t) => {
    const { submitted, execute } = captureUpgrade(t);
    await assert.rejects(execute({ required: ["read:sites"], kept: [...kept], added: [], removed: [] },
      [...selected]), /预检|选择/);
    assert.deepEqual(submitted, []);
  });
}

for (const outcome of ["same", "package changed", "revision changed", "generation changed"] as const) {
  test("Round 32 partial task enable binds upgrade restart to its switch receipt: " + outcome, async (t) => {
    const orig = globalThis.fetch;
    t.after(() => { globalThis.fetch = orig; });
    const prep = upgradePreparation({
      impact: { requires_reauth: false, requires_drain: true, resets_state: false, summary: "升级" },
    });
    const detail = { ...makeSummary({ package_hash: prep.package_hash, version: prep.version, lifecycle: "disabled",
      revision: 18, generation: 3 }), task_count: 0 };
    const receipt = { plugin_id: detail.id, package_hash: detail.package_hash, version: detail.version,
      revision: detail.revision, generation: detail.generation };
    if (outcome === "package changed") detail.package_hash = "c".repeat(64);
    if (outcome === "revision changed") detail.revision++;
    if (outcome === "generation changed") detail.generation++;
    let switched = false;
    globalThis.fetch = async (input, init) => {
      const url = String(input);
      if (url.endsWith("/upgrade")) {
        assert.deepEqual(JSON.parse(String(init?.body)).expected_tasks, []);
        switched = true;
        return jsonResp({ operation_id: "switch", state: "succeeded", result: receipt }, 202);
      }
      if (url.endsWith("/plugins/cm.checkin") && !switched) return jsonResp({
        ...makeSummary({ enabled: true, lifecycle: "enabled", revision: 15, generation: 1 }), task_count: 0,
      });
      if (url.endsWith("/plugins/cm.checkin")) return jsonResp(detail);
      if (url.endsWith("/enable")) {
        if (new Headers(init?.headers).get("If-Match") !== '"' + detail.revision + '"') return jsonResp({}, 409);
        Object.assign(detail, { enabled: true, lifecycle: "enabled", generation: detail.generation + 1,
          revision: detail.revision + 2 });
        return jsonResp({ operation_id: "enable", state: "succeeded" }, 202);
      }
      if (url.includes("/tasks?")) return jsonResp([]);
      throw new Error("Unexpected " + url);
    };
    const result = await runPreparedInstallOrUpgrade({
      installPrep: null, upgradePrep: prep, upgradeBaseRev: 15, selectedGrantKeys: new Set(),
      reauthPassword: "", autoEnable: true,
    });
    assert.equal(result.upgraded, true);
    assert.equal(detail.enabled, outcome === "same");
    if (outcome === "same") assert.equal(result.enableWarning, null);
    else assert.match(result.enableWarning ?? "", /版本.*变更/);
  });
}

const deleteFiles: PluginGrantSpec = { capability: "command:downloader.delete-files", scope: "Global", sensitive: true };

function consentServer(t: TestContext, updating = true) {
  const orig = globalThis.fetch;
  t.after(() => { cleanup(); globalThis.fetch = orig; });
  const installed = makeSummary({ revision: 15, config_revision: 4, lifecycle: "disabled" });
  const entry = makeCatalogEntry({ version: "2.0.0", sha256: "b".repeat(64), installed_version: updating ? "1.0.0" : null,
    update_available: updating, capabilities: [siteA.capability, deleteFiles.capability] });
  const server = {
    installed, entry, installedNow: updating, body: null as ExecuteUpgradeRequest | ExecuteInstallRequest | null,
    failOnce: false, resetNeeded: false, serial: 0, mismatchHash: false, expired: false,
    tasks: [] as ReturnType<typeof task>[], beforeSwitch: () => {},
  };
  const op = (result: unknown) => jsonResp({ operation_id: "op", state: "succeeded", result }, 202);
  globalThis.fetch = async (input, init) => {
    const path = new URL(String(input), "http://localhost").pathname.replace("/api/v1/", "");
    const payload = typeof init?.body === "string" ? JSON.parse(init.body) : {};
    if (path === "plugin-repositories") return jsonResp({
      repositories: [{ id: "official", name: "Official", enabled: true, builtin: true }],
    });
    if (path === "plugin-repositories/official/catalog") return jsonResp({
      repo_id: "official", repo_name: "Official", plugins: [entry],
    });
    if (path === "plugins") return jsonResp(server.installedNow ? [installed] : []);
    if (path === "plugins/cm.checkin") return jsonResp({ ...installed, task_count: server.tasks.length });
    if (path === "plugins/cm.checkin/config") return jsonResp({
      plugin_id: installed.id, revision: installed.revision, config_revision: installed.config_revision,
      values: { interval_secs: 3600 }, tasks: [], schema_revision: "s1",
    });
    if (path === "plugin-reauth") return jsonResp({ reauth_token: "token-" + payload.purpose });
    if (path === "plugin-uploads") return jsonResp({
      upload_id: "upload-1", hash: entry.sha256, expires_at: new Date(Date.now() + 60_000).toISOString(),
    }, 201);
    if (path === "plugin-installations/prepare" || path === "plugins/cm.checkin/upgrades/prepare") {
      const upgrade = path.startsWith("plugins/");
      const reset = payload.state_policy === "reset";
      if (upgrade && server.resetNeeded && !reset) return Response.json(
        { ok: false, error: { code: "plugin.state_schema_incompatible", message: "需要重置私有状态" } }, { status: 409 });
      const kept = upgrade ? [siteA, siteB] : [];
      const added = upgrade ? [deleteFiles] : [siteA, deleteFiles];
      const grant_diff = { required: entry.capabilities, kept, added, removed: [] };
      const prep = upgrade ? upgradePreparation({
        state_policy: payload.state_policy, grant_diff, base_revision: installed.revision,
        state_diff: {
          old_state_schema: 1, new_state_schema: reset ? 2 : 1, schema_changed: reset,
          preserve_allowed: !reset,
          reset_preview: reset ? {
            kv_entries: 1, blob_entries: 0, kv_bytes: 16, blob_bytes: 0,
            state_revision: 1, removes_private_data: false,
          } : null,
        },
        impact: { summary: "升级", requires_reauth: reset, requires_drain: installed.enabled, resets_state: reset },
      }) : { ...installationPrep(), grant_diff, required_capabilities: entry.capabilities };
      server.serial++;
      return op({ ...prep, package_hash: server.mismatchHash ? "c".repeat(64) : entry.sha256,
        expires_at: server.expired ? "2000-01-01T00:00:00Z" : prep.expires_at, preparation_id: "prep-" + server.serial,
        consent_token: "token-" + server.serial });
    }
    if (path === "plugins/cm.checkin/upgrade" || path === "plugin-installations") {
      if (server.failOnce) {
        server.failOnce = false;
        return Response.json({ ok: false, error: { code: "plugin.revision_conflict", message: "版本已变更" } }, { status: 409 });
      }
      if (path === "plugins/cm.checkin/upgrade") {
        server.beforeSwitch();
        const expected = payload.expected_tasks as Array<{ task_id: string; binding_id: string; definition_revision: number }> | undefined;
        if (expected && (expected.length !== server.tasks.length || !server.tasks.every((item) => expected.some((seen) =>
          seen.task_id === item.id && seen.binding_id === item.binding_id && seen.definition_revision === item.definition_revision)))) {
          return Response.json({ ok: false, error: { code: "plugin.revision_conflict", message: "任务状态已变更" } }, { status: 409 });
        }
      }
      server.body = payload;
      server.installedNow = true;
      Object.assign(installed, { version: entry.version, package_hash: entry.sha256,
        enabled: false, lifecycle: "disabled", revision: 18, generation: 4 });
      Object.assign(entry, { installed_version: installed.version, update_available: false });
      for (const task of server.tasks) { task.enabled = false; task.definition_revision += 2; }
      const receipt = { plugin_id: installed.id, package_hash: installed.package_hash, version: installed.version,
        revision: installed.revision, generation: installed.generation };
      return op(receipt);
    }
    if (path === "plugins/cm.checkin/enable") {
      Object.assign(installed, { enabled: true, lifecycle: "enabled", generation: 5, revision: 20 });
      return op(null);
    }
    if (path === "plugins/cm.checkin/tasks") return jsonResp(server.tasks);
    if (path === "plugins/cm.checkin/tasks/running/update") {
      const binding = server.tasks[0];
      if (payload.restore_precondition?.binding_id !== binding.binding_id ||
          payload.restore_precondition?.generation !== installed.generation ||
          new Headers(init?.headers).get("If-Match") !== '"' + binding.definition_revision + '"') {
        return jsonResp({}, 409);
      }
      Object.assign(binding, { enabled: true, definition_revision: binding.definition_revision + 1 });
      return op(null);
    }
    throw new Error("Unexpected " + path);
  };
  return server;
}

function consentBox(dialog: HTMLElement, name: RegExp): HTMLInputElement {
  return within(dialog).getByRole("checkbox", { name }) as HTMLInputElement;
}

for (const source of ["market", "local"] as const) {
  test("Round 32 explicit consent: " + source + " install defaults to no new grants, startup or UI trust", async (t) => {
    const server = consentServer(t, false);
    if (source === "market") {
      renderWithProviders(<PluginMarketTab installedPlugins={[]} onChanged={() => {}} onOpenSources={() => {}} />);
      fireEvent.click(await screen.findByRole("button", { name: "安装" }));
    } else {
      renderWithProviders(<PluginUploadModal open installedPlugins={[]} onClose={() => {}} onCompleted={() => {}} />);
      const dialog = await screen.findByRole("dialog");
      const file = new File(["PKdummy"], "cm.checkin.cmplugin", { type: "application/zip" });
      fireEvent.change(dialog.querySelector('input[type="file"]')!, { target: { files: [file] } });
      fireEvent.change(within(dialog).getByLabelText(/管理员密码二次验证/), { target: { value: "test" } });
      fireEvent.submit(within(dialog).getByRole("button", { name: "上传并预检" }).closest("form")!);
    }
    const button = await screen.findByRole("button", { name: "确认安装" }) as HTMLButtonElement;
    const dialog = screen.getByRole("dialog");
    const sensitive = consentBox(dialog, /command:downloader.delete-files/);
    const read = consentBox(dialog, /read:sites/);
    assert.equal(sensitive.checked, false);
    assert.equal(read.checked, false);
    assert.ok(!within(dialog).queryByRole("checkbox", { name: /启用插件/ }), "startup needs its own explicit action");
    assert.equal(server.installedNow, false);
    assert.equal(button.disabled, true);
    fireEvent.click(sensitive);
    fireEvent.submit(button.closest("form")!);
    assert.equal(server.installedNow, false);
    fireEvent.click(read);
    fireEvent.click(button);
    await waitFor(() => assert.equal(server.installedNow, true));
    assert.equal(Object.hasOwn(server.body ?? {}, "trust_ui"), false);
    assert.deepEqual(server.body?.grants, [siteA, deleteFiles]);
    assert.equal(server.installed.enabled, false);
    assert.ok(await screen.findByText(/已安装.*配置.*启动/));
  });
}

for (const source of ["installed", "market", "reset"] as const) {
  test("Round 32 explicit consent: " + source + " upgrade is reviewed, cancelable and scoped", async (t) => {
    const server = consentServer(t);
    server.resetNeeded = source === "reset";
    if (source === "installed") renderWithProviders(<PluginManagerView />);
    else renderWithProviders(<PluginMarketTab installedPlugins={[{ ...server.installed, enabled: true }]}
      onChanged={() => {}} onOpenSources={() => {}} />);
    const start = async () => {
      fireEvent.click(await screen.findByRole("button", { name: source === "installed" ? "更新" : "更新到 v2.0.0" }));
      const dialog = await screen.findByRole("dialog", { name: /更新/ });
      if (source === "reset") fireEvent.click(await within(dialog).findByRole("button", { name: "以重置状态模式重试" }));
      const added = await within(dialog).findByRole("checkbox", { name: /command:downloader.delete-files/ }) as HTMLInputElement;
      assert.equal(added.checked, false);
      assert.match(added.closest("label")!.textContent ?? "", /敏感/);
      assert.equal(consentBox(dialog, /abcd1234/).checked, true);
      assert.equal(consentBox(dialog, /bbbb1234/).checked, true);
      assert.equal(server.installed.version, "1.0.0");
      fireEvent.click(added);
      return dialog;
    };
    const first = await start();
    fireEvent.click(within(first).getByRole("button", { name: "取消" }));
    assert.equal(server.installed.version, "1.0.0");
    const dialog = await start();
    fireEvent.click(consentBox(dialog, /abcd1234/));
    if (source === "reset") fireEvent.change(within(dialog).getByPlaceholderText("管理员密码二次验证"),
      { target: { value: "test" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "确认更新" }));
    await waitFor(() => assert.equal(server.installed.version, "2.0.0"));
    assert.equal(server.installed.enabled, false);
    assert.deepEqual(server.body?.grants, [siteB, deleteFiles]);
    assert.equal(Object.hasOwn(server.body ?? {}, "trust_ui"), false);
    assert.equal(server.body?.preparation_id, "prep-2");
    if (source === "reset") assert.equal((server.body as ExecuteUpgradeRequest).reauth_token, "token-plugin:upgrade");
  });
}

test("Round 32 explicit consent: a conflict discards grant decisions and a different package requires fresh approval", async (t) => {
  const server = consentServer(t);
  server.failOnce = true;
  renderWithProviders(<PluginMarketTab installedPlugins={[server.installed]} onChanged={() => {}} onOpenSources={() => {}} />);
  fireEvent.click(await screen.findByRole("button", { name: "更新到 v2.0.0" }));
  const first = await screen.findByRole("dialog");
  fireEvent.click(consentBox(first, /command:downloader.delete-files/));
  fireEvent.click(within(first).getByRole("button", { name: "确认更新" }));
  await screen.findByText(/重新预检/);
  assert.ok(!screen.queryByRole("button", { name: "确认更新" }));
  assert.equal(server.body, null);
  if (screen.queryByRole("dialog")) fireEvent.click(screen.getByRole("button", { name: "取消" }));
  server.entry.sha256 = "d".repeat(64);
  fireEvent.click(screen.getByRole("button", { name: "刷新目录" }));
  fireEvent.click(await screen.findByRole("button", { name: "更新到 v2.0.0" }));
  const second = await screen.findByRole("dialog");
  assert.ok(second.textContent?.includes(server.entry.sha256));
  assert.equal(consentBox(second, /command:downloader.delete-files/).checked, false);
  assert.equal(server.installed.version, "1.0.0");
});

for (const reason of ["mismatchHash", "expired"] as const) {
  test("Round 32 explicit consent rejects preflight " + reason, async (t) => {
    const server = consentServer(t, false);
    server[reason] = true;
    renderWithProviders(<PluginMarketTab installedPlugins={[]} onChanged={() => {}} onOpenSources={() => {}} />);
    fireEvent.click(await screen.findByRole("button", { name: "安装" }));
    await screen.findByText(/重新预检/);
    assert.equal(server.installedNow, false);
    assert.ok(!screen.queryByRole("button", { name: "确认安装" }));
  });
}

function detailReviewServer(t: TestContext, tab: "overview" | "permissions") {
  const live = liveServer(t);
  Object.assign(live.detail, { revision: 15, enabled: false, lifecycle: "disabled" });
  const detail = live.detail;
  const target = "c".repeat(64);
  const added: PluginGrantSpec = { capability: "command:downloader.delete-files", scope: "Global", sensitive: true };
  const scoped = { capability: "read:sites", scope: { Site: "bbbb1234-56ab-4789-beef-123456789abc" },
    sensitive: false, status: "granted" };
  const state = { detail, target, added, trusted: "", upgrade: null as ExecuteUpgradeRequest | null,
    granted: [] as PluginGrantSpec[], stale: false };
  const fetchLive = globalThis.fetch;
  const expires_at = new Date(Date.now() + 60_000).toISOString();
  globalThis.fetch = async (input, init) => {
    const path = new URL(String(input), "http://localhost").pathname;
    const body = JSON.parse(String(init?.body ?? "{}"));
    const headers = new Headers(init?.headers);
    if (path.endsWith("/plugin-repositories")) return jsonResp({
      repositories: [{ id: "official", name: "Official", enabled: true }],
    });
    if (path.endsWith("/official/catalog")) return jsonResp({
      repo_id: "official", repo_name: "Official", plugins: [{ id: detail.id, name: detail.name,
        version: "2.0.0", sha256: target, update_available: detail.version === "1.0.0" }],
    });
    if (path.endsWith("/permissions")) return jsonResp({
      plugin_id: detail.id, package_hash: detail.package_hash, revision: detail.revision,
      effective_grants: [scoped], required_capabilities: [scoped.capability, added.capability],
    });
    if (path.endsWith("/permissions/prepare")) return jsonResp({
      preparation_id: "permissions", plugin_id: detail.id, package_hash: detail.package_hash,
      base_revision: state.stale ? 14 : detail.revision, consent_token: "review-global", expires_at,
      grant_diff: { added: body.requested_grants, kept: [], removed: [scoped], required: [scoped.capability, added.capability] },
    });
    if (path.endsWith("/permissions/grant")) {
      if (body.consent_token !== "review-global" || headers.get("If-Match") !== '"15"') return jsonResp({}, 409);
      state.granted = body.grants;
      return jsonResp({ state: "succeeded", operation_id: "granted" }, 202);
    }
    if (path.endsWith("/upgrades/prepare")) return jsonResp({
      state: "succeeded", operation_id: "prepared", result: {
        plugin_id: detail.id, base_revision: detail.revision, version: "2.0.0", package_hash: target, preparation_id: "switch", consent_token: "upgrade", expires_at,
        state_policy: "preserve", target_config_digest: "d".repeat(64),
        config_diff: { old_schema_revision: "s1", new_schema_revision: "s2", existing_valid: true },
        state_diff: { old_state_schema: 1, new_state_schema: 1, reset_preview: null },
        impact: { summary: "升级", requires_reauth: false, requires_drain: false, resets_state: false },
        grant_diff: { added: [added], kept: [], removed: [], required: [added.capability] },
      },
    });
    if (path.endsWith("/upgrade")) {
      state.upgrade = body;
      Object.assign(detail, { version: "2.0.0", package_hash: target, revision: 16, generation: 7 });
      return jsonResp({ state: "succeeded", operation_id: "upgraded", result: {
        plugin_id: detail.id, version: detail.version, package_hash: target, revision: 16, generation: 7,
      } }, 202);
    }
    if (path.endsWith("/ui")) return jsonResp({
      plugin_id: detail.id, package_hash: detail.package_hash, package_sha256: detail.package_hash,
      bundle_sha256: "e".repeat(64), remote_name: "test", ui_trusted: !!state.trusted,
      trust: { revision: 0 }, surfaces: [], subject_user_id: ADMIN_SESSION.id,
    });
    if (path.endsWith("/ui-trust/prepare")) {
      if (body.package_hash !== target) return jsonResp({}, 409);
      return jsonResp({ plugin_id: detail.id, package_hash: target, package_sha256: target, preparation_id: "ui-1",
        bundle_sha256: "e".repeat(64), remote_name: "test", trust_revision: 0, consent_token: "trust-1",
        surfaces: [], capabilities: [], expires_at });
    }
    if (path.endsWith("/plugin-reauth")) return jsonResp({ reauth_token: "confirmed-" + body.purpose });
    if (path.endsWith("/ui-trust/grant")) {
      if (body.preparation_id !== "ui-1" || body.consent_token !== "trust-1" ||
          body.reauth_token !== "confirmed-plugin-ui-trust" || headers.get("If-Match") !== '"0"') return jsonResp({}, 409);
      state.trusted = body.package_hash;
      return jsonResp({ plugin_id: detail.id, package_hash: target, ui_trusted: true });
    }
    if (path.endsWith("/audit")) return jsonResp([]);
    if (path.endsWith("/events")) return jsonResp({ items: [] });
    return fetchLive(input, init);
  };
  t.after(() => cleanup());
  render(
    <MemoryRouter initialEntries={["/plugin-apps/cm.checkin?tab=" + tab]}>
      <FeedbackProvider>
        <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "detail" }}>
          <PluginDetailView pluginId="cm.checkin" />
        </SessionProvider>
      </FeedbackProvider>
    </MemoryRouter>,
  );
  return state;
}

test("Round 32 explicit consent: detail upgrade and package-specific UI trust are separate decisions", async (t) => {
  const server = detailReviewServer(t, "overview");
  fireEvent.click(await screen.findByRole("button", { name: "更新到 v2.0.0" }));
  const dialog = await screen.findByRole("dialog", { name: /更新/ });
  const box = within(dialog).getByRole("checkbox", { name: /command:downloader.delete-files/ }) as HTMLInputElement;
  assert.equal(box.checked, false);
  assert.equal(server.detail.version, "1.0.0");
  fireEvent.click(box);
  fireEvent.click(within(dialog).getByRole("button", { name: "确认更新" }));
  await screen.findByText("v2.0.0");
  assert.deepEqual(server.upgrade?.grants, [server.added]);
  assert.equal(Object.hasOwn(server.upgrade ?? {}, "trust_ui"), false);
  assert.equal(server.trusted, "");
  fireEvent.click(await screen.findByRole("button", { name: /授予 UI 信任/ }));
  const trust = await screen.findByRole("dialog", { name: "授予插件 UI 信任" });
  assert.ok(trust.textContent?.includes(server.target));
  fireEvent.change(within(trust).getByLabelText("管理员密码二次验证"), { target: { value: "test" } });
  fireEvent.click(within(trust).getByRole("button", { name: /确认信任/ }));
  await waitFor(() => assert.equal(server.trusted, server.target));
  assert.equal(server.detail.enabled, false);
});

test("Round 32 explicit consent: manual sync confirms only missing Global grants and keeps scoped access", async (t) => {
  const server = detailReviewServer(t, "permissions");
  const start = async () => {
    fireEvent.click(await screen.findByRole("button", { name: /同步授予/ }));
    const dialog = await screen.findByRole("dialog");
    assert.match(dialog.textContent ?? "", /Global/);
    assert.match(dialog.textContent ?? "", /command:downloader.delete-files/);
    assert.doesNotMatch(dialog.textContent ?? "", /read:sites/);
    return dialog;
  };
  const first = await start();
  fireEvent.click(within(first).getByRole("button", { name: "取消" }));
  assert.deepEqual(server.granted, []);
  const second = await start();
  fireEvent.click(within(second).getByRole("button", { name: /确认授予/ }));
  await waitFor(() => assert.deepEqual(server.granted, [server.added]));
});

test("Round 32 explicit consent: manual sync rejects a stale preflight", async (t) => {
  const server = detailReviewServer(t, "permissions");
  server.stale = true;
  fireEvent.click(await screen.findByRole("button", { name: /同步授予/ }));
  await screen.findByText(/刷新.*重新/);
  assert.ok(!screen.queryByRole("dialog"));
  assert.deepEqual(server.granted, []);
});

test("Round 32 upgrade restores only previously enabled unchanged bindings, never new or paused tasks", async (t) => {
  const orig = globalThis.fetch;
  t.after(() => { globalThis.fetch = orig; });
  const prep = upgradePreparation({
    impact: { requires_reauth: false, requires_drain: true, resets_state: false, summary: "升级" },
  });
  const detail = { ...makeSummary({ lifecycle: "enabled", enabled: true, revision: 15, generation: 3 }), task_count: 4 };
  const binding = (id: string, enabled: boolean) => ({
    id, plugin_id: detail.id, binding_id: "binding-" + id, definition_revision: 1,
    enabled, config: {}, schedule: { interval_secs: 600 }, projection_pending: false,
  });
  const tasks = [binding("running", true), binding("paused", false), binding("edited", true), binding("replaced", true)];
  const expectedTasks = tasks.map(({ id, binding_id, definition_revision }) => ({ task_id: id, binding_id, definition_revision }));
  globalThis.fetch = async (input, init) => {
    const url = String(input);
    if (url.endsWith("/plugins/cm.checkin")) return jsonResp(detail);
    if (url.includes("/tasks?")) {
      const cursor = new URL(url, "http://localhost").searchParams.get("cursor");
      return Response.json({ ok: true, data: cursor ? tasks.slice(2) : tasks.slice(0, 2),
        next_cursor: cursor ? null : "page-2" });
    }
    if (url.endsWith("/upgrade")) {
      assert.deepEqual(JSON.parse(String(init?.body)).expected_tasks, expectedTasks);
      Object.assign(detail, { enabled: false, lifecycle: "disabled", package_hash: prep.package_hash,
        version: prep.version, revision: 18, generation: 5, task_count: 5 });
      for (const item of tasks) { item.enabled = false; item.definition_revision += 2; }
      tasks[2].definition_revision++;
      tasks[3].binding_id = "other";
      tasks.push(binding("new", false));
      return jsonResp({ operation_id: "switch", state: "succeeded", result: {
        plugin_id: detail.id, package_hash: detail.package_hash, version: detail.version,
        revision: detail.revision, generation: detail.generation,
      } }, 202);
    }
    if (url.endsWith("/enable")) {
      Object.assign(detail, { enabled: true, lifecycle: "enabled", generation: 6, revision: 20 });
      return jsonResp({ operation_id: "enable", state: "succeeded" }, 202);
    }
    if (url.endsWith("/update")) {
      const task = tasks.find((item) => url.endsWith("/" + item.id + "/update"))!;
      const fence = JSON.parse(String(init?.body)).restore_precondition;
      if (fence.binding_id !== task.binding_id || fence.generation !== detail.generation) return jsonResp({}, 409);
      task.enabled = true;
      task.definition_revision++;
      return jsonResp({ operation_id: "updated", state: "succeeded" }, 202);
    }
    throw new Error("Unexpected " + url);
  };
  const result = await runPreparedInstallOrUpgrade({
    installPrep: null, upgradePrep: prep, upgradeBaseRev: 15, selectedGrantKeys: new Set(),
    reauthPassword: "", autoEnable: true,
  });
  assert.equal(detail.enabled, true);
  assert.deepEqual(tasks.filter((item) => item.enabled).map((item) => item.id), ["running"]);
  assert.match(result.enableWarning ?? "", /edited.*replaced/);
});

for (const reason of ["receipt hash changed", "revision changed", "already stopped"] as const) {
  test("Round 32 partial task enable: explicit start rejects a stale installation: " + reason, async (t) => {
    const orig = globalThis.fetch;
    t.after(() => { globalThis.fetch = orig; });
    const prep = installationPrep();
    const detail = { ...makeSummary({ package_hash: prep.package_hash, version: prep.version,
      revision: reason === "revision changed" ? 2 : 1,
      lifecycle: reason === "already stopped" ? "disabled" : "installed-disabled" }), task_count: 0 };
    let enabled = false;
    globalThis.fetch = async (input) => {
      const url = String(input);
      if (url.endsWith("/plugin-installations")) return jsonResp({ operation_id: "install", state: "succeeded", result: {
        plugin_id: detail.id, package_hash: reason === "receipt hash changed" ? "c".repeat(64) : prep.package_hash,
        version: prep.version, lifecycle: "installed-disabled",
      } }, 202);
      if (url.endsWith("/plugins/cm.checkin")) return jsonResp(detail);
      if (url.endsWith("/enable")) enabled = true;
      throw new Error("Unexpected " + url);
    };
    const result = await runPreparedInstallOrUpgrade({
      installPrep: prep, upgradePrep: null, upgradeBaseRev: null,
      selectedGrantKeys: new Set(), reauthPassword: "", autoEnable: true,
    });
    assert.equal(enabled, false);
    assert.match(result.enableWarning ?? "", /版本.*变更/);
  });
}

test("Round 32 explicit consent resets selections and reauth on either a new preflight or another package", (t) => {
  t.after(() => cleanup());
  const prep = upgradePreparation({
    grant_diff: { added: [deleteFiles], kept: [siteA], removed: [siteB],
      required: [deleteFiles.capability, siteA.capability] },
    impact: { summary: "升级", requires_reauth: true, requires_drain: false, resets_state: true },
    state_policy: "reset",
  });
  const review = (overrides: Partial<UpgradePreparationView>) => (
    <PluginGrantReview prep={{ ...prep, ...overrides }} source="本地" busy={false} error={null}
      onConfirm={() => assert.fail("must wait for renewed consent")} onCancel={() => {}} />
  );
  const view = render(review({}));
  const added = () => consentBox(view.container, /command:downloader.delete-files/);
  const kept = () => consentBox(view.container, /abcd1234/);
  const password = () => view.getByLabelText("管理员密码二次验证") as HTMLInputElement;
  for (const change of [{ preparation_id: "fresh" }, { preparation_id: "fresh", package_hash: "c".repeat(64) }]) {
    fireEvent.click(added());
    fireEvent.click(kept());
    fireEvent.change(password(), { target: { value: "test" } });
    view.rerender(review(change));
    assert.equal(added().checked, false);
    assert.equal(kept().checked, true);
    assert.equal(password().value, "");
    assert.ok(view.getByText(/bbbb1234/));
    assert.ok(!view.queryByRole("checkbox", { name: /bbbb1234/ }));
  }
});

for (const source of ["installed", "detail"]) {
  test("Round 32 partial task enable at " + source + " shows failed tasks without claiming startup success", async (t) => {
    const live = liveServer(t);
    Object.assign(live.detail, { enabled: false, lifecycle: "disabled" });
    for (const task of live.tasks) task.enabled = false;
    live.failedTask = "check-in";
    const original = globalThis.fetch;
    globalThis.fetch = async (input, init) => {
      const path = new URL(String(input), "http://localhost").pathname;
      if (path.endsWith("/plugins")) return jsonResp([live.detail]);
      if (path.endsWith("/plugin-repositories")) return jsonResp({ repositories: [] });
      if (path.endsWith("/permissions")) return jsonResp({ required_capabilities: [], effective_grants: [] });
      if (path.endsWith("/audit")) return jsonResp([]);
      if (path.endsWith("/events")) return jsonResp({ items: [] });
      return original(input, init);
    };
    t.after(() => cleanup());
    renderWithProviders(source === "installed" ? <PluginManagerView /> : <PluginDetailView pluginId="cm.checkin" />);
    fireEvent.click(await screen.findByRole("button", { name: "启动" }));
    await screen.findByText(/插件已启用，任务未全部启动.*check-in/);
    assert.ok(!screen.queryByText(/已启动 站点自动签到/));
    assert.equal(live.detail.enabled, true);
    assert.deepEqual(live.tasks.map((task) => task.enabled), [false, true]);
    assert.ok(await screen.findByRole("button", { name: "停用" }));
  });
}

test("Round 32 upgrade refuses stale task snapshots and leaves the running version intact", async (t) => {
  const server = consentServer(t);
  Object.assign(server.installed, { enabled: true, lifecycle: "enabled" });
  server.tasks = [task("running"), task("paused", false)];
  server.beforeSwitch = () => {
    server.tasks[1].definition_revision++;
    server.tasks[1].enabled = true;
  };
  renderWithProviders(<PluginMarketTab installedPlugins={[server.installed]} onChanged={() => {}} onOpenSources={() => {}} />);
  fireEvent.click(await screen.findByRole("button", { name: "更新到 v2.0.0" }));
  const dialog = await screen.findByRole("dialog", { name: /更新/ });
  fireEvent.click(consentBox(dialog, /command:downloader.delete-files/));
  fireEvent.click(within(dialog).getByRole("button", { name: "确认更新" }));
  await screen.findByText(/任务状态已变更.*重新预检/);
  assert.equal(server.body, null);
  assert.equal(server.installed.version, "1.0.0");
  assert.equal(server.installed.enabled, true);
  assert.deepEqual(server.tasks.map((item) => item.enabled), [true, true]);
  assert.ok(!screen.queryByRole("button", { name: "确认更新" }));
  assert.ok(!screen.queryByText(/已升级/));
});

for (const mode of ["unrelated remote", "in-flight", "failed switch", "already loaded"] as const) {
  test("Round 32 package switch resets this document only for its own executed remote: " + mode, async (t) => {
    const server = consentServer(t);
    server.failOnce = mode === "failed switch";
    const target = mode === "unrelated remote" ? "cm.other" : server.installed.id;
    const remote = makeDescriptor({ plugin_id: target, remote_name: "sharedName",
      package_hash: server.installed.package_hash, styles: ["ui/assets/checkin.css"] });
    const container = { init: () => {}, get: async () => () => ({ default: () => null }) };
    let release = () => {};
    let importStarted = false;
    const loading = loadFederatedSurface(remote, "./Page", {
      importRemote: async () => {
        importStarted = true;
        if (mode === "in-flight") await new Promise<void>((done) => { release = done; });
        return container;
      },
    });
    void loading.catch(() => {});
    let reloads = 0;
    let restoredAtReload = false;
    let refreshed = false;
    setDocumentReloadHandlerForTest(() => { reloads++; restoredAtReload = server.tasks[0]?.enabled ?? false; });
    t.after(() => {
      release();
      setDocumentReloadHandlerForTest(null);
      clearFederationCache();
    });
    if (mode === "in-flight") {
      assert.equal(importStarted, true);
    } else {
      await loading;
      // The module still exists even after cache eviction on navigation.
      evictPluginFederationCache(target);
    }
    if (mode === "already loaded") {
      Object.assign(server.installed, { enabled: true, lifecycle: "enabled" });
      server.tasks = [{ ...task("running"), projection_pending: true }];
    }
    const view = renderWithProviders(<PluginMarketTab installedPlugins={[server.installed]} onChanged={() => { refreshed = true; }}
      onOpenSources={() => {}} />);
    fireEvent.click(await screen.findByRole("button", { name: "更新到 v2.0.0" }));
    const dialog = await screen.findByRole("dialog", { name: /更新/ });
    fireEvent.click(consentBox(dialog, /command:downloader.delete-files/));
    fireEvent.click(within(dialog).getByRole("button", { name: "确认更新" }));
    if (mode === "failed switch") {
      await screen.findByText(/重新预检/);
      assert.equal(server.installed.version, "1.0.0");
      assert.equal(reloads, 0);
      return;
    }
    await waitFor(() => assert.equal(server.installed.version, "2.0.0"));
    assert.equal(Object.hasOwn(server.body ?? {}, "trust_ui"), false);
    if (mode === "unrelated remote") {
      await waitFor(() => assert.equal(refreshed, true));
      assert.equal(reloads, 0);
    } else {
      await waitFor(() => assert.equal(reloads, 1));
      assert.equal(refreshed, false);
      if (mode === "already loaded") {
        assert.equal(restoredAtReload, true);
        view.unmount();
        const reopened = render(<React.StrictMode><FeedbackProvider>重新载入</FeedbackProvider></React.StrictMode>);
        assert.ok(await screen.findByText(/已升级.*任务尚未确认.*running/));
        reopened.unmount();
        renderWithProviders(<span>再次载入</span>);
        assert.ok(!screen.queryByText(/任务尚未确认/));
      }
    }
    if (mode === "in-flight") {
      release();
      await assert.rejects(loading, /evicted while loading/);
      assert.equal(document.querySelector("link[data-cm-plugin-ui]"), null);
    }
  });
}
