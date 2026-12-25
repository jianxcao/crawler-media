import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import React, { act } from "react";
import { create } from "react-test-renderer";
import ts from "typescript";

const require = createRequire(import.meta.url);
const TEST_DIR = path.dirname(fileURLToPath(import.meta.url));
const WEB_DIR = path.resolve(TEST_DIR, "..");
globalThis.IS_REACT_ACT_ENVIRONMENT = true;

function loadTsModule(relPath, mocks = {}) {
  const fullPath = path.join(WEB_DIR, relPath);
  const source = readFileSync(fullPath, "utf8");
  const js = ts.transpileModule(source, {
    fileName: fullPath,
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      jsx: ts.JsxEmit.ReactJSX,
      target: ts.ScriptTarget.ES2022,
      esModuleInterop: true,
    },
  }).outputText;
  const mod = { exports: {} };
  const localRequire = (specifier) => {
    if (Object.hasOwn(mocks, specifier)) return mocks[specifier];
    if (specifier === "@/lib/env") return { publicEnv: { apiBaseUrl: "/api/v1", appName: "crawler-media" } };
    if (specifier.startsWith("@/")) {
      const base = path.join(WEB_DIR, specifier.slice(2));
      for (const candidate of [base, `${base}.ts`, `${base}.tsx`]) {
        if (existsSync(candidate)) {
          return loadTsModule(path.relative(WEB_DIR, candidate), mocks);
        }
      }
    }
    if (specifier.startsWith(".")) {
      const base = path.resolve(path.dirname(fullPath), specifier);
      for (const candidate of [base, `${base}.ts`, `${base}.tsx`]) {
        if (existsSync(candidate)) {
          return loadTsModule(path.relative(WEB_DIR, candidate), mocks);
        }
      }
    }
    return require(specifier);
  };
  new Function("require", "module", "exports", js)(localRequire, mod, mod.exports);
  return mod.exports;
}

test("settingsSectionGroups exposes notifications for admin only", async () => {
  const mod = await import("../lib/settings-sections.ts");
  const notifyGroup = mod.settingsSectionGroups.find((g) => g.label === "通知与集成");
  assert.ok(notifyGroup, "Expected 通知与集成 group in settingsSectionGroups");
  const notifySection = notifyGroup.items.find((item) => item.id === "notifications");
  assert.ok(notifySection, "Expected notifications section under 通知与集成");
  assert.equal(notifySection.label, "通知渠道");

  const adminIds = mod
    .settingsSectionGroupsFor("admin")
    .flatMap((g) => g.items.map((i) => i.id));
  assert.ok(adminIds.includes("notifications"));

  const memberIds = mod
    .settingsSectionGroupsFor("member")
    .flatMap((g) => g.items.map((i) => i.id));
  assert.equal(memberIds.includes("notifications"), false);
  assert.deepEqual(memberIds, ["profile", "appearance"]);
});

test("notifications API client resolves all endpoints to same-origin /api/v1/notifications/* and strips blank secrets on update", async () => {
  const calls = [];
  const { resolveRequestUrl } = loadTsModule("lib/http.ts", {
    "@/lib/env": { publicEnv: { apiBaseUrl: "/api/v1", appName: "test" } },
    "@/lib/backdrop-cache": { clearBackdropCache: () => {} },
    "@/lib/ui-prefs-cache": { clearUiPrefsCache: () => {} },
    "@/lib/request-signal.mjs": { linkRequestSignal: () => ({ signal: undefined, release: () => {} }) },
  });
  const api = loadTsModule("lib/api/notifications.ts", {
    "@/lib/http": {
      request: async (url, init = {}) => {
        calls.push({ url, resolved: resolveRequestUrl(url), init });
        return { ok: true, data: { mocked: true } };
      },
    },
  });

  await api.getNotificationSettings();
  await api.updateNotificationSettings({ default_image_mode: "url", default_image_url: "https://example.com/a.jpg" });
  const fakeFile = new globalThis.File([new Uint8Array([0xff, 0xd8, 0xff])], "banner.jpg", { type: "image/jpeg" });
  await api.uploadDefaultNotificationImage(fakeFile);
  await api.deleteDefaultNotificationImage();
  await api.getNotificationChannelKinds();
  await api.listNotificationChannels();
  await api.createNotificationChannel({
    kind: "telegram",
    name: "My TG",
    enabled: true,
    interactive_enabled: true,
    categories: { categories: ["subscribe", "other"], plugin_ids: null },
    config: { bot_token: "123:abc", chat_id: "999" },
  });
  await api.updateNotificationChannel(
    "ch-1",
    {
      name: "My TG 2",
      config: {
        bot_token: "   ",
        custom_proxy_url: "",
        chat_id: "1000",
        use_default_image: true,
      },
    },
    ["bot_token", "custom_proxy_url"],
  );
  await api.deleteNotificationChannel("ch-1");
  await api.testNotificationChannel("ch-1", {
    config: { bot_token: "", chat_id: "1000" },
  });
  await api.issuePairingCode("ch-1");
  await api.listChannelBindings("ch-1");
  await api.deleteChannelBinding("ch-1", "bd-1");
  await api.startWeixinQrFlow({ kind: "weixin_ilink" });
  await api.getWeixinQrFlow("flow-1");
  await api.submitWeixinQrFlowInput("flow-1", "123456");
  await api.listNotificationDeliveries({
    channel_id: "ch-1",
    category: "transfer",
    status: "failed",
    limit: 20,
  });

  assert.equal(calls.length, 17);
  for (const call of calls) {
    assert.ok(
      call.resolved.startsWith("/api/v1/notifications/"),
      `Expected same-origin /api/v1/notifications/*, got ${call.resolved}`,
    );
    assert.equal(
      call.url.startsWith("/api/v1"),
      false,
      `Relative path must not duplicate /api/v1 prefix: ${call.url}`,
    );
  }

  const uploadCall = calls[2];
  assert.equal(uploadCall.init.method, "POST");
  assert.ok(uploadCall.init.body instanceof globalThis.FormData);

  const patchCall = calls[7];
  assert.equal(patchCall.init.method, "PATCH");
  const patchBody = JSON.parse(patchCall.init.body);
  assert.equal(Object.hasOwn(patchBody.config, "bot_token"), false, "Blank bot_token must be stripped");
  assert.equal(
    Object.hasOwn(patchBody.config, "custom_proxy_url"),
    false,
    "Blank custom_proxy_url must be stripped",
  );
  assert.equal(patchBody.config.chat_id, "1000");
  assert.equal(patchBody.config.use_default_image, true);

  const testCall = calls[9];
  const testBody = JSON.parse(testCall.init.body);
  assert.equal(testBody.config.chat_id, "1000");

  const deliveryCall = calls[16];
  assert.match(deliveryCall.resolved, /^\/api\/v1\/notifications\/deliveries\?/);
  const qs = new URLSearchParams(deliveryCall.resolved.split("?")[1]);
  assert.equal(qs.get("channel_id"), "ch-1");
  assert.equal(qs.get("category"), "transfer");
  assert.equal(qs.get("status"), "failed");
  assert.equal(qs.get("limit"), "20");
});

