import type { PluginHostSDK, UiHandle, WriteOptions } from "@crawler-media/plugin-ui-sdk/contracts";

declare const sdk: PluginHostSDK, target: UiHandle, opts: WriteOptions;

if (sdk.supports("command:downloader.control")) {
  void sdk.commands.submit(
    "downloader.control",
    {
      owned_task_handle: target,
      action: "pause",
      revision: "1",
    },
    opts,
  );
  void sdk.commands.submit(
    "downloader.control",
    {
      owned_task_handle: target,
      action: "tags",
      tags: ["boost"],
      revision: "1",
    },
    opts,
  );
  void sdk.commands.submit(
    "downloader.control",
    {
      owned_task_handle: target,
      action: "category",
      category: "movies",
      revision: "1",
    },
    opts,
  );
  void sdk.commands.submit(
    "downloader.control",
    {
      owned_task_handle: target,
      action: "limits",
      upload_limit: 1024,
      download_limit: 2048,
      revision: "1",
    },
    opts,
  );
}

if (sdk.supports("command:site.check-in")) {
  void sdk.commands.submit("site.check-in", { site_handle: target }, opts);
}

if (sdk.supports("command:site.verify-session")) {
  void sdk.commands.submit("site.verify-session", { site_handle: target }, opts);
}

// Negative checks: invalid action, raw ID, missing category, and disabled downloader.add.
void sdk.commands.submit(
  "downloader.control",
  {
    owned_task_handle: target,
    // @ts-expect-error invalid control action
    action: "delete",
    revision: "1",
  },
  opts,
);

void sdk.commands.submit(
  "downloader.control",
  // @ts-expect-error category action requires category field
  {
    owned_task_handle: target,
    action: "category",
    revision: "1",
  },
  opts,
);

void sdk.commands.submit(
  "site.check-in",
  {
    // @ts-expect-error raw site_id is not accepted
    site_id: "00000000-0000-0000-0000-000000000001",
  },
  opts,
);

void sdk.commands.submit(
  "downloader.control",
  {
    // @ts-expect-error raw task_id/info_hash/downloader_id are not accepted
    info_hash: "0123456789abcdef0123456789abcdef01234567",
    owned_task_handle: target,
    action: "resume",
    revision: "1",
  },
  opts,
);

void sdk.commands.submit(
  "downloader.add",
  // @ts-expect-error downloader.add remains unavailable from UI commands
  { url: "https://example.com/a.torrent" },
  opts,
);
