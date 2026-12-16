import React from "react";
import { render } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { FeedbackProvider } from "../components/feedback";
import type { SessionView } from "../lib/api/auth";
import type { PluginCatalogEntryView, PluginSummaryView } from "../lib/api/plugins";
import { SessionProvider } from "../lib/session";

export const ADMIN_SESSION: SessionView = {
  id: "user-admin-market",
  username: "admin",
  nickname: "Admin",
  avatar_url: null,
  role: "admin",
  capabilities: { allow_subscribe: true, allow_search: true, allow_direct_download: true },
};

export function makeSummary(overrides: Partial<PluginSummaryView> = {}): PluginSummaryView {
  return {
    id: "cm.checkin",
    name: "站点自动签到",
    version: "1.0.0",
    package_hash: "a".repeat(64),
    source: "external",
    revision: 1,
    config_revision: 1,
    generation: 0,
    enabled: false,
    lifecycle: "installed-disabled",
    health: "ok",
    required_grants: ["read:sites", "command:site.maintenance"],
    effective_grants: [],
    active_operation_id: null,
    failure_reason: null,
    ...overrides,
  };
}

export function makeCatalogEntry(overrides: Partial<PluginCatalogEntryView> = {}): PluginCatalogEntryView {
  return {
    id: "cm.checkin",
    name: "站点自动签到",
    version: "1.0.0",
    description: "每日自动遍历已启用 PT 站点执行签到维护。",
    authors: ["crawler-media"],
    license: "MIT",
    package_url: "https://plugins.example.test/dist/cm.checkin-1.0.0.cmplugin",
    signature_url: "https://plugins.example.test/dist/cm.checkin-1.0.0.cmplugin.minisig",
    sha256: "521652819eef6e35b0ab63206ae66dd30fdad3e472868d58d5c03ca748a58d08",
    capabilities: ["read:sites", "command:site.maintenance"],
    homepage: "https://plugins.example.test/cm.checkin",
    installed_version: null,
    lifecycle: null,
    update_available: false,
    ...overrides,
  };
}

export function renderWithProviders(ui: React.ReactElement, initialRoute = "/settings/plugins") {
  return render(
    <MemoryRouter initialEntries={[initialRoute]}>
      <FeedbackProvider>
        <SessionProvider value={{ session: ADMIN_SESSION, setSession: () => {}, loginEpoch: "mkt-1" }}>
          {ui}
        </SessionProvider>
      </FeedbackProvider>
    </MemoryRouter>,
  );
}