test("stripBlankSecretFields and updateNotificationChannel preserve explicit null secret clears", async () => {
  const calls = [];
  const api = loadTsModule("lib/api/notifications.ts", {
    "@/lib/http": {
      request: async (url, init = {}) => {
        calls.push({ url, init });
        return { ok: true, data: { mocked: true } };
      },
    },
  });

  // Omitted secretFieldKeys (falls back to KNOWN_SECRET_KEYS)
  const strippedDefault = api.stripBlankSecretFields({
    custom_proxy_url: null,
    callback_token: "",
    encoding_aes_key: "   ",
    bot_token: undefined,
    chat_id: "123",
  });
  assert.deepEqual(strippedDefault, {
    custom_proxy_url: null,
    chat_id: "123",
  });

  // Explicit secretFieldKeys containing a key set to null
  const strippedExplicit = api.stripBlankSecretFields(
    {
      custom_proxy_url: null,
      callback_token: "  ",
      encoding_aes_key: undefined,
      app_secret: "",
      chat_id: "456",
    },
    ["custom_proxy_url", "callback_token", "encoding_aes_key", "app_secret"],
  );
  assert.deepEqual(strippedExplicit, {
    custom_proxy_url: null,
    chat_id: "456",
  });

  await api.updateNotificationChannel("ch-clear", {
    config: {
      custom_proxy_url: null,
      callback_token: "",
      encoding_aes_key: "   ",
      bot_token: undefined,
    },
  });
  assert.equal(calls.length, 1);
  const body = JSON.parse(calls[0].init.body);
  assert.deepEqual(body.config, { custom_proxy_url: null });
});

test("all 7 notification categories exist and toggling other off works cleanly", () => {
  const api = loadTsModule("lib/api/notifications.ts", {
    "@/lib/http": { request: async () => ({ ok: true, data: {} }) },
  });

  const ids = api.NOTIFICATION_CATEGORIES.map((c) => c.id);
  assert.deepEqual(ids, [
    "subscribe",
    "download",
    "transfer",
    "library",
    "site",
    "plugin",
    "other",
  ]);

  const defaults = api.defaultCategorySubscription();
  assert.ok(defaults.categories.includes("subscribe"));
  assert.ok(defaults.categories.includes("other"));
  assert.equal(defaults.categories.includes("library"), false);

  const withoutOther = api.toggleNotificationCategory(defaults.categories, "other");
  assert.equal(withoutOther.includes("other"), false);
  assert.ok(withoutOther.includes("subscribe"));
  assert.equal(withoutOther.length, defaults.categories.length - 1);

  const withOtherAgain = api.toggleNotificationCategory(withoutOther, "other");
  assert.ok(withOtherAgain.includes("other"));
  assert.equal(
    withOtherAgain.filter((id) => id === "other").length,
    1,
    "Re-enabling must not duplicate category",
  );
});

