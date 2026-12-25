import type { UiDescriptorView } from "../lib/api/plugins";

export function makeDescriptor(overrides: Partial<UiDescriptorView> = {}): UiDescriptorView {
  return {
    plugin_id: "cm.checkin",
    plugin_name: "Site Check-in Orchestrator",
    version: "1.0.0",
    generation: 3,
    lifecycle: "enabled",
    source: "external",
    package_hash: "pkg-hash-abc",
    package_sha256: "pkg-hash-abc",
    bundle_sha256: "bundle-hash-xyz",
    subject_user_id: "user-admin-1",
    subject_role: "admin",
    ui_mode: "federation-react",
    remote_name: "cmCheckin",
    entry: "ui/assets/remoteEntry.js",
    entry_url: "/api/v1/plugin-ui-assets/cm.checkin/pkg-hash-abc/ui/assets/remoteEntry.js",
    asset_base_url: "/api/v1/plugin-ui-assets/cm.checkin/pkg-hash-abc",
    contract: "1.0.0",
    react: "19.3.0",
    react_dom: "19.3.0",
    ui_trusted: true,
    trust: {
      status: "trusted",
      revision: 1,
      granted_at: "2026-11-23T00:00:00Z",
      granted_by_user_id: "system",
      revoked_at: null,
    },
    capabilities: ["read:sites", "read:history", "command:site.maintenance", "task:run:check-in"],
    surfaces: [
      {
        id: "main",
        kind: "page",
        expose: "./Page",
        title: "Site Check-in",
        icon: "calendar-check",
        location: "/settings/plugins/cm.checkin?tab=page&view=main",
        mountable: true,
        editable: false,
        required_role: "admin",
      },
    ],
    ...overrides,
  };
}

export const ADMIN_SESSION = {
  id: "user-admin-1",
  username: "admin",
  nickname: "Admin",
  avatar_url: null,
  role: "admin" as const,
  capabilities: { allow_subscribe: true, allow_search: true, allow_direct_download: true },
};
