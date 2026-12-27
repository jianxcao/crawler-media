import "./plugin-ui-env";

import assert from "node:assert/strict";
import test from "node:test";
import { cleanup, render, screen } from "@testing-library/react";
import React from "react";

import { PluginGrantReview } from "../components/plugins/PluginGrantReview";
import { runPreparedInstallOrUpgrade } from "../components/plugins/PluginUploadModal";
import type { InstallationPreparationView, UpgradePreparationView } from "../lib/api/plugins";
import { jsonResp } from "./plugin-ui-live-server";
import { makeSummary } from "./plugin-ui-market-fixtures";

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

for (const removes of [true, false]) {
  test("review efae private directory removal " + removes, () => {
    const preview = { kv_entries: 0, blob_entries: 0, kv_bytes: 0, blob_bytes: 0,
      state_revision: 1, removes_private_data: removes };
    const base = upgradePreparation();
    const prep = upgradePreparation({ state_policy: "reset",
      state_diff: { ...base.state_diff, reset_preview: preview },
      impact: { ...base.impact, resets_state: true } });
    try {
      render(<PluginGrantReview prep={prep} source="本地包" busy={false} error={null}
        onCancel={() => {}} onConfirm={() => {}} />);
      assert.equal(Boolean(screen.queryByText(/删除整个进程插件私有目录/)), removes);
      assert.ok(screen.getByText(/清空 KV 0 项/));
    } finally {
      cleanup();
    }
  });
}

test("review efae missing reset preview blocks confirmation", () => {
  const base = upgradePreparation();
  const prep = upgradePreparation({
    state_policy: "reset",
    state_diff: { ...base.state_diff, reset_preview: null },
    impact: { ...base.impact, resets_state: true },
  });
  try {
    render(<PluginGrantReview prep={prep} source="本地包" busy={false} error={null}
      onCancel={() => {}} onConfirm={() => {}} />);
    assert.ok(screen.getByText(/状态重置预检信息不完整/));
    assert.ok(screen.getByRole("button", { name: "重新预检" }));
    assert.equal((screen.getByRole("button", { name: "确认更新" }) as HTMLButtonElement).disabled, true);
  } finally {
    cleanup();
  }
});

test("review efae new process package needs separate trust", async (t) => {
  const orig = globalThis.fetch;
  t.after(() => { globalThis.fetch = orig; });
  const prep = { ...upgradePreparation({
    impact: { requires_reauth: false, requires_drain: true, resets_state: false, summary: "升级" },
  }), runtime: "process" as const, process_preview: { platform: "darwin-arm64", binary_sha256: "a".repeat(64), writable_dir_slots: [], public_routes: [] } };
  const detail = { ...makeSummary({ runtime: "process", enabled: false, package_hash: prep.package_hash, version: prep.version, lifecycle: "disabled",
    revision: 18, generation: 3 }), task_count: 0 };
  const receipt = { plugin_id: detail.id, package_hash: detail.package_hash, version: detail.version,
    revision: detail.revision, generation: detail.generation };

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
    if (url.endsWith("/process/status")) return jsonResp({ status: { state: "stopped" }, trust: {
      platform: "darwin-arm64", binary_sha256: "a".repeat(64), package_sha256: prep.package_hash, trusted: false,
    }});
    if (url.endsWith("/enable")) return jsonResp({ code: "plugin.process_trust_required", message: "administrator must grant process execution trust" }, 409);
    if (url.includes("/tasks?")) return jsonResp([]);
    throw new Error("Unexpected " + url);
  };
  const result = await runPreparedInstallOrUpgrade({
    installPrep: null, upgradePrep: prep, upgradeBaseRev: 15, selectedGrantKeys: new Set(),
    reauthPassword: "", autoEnable: true,
  });
  assert.equal(result.upgraded, true);
  assert.equal(detail.enabled, false);
  assert.doesNotMatch(result.enableWarning ?? "", /启动失败/);
  assert.match(result.enableWarning ?? "", /进程执行信任/);
});

test("review 048a missing or malformed process_preview blocks confirmation", () => {
  const cases = [
    null,
    { platform: "", binary_sha256: "a".repeat(64), writable_dir_slots: [], public_routes: [] },
    { platform: "darwin-arm64", binary_sha256: "not-a-sha256", writable_dir_slots: [], public_routes: [] },
  ];
  for (const process_preview of cases) {
    const prep = {
      ...installationPrep(),
      runtime: "process" as const,
      process_preview,
    };
    try {
      render(<PluginGrantReview prep={prep} source="本地包" busy={false} error={null}
        onCancel={() => {}} onConfirm={() => {}} />);
      assert.ok(screen.getByText(/当前平台的运行信息不完整，请重新预检/));
      assert.equal((screen.getByRole("button", { name: "确认安装" }) as HTMLButtonElement).disabled, true);
    } finally {
      cleanup();
    }
  }
});