test("qr-svg encodes valid local SVG with non-empty modules and zero external URLs", () => {
  const { renderQrSvg } = loadTsModule("components/settings/notifications/qr-svg.ts");
  const svg1 = renderQrSvg("https://liteapp.weixin.qq.com/q/7GiQu1?qrcode=0123456789abcdef");
  const svg2 = renderQrSvg("https://liteapp.weixin.qq.com/q/7GiQu1?qrcode=fedcba9876543210");

  const assertNoExternalUrls = (svg) => {
    const withoutXmlns = svg.replaceAll('xmlns="http://www.w3.org/2000/svg"', "");
    assert.doesNotMatch(withoutXmlns, /https?:\/\//i, "SVG output must not reference external URLs");
    assert.doesNotMatch(withoutXmlns, /<image\b|\bhref=|\bsrc=|qrserver/i);
  };

  assert.match(svg1, /^<svg\b[^>]*viewBox="0 0 \d+ \d+"[^>]*>[\s\S]*<\/svg>$/);
  assertNoExternalUrls(svg1);
  assert.match(svg1, /<path\b[^>]*d="M\d+/i, "SVG must contain rendered QR module path");
  assert.notEqual(svg1, svg2, "Different payloads must produce different QR SVGs");

  const longPayload =
    "https://liteapp.weixin.qq.com/q/7GiQu1?qrcode=" + "a1b2c3d4".repeat(16);
  const svgLong = renderQrSvg(longPayload);
  assert.match(svgLong, /^<svg\b[^>]*>[\s\S]*<\/svg>$/);
  assertNoExternalUrls(svgLong);
});

test("ChannelFormModal renders password hint, all 7 categories, and strips blank secrets on submit", async () => {
  let savedPayload = null;
  const mockModal = ({ open, children }) => (open ? React.createElement("div", { "data-modal": "true" }, children) : null);
  const mockDropdown = {
    Root: ({ children }) => React.createElement("div", { "data-dd": "root" }, children),
    Trigger: ({ children }) => children,
    Portal: ({ children }) => children,
    Content: ({ children }) => React.createElement("div", { "data-dd": "content" }, children),
    Item: ({ children, onSelect }) =>
      React.createElement("button", { type: "button", onClick: onSelect }, children),
  };
  const { ChannelFormModal } = loadTsModule(
    "components/settings/notifications/channel-form-modal.tsx",
    {
      "@radix-ui/react-dropdown-menu": mockDropdown,
      "@/components/copy-button": {
        CopyButton: (props) =>
          React.createElement("button", { type: "button", "data-copy": props.text }, props.label ?? "复制"),
      },
      "@/components/modal": { Modal: mockModal },
      "@/components/icons": {
        XIcon: () => null,
        CheckIcon: () => null,
        SendIcon: () => null,
        ChevronDownIcon: () => null,
      },
      "@/components/feedback": {
        useToast: () => ({ success: () => {}, error: () => {}, info: () => {} }),
      },
      "@/lib/http": { request: async () => ({ ok: true, data: {} }) },
    },
  );

  const descriptor = {
    kind: "telegram",
    display_name: "Telegram 机器人",
    description: "TG Bot",
    capabilities: {
      outbound: true,
      inbound: true,
      photo: true,
      interactive_buttons: true,
      binding_mode: "form_with_pairing",
    },
    fields: [
      {
        key: "bot_token",
        label: "Bot Token",
        secret: true,
        required: true,
        placeholder: null,
        help: null,
        kind: "password",
        options: [],
      },
      {
        key: "chat_id",
        label: "Chat ID",
        secret: false,
        required: false,
        placeholder: "123456",
        help: null,
        kind: "text",
        options: [],
      },
    ],
  };

  const editing = {
    id: "ch-1",
    kind: "telegram",
    name: "Admin TG",
    enabled: true,
    interactive_enabled: true,
    categories: {
      categories: ["subscribe", "download", "transfer", "site", "plugin", "other"],
      plugin_ids: null,
    },
    config: { has_bot_token: true, chat_id: "555" },
    owner_scope: "global",
    status: "active",
    last_error: null,
    revision: 1,
    binding_count: 1,
    created_at: 1,
    updated_at: 1,
  };

  let renderer;
  await act(async () => {
    renderer = create(
      React.createElement(ChannelFormModal, {
        open: true,
        kinds: [descriptor],
        editing,
        onClose: () => {},
        onSubmit: async (payload) => {
          savedPayload = payload;
        },
        onTest: async () => ({ ok: true, sent: true, outcome: "delivered" }),
      }),
    );
  });

  const text = JSON.stringify(renderer.toJSON());
  assert.match(text, /已配置，留空保持不变/);

  // Toggle "other" off
  const otherCheckbox = renderer.root.findByProps({ "data-category": "other" });
  assert.equal(otherCheckbox.props.checked, true);
  await act(async () => {
    otherCheckbox.props.onChange({ target: { checked: false } });
  });

  const submitBtn = renderer.root
    .findAllByType("button")
    .find((btn) =>
      btn.findAllByType("span").some((span) => span.children.join("").trim() === "保存"),
    );
  assert.ok(submitBtn, "Expected save button");
  await act(async () => {
    submitBtn.props.onClick();
  });

  assert.ok(savedPayload, "Expected onSubmit to be called");
  assert.equal(savedPayload.categories.categories.includes("other"), false);
  assert.equal(Object.hasOwn(savedPayload.config, "bot_token"), false);
  assert.equal(savedPayload.config.chat_id, "555");

  await act(async () => renderer.unmount());
});

test("QrBindingModal ignores late start resolution after close and reports QR encode errors", async () => {
  let resolveFlow;
  let boundCalls = 0;
  let shouldThrowQr = false;
  const mockModal = ({ open, children }) =>
    open ? React.createElement("div", { "data-modal": "true" }, children) : null;

  const { QrBindingModal } = loadTsModule(
    "components/settings/notifications/qr-binding-modal.tsx",
    {
      "@/components/modal": { Modal: mockModal },
      "@/components/icons": {
        CheckIcon: () => null,
        RefreshIcon: () => null,
        XIcon: () => null,
      },
      "@/lib/api/notifications": {
        startWeixinQrFlow: () =>
          new Promise((resolve) => {
            resolveFlow = resolve;
          }),
        getWeixinQrFlow: async () => ({
          flow_id: "f1",
          status: "pending",
          message: "等待扫码",
          qr_content: "https://example.com/qr",
          input_label: null,
          channel_id: null,
        }),
        submitWeixinQrFlowInput: async () => {
          throw new Error("unused");
        },
      },
      "./qr-svg": {
        renderQrSvg: () => {
          if (shouldThrowQr) throw new Error("too long");
          return '<svg viewBox="0 0 29 29"></svg>';
        },
      },
    },
  );

  let renderer;
  await act(async () => {
    renderer = create(
      React.createElement(QrBindingModal, {
        open: true,
        onClose: () => {},
        onBound: () => {
          boundCalls += 1;
        },
      }),
    );
  });

  // Close before startWeixinQrFlow resolves; late result must be ignored.
  await act(async () => {
    renderer.update(
      React.createElement(QrBindingModal, {
        open: false,
        onClose: () => {},
        onBound: () => {
          boundCalls += 1;
        },
      }),
    );
  });
  await act(async () => {
    resolveFlow({
      flow_id: "stale",
      status: "confirmed",
      message: "已绑定",
      qr_content: "stale",
      input_label: null,
      channel_id: "ch-stale",
    });
  });
  assert.equal(boundCalls, 0);

  // Re-open with failing QR encoder; inline error must be shown.
  shouldThrowQr = true;
  await act(async () => {
    renderer.update(
      React.createElement(QrBindingModal, {
        open: true,
        onClose: () => {},
        onBound: () => {},
      }),
    );
  });
  await act(async () => {
    resolveFlow({
      flow_id: "f-err",
      status: "pending",
      message: "请扫码",
      qr_content: "x".repeat(400),
      input_label: null,
      channel_id: null,
    });
  });
  assert.match(JSON.stringify(renderer.toJSON()), /二维码生成失败/);
  await act(async () => renderer.unmount());
});

test("PairingCodeModal skips pairing for wecom_app and reports new bindings via ref outside state updater", async () => {
  let issueCalls = 0;
  let bindings = [];
  let changedCalls = 0;
  let successToasts = 0;
  const mockModal = ({ open, children }) =>
    open ? React.createElement("div", { "data-modal": "true" }, children) : null;

  const { PairingCodeModal } = loadTsModule(
    "components/settings/notifications/pairing-code-modal.tsx",
    {
      "@/components/modal": { Modal: mockModal },
      "@/components/icons": {
        CopyIcon: () => null,
        RefreshIcon: () => null,
        TrashIcon: () => null,
        XIcon: () => null,
      },
      "@/components/feedback": {
        useToast: () => ({
          success: () => {
            successToasts += 1;
          },
          error: () => {},
          info: () => {},
        }),
      },
      "@/lib/api/notifications": {
        issuePairingCode: async () => {
          issueCalls += 1;
          return {
            channel_id: "ch-tg",
            user_id: "u1",
            code: "123456",
            expires_at_ms: Date.now() + 60_000,
            max_attempts: 5,
          };
        },
        listChannelBindings: async () => bindings,
        deleteChannelBinding: async () => ({ deleted: true }),
      },
    },
  );

  const wecomAppChannel = {
    id: "ch-wecom",
    kind: "wecom_app",
    name: "WeCom App",
  };
  let renderer;
  await act(async () => {
    renderer = create(
      React.createElement(PairingCodeModal, {
        open: true,
        channel: wecomAppChannel,
        supportsPairing: false,
        onClose: () => {},
        onChanged: () => {
          changedCalls += 1;
        },
      }),
    );
  });
  assert.equal(issueCalls, 0);
  assert.equal(changedCalls, 0);
  await act(async () => renderer.unmount());

  // Fake timers to verify polling detects new binding outside updater and fires once.
  const origSetInterval = globalThis.setInterval;
  const origClearInterval = globalThis.clearInterval;
  let intervalCb = null;
  let pollIntervalCreations = 0;
  globalThis.setInterval = (cb, ms) => {
    if (ms === 3000) {
      pollIntervalCreations += 1;
      intervalCb = cb;
      return 1;
    }
    return 2;
  };
  globalThis.clearInterval = () => {};
  try {
    bindings = [];
    changedCalls = 0;
    successToasts = 0;
    const tgChannel = { id: "ch-tg", kind: "telegram", name: "TG" };
    await act(async () => {
      renderer = create(
        React.createElement(PairingCodeModal, {
          open: true,
          channel: tgChannel,
          supportsPairing: true,
          onClose: () => {},
          onChanged: () => {
            changedCalls += 1;
          },
        }),
      );
    });
    assert.equal(issueCalls, 1);
    assert.equal(pollIntervalCreations, 1);

    // Parent re-render with a fresh inline onChanged must NOT reset polling interval.
    await act(async () => {
      renderer.update(
        React.createElement(PairingCodeModal, {
          open: true,
          channel: tgChannel,
          supportsPairing: true,
          onClose: () => {},
          onChanged: () => {
            changedCalls += 1;
          },
        }),
      );
    });
    assert.equal(pollIntervalCreations, 1);

    bindings = [
      {
        id: "b1",
        channel_id: "ch-tg",
        user_id: "u1",
        platform_user_id: "p1",
        platform_chat_id: "c1",
        platform_thread_id: null,
        display_name: "Alice",
        receive_notifications: true,
        allow_interaction: true,
        created_at: 1,
        updated_at: 1,
      },
    ];
    await act(async () => {
      intervalCb();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.equal(changedCalls, 1);
    assert.equal(successToasts, 1);
    await act(async () => renderer.unmount());
  } finally {
    globalThis.setInterval = origSetInterval;
    globalThis.clearInterval = origClearInterval;
  }
});

test("QrBindingModal uses chained setTimeout, tolerates 3 transient poll failures, and shows retry on error", async () => {
  const origSetTimeout = globalThis.setTimeout;
  const origClearTimeout = globalThis.clearTimeout;
  const origSetInterval = globalThis.setInterval;
  const scheduled = [];
  let intervalCalls = 0;
  let pollAttempt = 0;
  globalThis.setInterval = () => {
    intervalCalls += 1;
    return 99;
  };
  globalThis.setTimeout = (cb, ms) => {
    const id = scheduled.length + 1;
    scheduled.push({ id, cb, ms, cleared: false });
    return id;
  };
  globalThis.clearTimeout = (id) => {
    const entry = scheduled.find((item) => item.id === id);
    if (entry) entry.cleared = true;
  };

  const mockModal = ({ open, children }) =>
    open ? React.createElement("div", { "data-modal": "true" }, children) : null;

  const { QrBindingModal } = loadTsModule(
    "components/settings/notifications/qr-binding-modal.tsx",
    {
      "@/components/modal": { Modal: mockModal },
      "@/components/icons": {
        CheckIcon: () => null,
        RefreshIcon: () => null,
        XIcon: () => null,
      },
      "@/lib/api/notifications": {
        startWeixinQrFlow: async () => ({
          flow_id: "f-retry",
          status: "pending",
          message: "等待扫码",
          qr_content: "https://example.com/qr",
          input_label: null,
          channel_id: null,
        }),
        getWeixinQrFlow: async () => {
          pollAttempt += 1;
          throw new Error(`network down #${pollAttempt}`);
        },
        submitWeixinQrFlowInput: async () => {
          throw new Error("unused");
        },
      },
      "./qr-svg": {
        renderQrSvg: () => '<svg viewBox="0 0 29 29"></svg>',
      },
    },
  );

  try {
    let renderer;
    await act(async () => {
      renderer = create(
        React.createElement(QrBindingModal, {
          open: true,
          onClose: () => {},
          onBound: () => {},
        }),
      );
      await Promise.resolve();
      await Promise.resolve();
    });

    assert.equal(intervalCalls, 0, "QrBindingModal must use chained setTimeout, not setInterval");
    assert.equal(scheduled.filter((t) => !t.cleared).length, 1);

    // Failures 1 and 2 must keep polling alive.
    for (let i = 1; i <= 2; i += 1) {
      const nextTimer = scheduled.find((t) => !t.cleared);
      assert.ok(nextTimer, `expected scheduled poll timer before failure ${i}`);
      nextTimer.cleared = true;
      await act(async () => {
        nextTimer.cb();
        await Promise.resolve();
        await Promise.resolve();
      });
      assert.equal(pollAttempt, i);
      assert.equal(
        scheduled.filter((t) => !t.cleared).length,
        1,
        `expected polling to continue after transient failure ${i}`,
      );
    }

    // Failure 3 stops polling and shows retry button alongside error.
    const thirdTimer = scheduled.find((t) => !t.cleared);
    assert.ok(thirdTimer);
    thirdTimer.cleared = true;
    await act(async () => {
      thirdTimer.cb();
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.equal(pollAttempt, 3);
    assert.equal(scheduled.filter((t) => !t.cleared).length, 0);
    const json = JSON.stringify(renderer.toJSON());
    assert.match(json, /network down #3/);
    assert.match(json, /重新获取二维码/);

    await act(async () => renderer.unmount());
  } finally {
    globalThis.setTimeout = origSetTimeout;
    globalThis.clearTimeout = origClearTimeout;
    globalThis.setInterval = origSetInterval;
  }
});

test("ChannelFormModal guards handleTest against close/reopen and clears optional secrets with null", async () => {
  let resolveTest;
  let savedPayload = null;
  let savedSecretKeys = null;
  let toastSuccess = 0;
  const mockModal = ({ open, children }) =>
    open ? React.createElement("div", { "data-modal": "true" }, children) : null;

  const mockDropdown = {
    Root: ({ children }) => React.createElement("div", { "data-dd": "root" }, children),
    Trigger: ({ children }) => children,
    Portal: ({ children }) => children,
    Content: ({ children }) => React.createElement("div", { "data-dd": "content" }, children),
    Item: ({ children, onSelect }) =>
      React.createElement("button", { type: "button", onClick: onSelect }, children),
  };
  const { ChannelFormModal } = loadTsModule(
    "components/settings/notifications/channel-form-modal.tsx",
    {
      "@radix-ui/react-dropdown-menu": mockDropdown,
      "@/components/copy-button": {
        CopyButton: (props) =>
          React.createElement("button", { type: "button", "data-copy": props.text }, props.label ?? "复制"),
      },
      "@/components/modal": { Modal: mockModal },
      "@/components/icons": {
        XIcon: () => null,
        CheckIcon: () => null,
        SendIcon: () => null,
        ChevronDownIcon: () => null,
      },
      "@/components/feedback": {
        useToast: () => ({
          success: () => {
            toastSuccess += 1;
          },
          error: () => {},
          info: () => {},
        }),
      },
      "@/lib/http": { request: async () => ({ ok: true, data: {} }) },
    },
  );

  const descriptor = {
    kind: "wecom_app",
    display_name: "企业微信自建应用",
    description: "WeCom",
    capabilities: {
      outbound: true,
      inbound: true,
      photo: true,
      interactive_buttons: false,
      binding_mode: "form_with_pairing",
    },
    fields: [
      { key: "app_secret", label: "App Secret", secret: true, required: true, placeholder: null, help: null, kind: "password", options: [] },
      { key: "custom_proxy_url", label: "自定义代理", secret: true, required: false, placeholder: null, help: null, kind: "password", options: [] },
      { key: "callback_token", label: "回调 Token", secret: true, required: false, placeholder: null, help: null, kind: "password", options: [] },
      { key: "encoding_aes_key", label: "EncodingAESKey", secret: true, required: false, placeholder: null, help: null, kind: "password", options: [] },
    ],
  };

  const editing = {
    id: "ch-wc",
    kind: "wecom_app",
    name: "WC",
    enabled: true,
    interactive_enabled: true,
    categories: { categories: ["subscribe"], plugin_ids: null },
    config: {
      has_app_secret: true,
      has_custom_proxy_url: true,
      has_callback_token: true,
      has_encoding_aes_key: true,
    },
    owner_scope: "global",
    status: "active",
    last_error: null,
    revision: 1,
    binding_count: 0,
    created_at: 1,
    updated_at: 1,
  };

  let renderer;
  await act(async () => {
    renderer = create(
      React.createElement(ChannelFormModal, {
        open: true,
        kinds: [descriptor],
        editing,
        onClose: () => {},
        onSubmit: async (payload, keys) => {
          savedPayload = payload;
          savedSecretKeys = keys;
        },
        onTest: () =>
          new Promise((resolve) => {
            resolveTest = resolve;
          }),
      }),
    );
  });

  // Trigger test, then close before it resolves -> late response must not toast or set status.
  const testBtn = renderer.root
    .findAllByType("button")
    .find((btn) =>
      btn.findAllByType("span").some((span) => span.children.join("").includes("测试发送")),
    );
  assert.ok(testBtn);
  await act(async () => {
    testBtn.props.onClick();
  });
  await act(async () => {
    renderer.update(
      React.createElement(ChannelFormModal, {
        open: false,
        kinds: [descriptor],
        editing,
        onClose: () => {},
        onSubmit: async () => {},
        onTest: async () => ({ ok: true, sent: true, outcome: "delivered" }),
      }),
    );
  });
  await act(async () => {
    resolveTest({ ok: true, sent: true, outcome: "delivered" });
    await Promise.resolve();
  });
  assert.equal(toastSuccess, 0, "stale test response after close must not fire toast");

  // Re-open, clear optional secrets via "清除已保存值", and submit -> payload must send null.
  await act(async () => {
    renderer.update(
      React.createElement(ChannelFormModal, {
        open: true,
        kinds: [descriptor],
        editing,
        onClose: () => {},
        onSubmit: async (payload, keys) => {
          savedPayload = payload;
          savedSecretKeys = keys;
        },
        onTest: async () => ({ ok: true, sent: true, outcome: "delivered" }),
      }),
    );
  });

  const clearButtons = renderer.root
    .findAllByType("button")
    .filter((btn) => btn.children.join("").includes("清除已保存值"));
  assert.equal(clearButtons.length, 3, "expected clear controls for 3 optional secret fields");
  for (const btn of clearButtons) {
    await act(async () => {
      btn.props.onClick();
    });
  }

  const saveBtn = renderer.root
    .findAllByType("button")
    .find((btn) =>
      btn.findAllByType("span").some((span) => span.children.join("").trim() === "保存"),
    );
  await act(async () => {
    saveBtn.props.onClick();
  });
  assert.ok(savedPayload);
  assert.equal(savedPayload.config.custom_proxy_url, null);
  assert.equal(savedPayload.config.callback_token, null);
  assert.equal(savedPayload.config.encoding_aes_key, null);
  assert.equal(Object.hasOwn(savedPayload.config, "app_secret"), false);
  assert.equal(savedSecretKeys.includes("custom_proxy_url"), false);
  assert.equal(savedSecretKeys.includes("callback_token"), false);
  assert.equal(savedSecretKeys.includes("encoding_aes_key"), false);
  assert.equal(savedSecretKeys.includes("app_secret"), true);

  await act(async () => renderer.unmount());
});

test("DefaultImageCard validates empty URL input on mode click and keeps preview on delete failure", async () => {
  let focused = false;
  const origCreateObj = URL.createObjectURL;
  const origRevokeObj = URL.revokeObjectURL;
  URL.createObjectURL = () => "blob:test-preview";
  URL.revokeObjectURL = () => {};
  const { DefaultImageCard } = loadTsModule(
    "components/settings/notifications/default-image-card.tsx",
    {
      "@/components/icons": { PhotoIcon: () => null, TrashIcon: () => null },
    },
  );
  try {
    let renderer;
    await act(async () => {
      renderer = create(
        React.createElement(DefaultImageCard, {
          settings: {
            default_image_mode: "upload",
            default_image_url: null,
            has_uploaded_image: true,
          },
          busy: false,
          onSave: async () => {},
          onUpload: async () => {},
          onDeleteUpload: async () => {
            throw new Error("delete failed");
          },
        }),
        {
          createNodeMock: (el) => {
            if (el.type === "input" && el.props.type === "url") {
              return { focus: () => { focused = true; } };
            }
            return {};
          },
        },
      );
    });

    // Click "远程 URL" with empty URL -> shows error and focuses URL input.
    const urlModeBtn = renderer.root
      .findAllByType("button")
      .find((btn) =>
        btn.findAllByType("span").some((span) => span.children.join("").trim() === "远程 URL"),
      );
    assert.ok(urlModeBtn);
    await act(async () => {
      urlModeBtn.props.onClick();
    });
    assert.equal(focused, true, "expected URL input to be focused");
    assert.match(JSON.stringify(renderer.toJSON()), /请先填写远程图片 URL/);

    // Upload a file to populate localPreview, then fail deletion -> localPreview must stay.
    const fileInput = renderer.root.findByProps({ type: "file" });
    await act(async () => {
      await fileInput.props.onChange({
        target: {
          files: [{ type: "image/jpeg", size: 128 }],
          value: "a.jpg",
        },
      });
    });
    assert.match(JSON.stringify(renderer.toJSON()), /blob:test-preview/);

    const removeBtn = renderer.root
      .findAllByType("button")
      .find((btn) =>
        btn.findAllByType("span").some((span) => span.children.join("").includes("移除已上传图片")),
      );
    assert.ok(removeBtn);
    await act(async () => {
      await removeBtn.props.onClick();
    });
    assert.match(JSON.stringify(renderer.toJSON()), /blob:test-preview/);

    await act(async () => renderer.unmount());
  } finally {
    URL.createObjectURL = origCreateObj;
    URL.revokeObjectURL = origRevokeObj;
  }
});

test("NotificationsSection resets deleted channel filter, guards stale logs, blocks double toggle, and rethrows delete image", async () => {
  let resolveFirstLogs;
  let resolveSecondLogs;
  let logsCall = 0;
  let toggleCalls = 0;
  let resolveToggle;
  const toasts = [];
  const stableToast = {
    success: (m) => toasts.push({ k: "ok", m }),
    error: (m) => toasts.push({ k: "err", m }),
    info: (m) => toasts.push({ k: "info", m }),
  };
  const stableConfirm = async () => true;
  let deleteImageFn;

  const { NotificationsSection } = loadTsModule(
    "components/settings/notifications/notifications-section.tsx",
    {
      "@/components/copy-button": {
        CopyButton: () => null,
      },
      "@/components/feedback": {
        useToast: () => stableToast,
        useConfirm: () => stableConfirm,
      },
      "@/components/icons": {
        BellIcon: () => null,
        ChatIcon: () => null,
        PencilIcon: () => null,
        PlusIcon: () => null,
        SendIcon: () => null,
        TrashIcon: () => null,
      },
      "@/lib/api/notifications": {
        CATEGORY_LABEL_MAP: { subscribe: "订阅" },
        buildWecomWebhookUrl: (id) => `/api/v1/notifications/webhooks/wecom/${id}`,
        getNotificationSettings: async () => ({
          default_image_mode: "upload",
          default_image_url: null,
          has_uploaded_image: true,
        }),
        getNotificationChannelKinds: async () => ({
          kinds: [
            {
              kind: "telegram",
              display_name: "TG",
              description: "TG",
              capabilities: {
                outbound: true,
                inbound: true,
                photo: true,
                interactive_buttons: true,
                binding_mode: "form_with_pairing",
              },
              fields: [],
            },
          ],
          categories: [],
        }),
        listNotificationChannels: async () => [
          {
            id: "ch-1",
            kind: "telegram",
            name: "TG1",
            enabled: true,
            interactive_enabled: true,
            categories: { categories: ["subscribe"], plugin_ids: null },
            config: {},
            owner_scope: "global",
            status: "active",
            last_error: null,
            revision: 1,
            binding_count: 0,
            created_at: 1,
            updated_at: 1,
          },
        ],
        listNotificationDeliveries: (filter) => {
          logsCall += 1;
          if (logsCall === 1) {
            return new Promise((resolve) => {
              resolveFirstLogs = resolve;
            });
          }
          if (logsCall === 2) {
            return new Promise((resolve) => {
              resolveSecondLogs = resolve;
            });
          }
          return Promise.resolve([{ id: `log-for-${filter.channel_id ?? "all"}` }]);
        },
        updateNotificationChannel: () => {
          toggleCalls += 1;
          return new Promise((resolve) => {
            resolveToggle = resolve;
          });
        },
        deleteNotificationChannel: async () => ({ deleted: true }),
        deleteDefaultNotificationImage: async () => {
          throw new Error("boom");
        },
        createNotificationChannel: async () => ({}),
        testNotificationChannel: async () => ({ ok: true, sent: true, outcome: "delivered" }),
        updateNotificationSettings: async () => ({}),
        uploadDefaultNotificationImage: async () => ({}),
      },
      "./channel-form-modal": {
        ChannelFormModal: () => null,
        buildWecomWebhookUrl: (id) => `/api/v1/notifications/webhooks/wecom/${id}`,
      },
      "./default-image-card": {
        DefaultImageCard: (props) => {
          deleteImageFn = props.onDeleteUpload;
          return null;
        },
      },
      "./delivery-logs-panel": {
        DeliveryLogsPanel: (props) =>
          React.createElement("div", {
            "data-logs": JSON.stringify(props.logs),
            "data-filter": JSON.stringify(props.filter),
            onFilter: props.onFilterChange,
          }),
      },
      "./pairing-code-modal": { PairingCodeModal: () => null },
      "./qr-binding-modal": { QrBindingModal: () => null },
    },
  );

  let renderer;
  await act(async () => {
    renderer = create(React.createElement(NotificationsSection));
    await Promise.resolve();
    await Promise.resolve();
  });

  // Trigger second logs fetch before first finishes; stale first must NOT overwrite second.
  const panel = renderer.root.findByProps({ "data-logs": "[]" });
  await act(async () => {
    panel.props.onFilter({ channel_id: "ch-1", limit: 50 });
  });
  await act(async () => {
    resolveSecondLogs([{ id: "fresh" }]);
    await Promise.resolve();
  });
  await act(async () => {
    resolveFirstLogs([{ id: "stale" }]);
    await Promise.resolve();
  });
  assert.match(panel.props["data-logs"], /fresh/);
  assert.doesNotMatch(panel.props["data-logs"], /stale/);

  // Double toggle while request is in flight sends only 1 PATCH.
  const checkbox = renderer.root.findByProps({ type: "checkbox" });
  await act(async () => {
    checkbox.props.onChange();
    checkbox.props.onChange();
  });
  assert.equal(toggleCalls, 1);
  await act(async () => {
    resolveToggle({
      id: "ch-1",
      kind: "telegram",
      name: "TG1",
      enabled: false,
      interactive_enabled: true,
      categories: { categories: ["subscribe"], plugin_ids: null },
      config: {},
      owner_scope: "global",
      status: "active",
      last_error: null,
      revision: 2,
      binding_count: 0,
      created_at: 1,
      updated_at: 2,
    });
    await Promise.resolve();
  });

  // Deleting the currently filtered channel resets logFilter.channel_id.
  const delBtn = renderer.root
    .findAllByType("button")
    .find((btn) =>
      btn.findAllByType("span").some((span) => span.children.join("").trim() === "删除"),
    );
  await act(async () => {
    delBtn.props.onClick();
    await Promise.resolve();
    await Promise.resolve();
  });
  assert.equal(JSON.parse(panel.props["data-filter"]).channel_id, undefined);

  // handleDeleteImage must rethrow so DefaultImageCard preserves localPreview.
  await assert.rejects(() => deleteImageFn(), /boom/);

  await act(async () => renderer.unmount());
});

test("PairingCodeModal ticks countdown every 1000ms independent of 3000ms binding poll", async () => {
  const origSetInterval = globalThis.setInterval;
  const origClearInterval = globalThis.clearInterval;
  const intervals = [];
  globalThis.setInterval = (cb, ms) => {
    intervals.push({ cb, ms });
    return intervals.length;
  };
  globalThis.clearInterval = () => {};

  const mockModal = ({ open, children }) =>
    open ? React.createElement("div", { "data-modal": "true" }, children) : null;
  const { PairingCodeModal } = loadTsModule(
    "components/settings/notifications/pairing-code-modal.tsx",
    {
      "@/components/modal": { Modal: mockModal },
      "@/components/icons": {
        CopyIcon: () => null,
        RefreshIcon: () => null,
        TrashIcon: () => null,
        XIcon: () => null,
      },
      "@/components/feedback": {
        useToast: () => ({ success: () => {}, error: () => {}, info: () => {} }),
      },
      "@/lib/api/notifications": {
        issuePairingCode: async () => ({
          channel_id: "ch-tg",
          user_id: "u1",
          code: "123456",
          expires_at_ms: Date.now() + 60_000,
          max_attempts: 5,
        }),
        listChannelBindings: async () => [],
        deleteChannelBinding: async () => ({ deleted: true }),
      },
    },
  );
  try {
    let renderer;
    await act(async () => {
      renderer = create(
        React.createElement(PairingCodeModal, {
          open: true,
          channel: { id: "ch-tg", kind: "telegram", name: "TG" },
          supportsPairing: true,
          onClose: () => {},
          onChanged: () => {},
        }),
      );
      await Promise.resolve();
      await Promise.resolve();
    });
    assert.ok(
      intervals.some((i) => i.ms === 1000),
      `expected 1000ms countdown interval, got ${intervals.map((i) => i.ms)}`,
    );
    assert.ok(
      intervals.some((i) => i.ms === 3000),
      `expected 3000ms binding poll interval, got ${intervals.map((i) => i.ms)}`,
    );
    await act(async () => renderer.unmount());
  } finally {
    globalThis.setInterval = origSetInterval;
    globalThis.clearInterval = origClearInterval;
  }
});

test("DeliveryLogsPanel replaces native selects with FilterMenu glass dropdowns", async () => {
  const captured = [];
  let latestFilter = null;
  const { DeliveryLogsPanel } = loadTsModule(
    "components/settings/notifications/delivery-logs-panel.tsx",
    {
      "@/lib/http": { request: async () => ({ ok: true, data: {} }) },
      "@/components/icons": {
        RefreshIcon: () => null,
      },
      "@/components/filter-menu": {
        FilterMenu: (props) => {
          captured.push(props);
          return React.createElement(
            "button",
            {
              type: "button",
              "data-filter-menu": props.ariaLabel,
              onClick: () => props.onChange(props.options[1]?.value ?? ""),
            },
            props.label,
          );
        },
      },
    },
  );

  let renderer;
  await act(async () => {
    renderer = create(
      React.createElement(DeliveryLogsPanel, {
        logs: [],
        channels: [
          {
            id: "ch-1",
            kind: "telegram",
            name: "Admin TG",
            enabled: true,
            interactive_enabled: true,
            categories: { categories: ["subscribe"], plugin_ids: null },
            config: {},
            owner_scope: "global",
            status: "active",
            last_error: null,
            revision: 1,
            binding_count: 0,
            created_at: 1,
            updated_at: 1,
          },
        ],
        filter: { limit: 50 },
        loading: false,
        onFilterChange: (next) => {
          latestFilter = next;
        },
        onRefresh: () => {},
      }),
    );
  });

  assert.equal(renderer.root.findAllByType("select").length, 0, "must not render native <select>");
  assert.equal(captured.length, 3, "expected 3 FilterMenu controls");
  await act(async () => {
    renderer.root.findByProps({ "data-filter-menu": "按渠道筛选投递记录" }).props.onClick();
  });
  assert.equal(latestFilter?.channel_id, "ch-1");
  await act(async () => renderer.unmount());
});

test("ChannelFormModal uses glass dropdown instead of native select and renders WeCom callback URL copy", async () => {
  const mockModal = ({ open, children }) =>
    open ? React.createElement("div", { "data-modal": "true" }, children) : null;
  const mockDropdown = {
    Root: ({ children }) => React.createElement("div", { "data-dd": "root" }, children),
    Trigger: ({ children }) => children,
    Portal: ({ children }) => children,
    Content: ({ children }) => React.createElement("div", { "data-dd": "content" }, children),
    Item: ({ children, onSelect }) =>
      React.createElement("button", { type: "button", onClick: onSelect }, children),
  };
  let copiedUrl = null;
  const { ChannelFormModal } = loadTsModule(
    "components/settings/notifications/channel-form-modal.tsx",
    {
      "@radix-ui/react-dropdown-menu": mockDropdown,
      "@/components/modal": { Modal: mockModal },
      "@/components/copy-button": {
        CopyButton: (props) => {
          copiedUrl = props.text;
          return React.createElement("button", { type: "button", "data-copy": props.text }, props.label ?? "复制");
        },
      },
      "@/components/icons": {
        XIcon: () => null,
        CheckIcon: () => null,
        SendIcon: () => null,
        ChevronDownIcon: () => null,
      },
      "@/components/feedback": {
        useToast: () => ({ success: () => {}, error: () => {}, info: () => {} }),
      },
      "@/lib/http": { request: async () => ({ ok: true, data: {} }) },
    },
  );

  const descriptor = {
    kind: "wecom_app",
    display_name: "企业微信 · 自建应用",
    description: "WeCom",
    capabilities: {
      outbound: true,
      inbound: true,
      photo: true,
      interactive_buttons: false,
      binding_mode: "form_with_pairing",
    },
    fields: [
      {
        key: "proxy_mode",
        label: "代理模式",
        secret: false,
        required: false,
        placeholder: null,
        help: null,
        kind: "select",
        options: [
          { value: "system", label: "跟随系统" },
          { value: "direct", label: "直连" },
        ],
      },
    ],
  };
  const editing = {
    id: "wc-123",
    kind: "wecom_app",
    name: "WC",
    enabled: true,
    interactive_enabled: true,
    categories: { categories: ["subscribe"], plugin_ids: null },
    config: { proxy_mode: "direct" },
    owner_scope: "global",
    status: "active",
    last_error: null,
    revision: 1,
    binding_count: 0,
    created_at: 1,
    updated_at: 1,
  };

  let renderer;
  await act(async () => {
    renderer = create(
      React.createElement(ChannelFormModal, {
        open: true,
        kinds: [descriptor],
        editing,
        onClose: () => {},
        onSubmit: async () => {},
      }),
    );
  });

  assert.equal(renderer.root.findAllByType("select").length, 0, "must not render native <select>");
  assert.ok(copiedUrl && copiedUrl.endsWith("/api/v1/notifications/webhooks/wecom/wc-123"), `unexpected webhook url: ${copiedUrl}`);
  await act(async () => renderer.unmount());
});
