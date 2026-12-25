import type { TestContext } from "node:test";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import React from "react";
import { MemoryRouter } from "react-router-dom";

import { FeedbackProvider } from "../components/feedback";
import { PluginConfigHost } from "../components/plugins/PluginConfigHost";
import type { PluginSurfaceHostDeps } from "../components/plugins/PluginSurfaceHost";
import type { SessionView } from "../lib/api/auth";
import { SessionProvider } from "../lib/session";
import { UiPrefsProvider } from "../lib/ui-prefs";
import { liveServer } from "./plugin-ui-live-server";

export const WORKFLOW_ADMIN_SESSION: SessionView = {
  id: "user-admin-wf",
  username: "admin",
  nickname: "Admin",
  avatar_url: null,
  role: "admin",
  capabilities: { allow_subscribe: true, allow_search: true, allow_direct_download: true },
};

export function renderConfig(
  t: TestContext,
  setup?: (server: ReturnType<typeof liveServer>) => void,
  createSurfaceDeps?: (server: ReturnType<typeof liveServer>) => PluginSurfaceHostDeps,
) {
  const server = liveServer(t);
  setup?.(server);
  const surfaceDeps = createSurfaceDeps?.(server);
  const onSaved = t.mock.fn();
  let triggerRefresh: () => void = () => {};
  let triggerSwitchPlugin: (nextPluginId: string) => void = () => {};
  let triggerNewSession: () => void = () => {};
  function HostHarness() {
    const [reloadKey, setReloadKey] = React.useState(0);
    const [pluginId, setPluginId] = React.useState("cm.checkin");
    const [sessionEpoch, setSessionEpoch] = React.useState(0);
    triggerRefresh = () => setReloadKey((k) => k + 1);
    triggerSwitchPlugin = (nextPluginId) => setPluginId(nextPluginId);
    triggerNewSession = () => setSessionEpoch((k) => k + 1);
    return (
      <MemoryRouter initialEntries={["/plugin-apps/cm.checkin"]}>
        <FeedbackProvider>
          <SessionProvider
            value={{ session: WORKFLOW_ADMIN_SESSION, setSession: () => {}, loginEpoch: `cfg-${sessionEpoch}` }}
          >
            <UiPrefsProvider>
              <PluginConfigHost
                pluginId={pluginId}
                reloadKey={reloadKey}
                pluginEditable={true}
                pluginRunning={true}
                credentialBound={false}
                surfaceDeps={surfaceDeps}
                onSaved={() => {
                  onSaved();
                  setReloadKey((k) => k + 1);
                }}
              />
            </UiPrefsProvider>
          </SessionProvider>
        </FeedbackProvider>
      </MemoryRouter>
    );
  }
  render(<HostHarness />);
  t.after(cleanup);
  return {
    server,
    onSaved,
    refresh: () => triggerRefresh(),
    switchPlugin: (nextPluginId: string) => triggerSwitchPlugin(nextPluginId),
    newSession: () => triggerNewSession(),
  };
}

export function submitConfig() {
  fireEvent.click(screen.getByRole("button", { name: "保存配置" }));
}
