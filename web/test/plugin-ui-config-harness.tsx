import type { TestContext } from "node:test";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import React from "react";
import { MemoryRouter } from "react-router-dom";

import { FeedbackProvider } from "../components/feedback";
import { PluginConfigHost } from "../components/plugins/PluginConfigHost";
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
) {
  const server = liveServer(t);
  setup?.(server);
  const onSaved = t.mock.fn();
  let triggerRefresh: () => void = () => {};
  let triggerSwitchPlugin: (nextPluginId: string) => void = () => {};
  function HostHarness() {
    const [reloadKey, setReloadKey] = React.useState(0);
    const [pluginId, setPluginId] = React.useState("cm.checkin");
    triggerRefresh = () => setReloadKey((k) => k + 1);
    triggerSwitchPlugin = (nextPluginId) => setPluginId(nextPluginId);
    return (
      <MemoryRouter initialEntries={["/plugin-apps/cm.checkin"]}>
        <FeedbackProvider>
          <SessionProvider
            value={{ session: WORKFLOW_ADMIN_SESSION, setSession: () => {}, loginEpoch: "cfg-1" }}
          >
            <UiPrefsProvider>
              <PluginConfigHost
                pluginId={pluginId}
                reloadKey={reloadKey}
                pluginEditable={true}
                pluginRunning={true}
                credentialBound={false}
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
  };
}

export function submitConfig() {
  fireEvent.click(screen.getByRole("button", { name: "保存配置" }));
}
