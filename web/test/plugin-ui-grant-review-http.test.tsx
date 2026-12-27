import "./plugin-ui-env";

import assert from "node:assert/strict";
import test from "node:test";
import React from "react";
import { cleanup, render, within } from "@testing-library/react";

import { PluginGrantReview } from "../components/plugins/PluginGrantReview";
import type { InstallationPreparationView } from "../lib/api/plugins";

function makePrep(): InstallationPreparationView {
  return {
    preparation_id: "prep-http-review-1",
    plugin_id: "example.http",
    version: "1.0.0",
    package_hash: "0".repeat(64),
    base_revision: 0,
    runtime: "wasm",
    process_preview: null,
    required_capabilities: ["http"],
    grant_diff: {
      required: ["http"],
      added: [{ capability: "http", scope: "Global", sensitive: false }],
      kept: [],
      removed: [],
    },
    config_schema: {},
    config_schema_revision: "s1",
    state_schema: 1,
    impact: {
      summary: "安装 HTTP 示例插件",
      requires_reauth: false,
      requires_drain: false,
      resets_state: false,
    },
    consent_token: "consent-http-1",
    expires_at: new Date(Date.now() + 60_000).toISOString(),
    http_destinations: [
      { origin: "https://api.public.example", path_prefix: "/v1", methods: ["GET"] },
      { origin: "https://fdroid.org", path_prefix: "/repo", methods: ["GET"] },
      { origin: "https://fc2.com", path_prefix: "/", methods: ["GET"] },
      { origin: "http://127.0.0.1:8080", path_prefix: "/api", methods: ["POST"] },
      { origin: "http://192.168.1.5:9090", path_prefix: "/", methods: ["GET", "POST"] },
      { origin: "http://100.64.0.1:8080", path_prefix: "/v1", methods: ["GET"] },
      { origin: "http://[::ffff:127.0.0.1]:8080", path_prefix: "/", methods: ["GET"] },
      { origin: "http://qbittorrent:8080", path_prefix: "/api/v2", methods: ["POST"] },
    ],
  };
}

test("PluginGrantReview highlights only real local/private/single-label/CGNAT/IPv6 HTTP destinations", (t) => {
  t.after(() => cleanup());
  const view = render(
    <PluginGrantReview
      prep={makePrep()}
      source="上传"
      busy={false}
      error={null}
      onConfirm={() => {}}
      onCancel={() => {}}
    />,
  );

  const publicTargets = [
    "https://api.public.example/v1",
    "https://fdroid.org/repo",
    "https://fc2.com/",
  ];
  const privateTargets = [
    "http://127.0.0.1:8080/api",
    "http://192.168.1.5:9090/",
    "http://100.64.0.1:8080/v1",
    "http://[::ffff:127.0.0.1]:8080/",
    "http://qbittorrent:8080/api/v2",
  ];

  const items = within(view.container).getAllByRole("listitem");
  for (const target of publicTargets) {
    const row = items.find((li) => li.textContent?.includes(target));
    assert.ok(row, `expected row for ${target}`);
    assert.equal(
      within(row).queryByText("本地/内网") !== null,
      false,
      `public target ${target} must NOT have 本地/内网 badge`,
    );
  }
  for (const target of privateTargets) {
    const row = items.find((li) => li.textContent?.includes(target));
    assert.ok(row, `expected row for ${target}`);
    assert.equal(
      within(row).queryByText("本地/内网") !== null,
      true,
      `private/local target ${target} MUST have 本地/内网 badge`,
    );
  }
});
