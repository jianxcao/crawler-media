import assert from "node:assert/strict";
import { existsSync, readFileSync, statSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import React, { act } from "react";
import { create } from "react-test-renderer";
import ts from "typescript";

import * as libraryFilePages from "../lib/library-file-pages.ts";
import * as chapterFrames from "../lib/chapter-frame-task.ts";
import * as itemProbe from "../lib/library-item-probe.ts";
import * as playLinks from "../lib/player/play-links.ts";
import * as activeTarget from "../lib/player/active-target.ts";
import * as format from "../lib/format.ts";
import * as timeline from "../lib/player/timeline.ts";

const require = createRequire(import.meta.url);
globalThis.IS_REACT_ACT_ENVIRONMENT = true;

function loadTsModule(relativePath, overrides = {}) {
  const cache = new Map();
  const mocks = {
    "@/lib/env": {
      publicEnv: { apiBaseUrl: "/api/v1", appName: "Crawler Media" },
    },
    "@/lib/http": {
      request: async () => ({ data: null }),
      resolveRequestUrl: (p) => p,
    },
    ...overrides,
  };

  function resolveLocal(specifier, parentUrl) {
    let targetUrl = null;
    if (specifier.startsWith("@/")) {
      targetUrl = new URL(`../${specifier.slice(2)}`, import.meta.url);
    } else if (specifier.startsWith("./") || specifier.startsWith("../")) {
      targetUrl = new URL(specifier, parentUrl);
    }
    if (!targetUrl) return null;
    for (const suffix of ["", ".tsx", ".ts", "/index.tsx", "/index.ts"]) {
      const candidate = new URL(`${targetUrl.href}${suffix}`);
      if (existsSync(candidate) && statSync(candidate).isFile()) return candidate;
    }
    return null;
  }

  function loadUrl(fileUrl) {
    if (cache.has(fileUrl.href)) return cache.get(fileUrl.href).exports;
    const mod = { exports: {} };
    cache.set(fileUrl.href, mod);
    const source = readFileSync(fileUrl, "utf8");
    const compiled = ts.transpileModule(source, {
      compilerOptions: {
        module: ts.ModuleKind.CommonJS,
        esModuleInterop: true,
        jsx: ts.JsxEmit.ReactJSX,
        target: ts.ScriptTarget.ES2022,
      },
    }).outputText;
    new Function("require", "module", "exports", compiled)(
      (name) => {
        if (name in mocks) return mocks[name];
        const local = resolveLocal(name, fileUrl);
        if (local) return loadUrl(local);
        return require(name);
      },
      mod,
      mod.exports,
    );
    return mod.exports;
  }

  return loadUrl(new URL(relativePath, import.meta.url));
}

function collectText(node) {
  if (node == null || typeof node === "boolean") return "";
  if (typeof node === "string" || typeof node === "number") return String(node);
  if (Array.isArray(node)) return node.map(collectText).join("");
  return collectText(node.children);
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

test("API client serializes Movie/TV markers and file_id fingerprint cancel per contract", async () => {
  const requests = [];
  const chaptersApi = loadTsModule("../lib/api/libraries/chapters.ts", {
    "@/lib/http": {
      request: async (path, options = {}) => {
        requests.push({
          path,
          method: options.method ?? "GET",
          body: options.body ? JSON.parse(options.body) : undefined,
        });
        return { ok: true, data: { deleted: true } };
      },
    },
  });
  const probeApi = loadTsModule("../lib/api/probe.ts", {
    "@/lib/http": {
      request: async (path, options = {}) => {
        requests.push({
          path,
          method: options.method ?? "GET",
          body: options.body ? JSON.parse(options.body) : undefined,
        });
        return { data: { cancelled_units: 1, aborted_running: 1 } };
      },
    },
  });

  await chaptersApi.fetchSeasonMarkers("lib-1", "movie-1", null);
  await chaptersApi.fetchSeasonMarkers("lib-1", "tv-1", 0);
  await chaptersApi.deleteManualMarker("lib-1", "movie-1", {
    file_id: "f-movie",
    file_version: "1:sv-movie",
  });
  await chaptersApi.deleteManualMarker("lib-1", "tv-1", {
    file_id: "f-tv",
    file_version: "2:sv-tv",
    season: 0,
    episode: 2,
  });
  await probeApi.cancelFingerprintQueue({ media_id: "tv-1", file_id: "f-tv", include_running: true });

  assert.equal(requests[0].path, "/libraries/lib-1/items/movie-1/markers");
  assert.equal(requests[1].path, "/libraries/lib-1/items/tv-1/markers?season=0");
  assert.equal(
    requests[2].path,
    "/libraries/lib-1/items/movie-1/markers?file_id=f-movie&file_version=1%3Asv-movie",
  );
  assert.equal(
    requests[3].path,
    "/libraries/lib-1/items/tv-1/markers?file_id=f-tv&file_version=2%3Asv-tv&season=0&episode=2",
  );
  assert.deepEqual(requests[4], {
    path: "/probe/fingerprint/cancel",
    method: "POST",
    body: { media_id: "tv-1", file_id: "f-tv", include_running: true },
  });
});

test("FingerprintSettingsCard controls standalone workers, shows honest pause badges, retries load failure, and polls active queue", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  const calls = [];
  let loadAttempt = 0;
  let statusIndex = 0;
  const statuses = [
    {
      paused: false,
      background_paused: true,
      remote_reads_paused: false,
      workers: 1,
      active_workers: 1,
      queued_fingerprint: 2,
      running_fingerprint: 1,
      queued_analysis: 0,
    },
    {
      paused: false,
      background_paused: false,
      remote_reads_paused: true,
      workers: 1,
      active_workers: 0,
      queued_fingerprint: 0,
      running_fingerprint: 0,
      queued_analysis: 0,
    },
  ];

  const { FingerprintSettingsCard } = loadTsModule(
    "../components/fingerprint-settings-card.tsx",
    {
      "@/lib/api/probe": {
        getFingerprintSettings: async () => {
          loadAttempt += 1;
          if (loadAttempt === 1) throw new Error("连接超时");
          return { workers: 1, paused: false };
        },
        patchFingerprintWorkers: async (workers) => {
          calls.push(["patchWorkers", workers]);
          return { workers, paused: false };
        },
        saveFingerprintSettings: async (next) => {
          calls.push(["saveSettings", next]);
          return next;
        },
        getFingerprintQueueStatus: async () => {
          calls.push(["getStatus"]);
          const item = statuses[Math.min(statusIndex, statuses.length - 1)];
          statusIndex += 1;
          return item;
        },
        pauseFingerprintQueue: async () => {
          calls.push(["pause"]);
          return { ...statuses[0], paused: true, active_workers: 0, running_fingerprint: 0 };
        },
        resumeFingerprintQueue: async () => {
          calls.push(["resume"]);
          return statuses[0];
        },
        cancelFingerprintQueue: async (opts) => {
          calls.push(["cancel", opts]);
          return { cancelled_units: 2, aborted_running: 1 };
        },
      },
    },
  );

  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(React.createElement(FingerprintSettingsCard));
  });

  assert.match(collectText(renderer.toJSON()), /连接超时/);
  const retryBtn = renderer.root.findAllByType("button").find((b) => collectText(b) === "重试");
  assert.ok(retryBtn, "must render 重试 button when initial load fails");

  statusIndex = 0;
  await act(async () => {
    await retryBtn.props.onClick();
  });

  const textAfterRetry = collectText(renderer.toJSON());
  assert.match(textAfterRetry, /声纹队列已启用/);
  assert.doesNotMatch(textAfterRetry, /受全局探测暂停限制/);

  await act(async () => {
    t.mock.timers.tick(3000);
    await Promise.resolve();
  });
  const textAfterPoll = collectText(renderer.toJSON());
  assert.match(textAfterPoll, /远程读取已暂停/);
  assert.doesNotMatch(textAfterPoll, /声纹队列已启用/);

  const workerInput = renderer.root.findByProps({ "aria-label": "声纹检测并发" });
  await act(async () => {
    workerInput.props.onChange({ target: { value: "2" } });
  });
  const saveBtn = renderer.root.findAllByType("button").find((b) => collectText(b) === "保存声纹设置");
  await act(async () => {
    await saveBtn.props.onClick();
  });
  assert.deepEqual(calls.find((c) => c[0] === "patchWorkers"), [
    "patchWorkers",
    2,
  ]);

  const pauseBtn = renderer.root.findAllByType("button").find((b) => collectText(b) === "暂停声纹队列");
  await act(async () => {
    await pauseBtn.props.onClick();
  });
  assert.ok(calls.some((c) => c[0] === "pause"));

  const cancelBtn = renderer.root.findAllByType("button").find((b) => collectText(b) === "终止声纹任务");
  await act(async () => {
    await cancelBtn.props.onClick();
  });
  assert.deepEqual(calls.find((c) => c[0] === "cancel"), ["cancel", { include_running: true }]);
});

test("ScrapeSettingsSection scopes custom duration input and guidance to full_window while explaining adaptive 180s baseline", async (t) => {
  let savedSetting = null;
  let initialSetting = {
    language_priority: [],
    cert_country_priority: [],
    poster_mode: "",
    poster_language_priority: [],
    backdrop_language_priority: [],
    poster_min_width: null,
    backdrop_min_width: null,
    poster_size: "",
    backdrop_size: "",
    still_size: "",
    naming_entry_dir: "",
    naming_movie_file: "",
    naming_season_dir: "",
    naming_episode_file: "",
    mirror_images: null,
    mirror_nfo: null,
    mirror_episode_thumbs: null,
    fanart_api_key: null,
    fanart_language: [],
    fingerprint_duration_secs: null,
    fingerprint_sampling_mode: null,
  };
  const stableToast = { info: () => {}, success: () => {}, error: () => {} };
  const makeSection = () =>
    loadTsModule("../components/scrape-settings-section.tsx", {
      "@/components/brand-loader": {
        BrandLoader: () => React.createElement("span", null, "loading"),
      },
      "@/components/feedback": {
        useToast: () => stableToast,
      },
      "@/components/fingerprint-settings-card": {
        FingerprintSettingsCard: () => React.createElement("div", null, "fp-card"),
      },
      "@/components/probe-settings-card": {
        ProbeSettingsCard: () => React.createElement("div", null, "probe-card"),
      },
      "@/components/recent-refresh-settings-card": {
        RecentRefreshSettingsCard: () => React.createElement("div", null, "recent-refresh-card"),
      },
      "@/lib/api/scrape": {
        SCRAPE_DEFAULTS: { ...initialSetting },
        getScrapeConfig: async () => ({
          setting: { ...initialSetting },
          effective: {
            language_priority: ["zh-CN"],
            cert_country_priority: ["CN"],
            poster_mode: "default",
            poster_language_priority: [],
            backdrop_language_priority: [],
            poster_min_width: 500,
            backdrop_min_width: 1920,
            poster_size: "w780",
            backdrop_size: "original",
            still_size: "w300",
            naming_entry_dir: "",
            naming_movie_file: "",
            naming_season_dir: "",
            naming_episode_file: "",
            mirror_images: true,
            mirror_nfo: true,
            mirror_episode_thumbs: true,
            theintrodb_enabled: false,
            theintrodb_api_key: null,
            fanart_configured: false,
            fingerprint_duration_secs: initialSetting.fingerprint_duration_secs ?? 180,
            fingerprint_sampling_mode: initialSetting.fingerprint_sampling_mode ?? "adaptive",
            recent_refresh_enabled: true,
            recent_refresh_interval_hours: 24,
            recent_refresh_days: 14,
            recent_refresh_ongoing_tv: true,
          },
        }),
        previewScrapeNaming: async () => ({
          movie: "",
          tv: "",
          movie_media_title: "",
          tv_media_title: "",
        }),
        saveScrapeConfig: async (setting) => {
          savedSetting = { ...setting };
          return {
            setting,
            effective: {
              fingerprint_duration_secs: setting.fingerprint_duration_secs ?? 180,
              fingerprint_sampling_mode: setting.fingerprint_sampling_mode ?? "adaptive",
            },
          };
        },
        fetchCountryCandidates: async () => [],
        fetchLanguageCandidates: async () => [],
      },
    });

  const { ScrapeSettingsSection } = makeSection();
  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(React.createElement(ScrapeSettingsSection));
  });

  const openMarkersTab = async (inst) => {
    const markersTab = inst.root.findAllByType("button").find((b) => collectText(b) === "片头片尾");
    await act(async () => {
      markersTab.props.onClick();
    });
  };
  await openMarkersTab(renderer);

  // 1) Default (null -> adaptive): no numeric duration input; explains 180s full-window baseline and variable windows.
  const defaultText = collectText(renderer.toJSON());
  assert.equal(renderer.root.findAllByProps({ id: "scrape-fp-duration-secs" }).length, 0);
  assert.match(defaultText, /180\s*秒/);
  assert.match(defaultText, /窗口/);
  assert.doesNotMatch(defaultText, /STRM.*90~180/);

  // 2) Explicit adaptive: same explanation, no numeric duration input.
  const modeSelect = () => renderer.root.findByProps({ "aria-label": "声纹采样模式" });
  await act(async () => {
    modeSelect().props.onChange({ target: { value: "adaptive" } });
  });
  const adaptiveText = collectText(renderer.toJSON());
  assert.equal(renderer.root.findAllByProps({ id: "scrape-fp-duration-secs" }).length, 0);
  assert.match(adaptiveText, /180\s*秒/);
  assert.doesNotMatch(adaptiveText, /STRM.*90~180/);

  // 3) Switch to full_window: numeric input appears, validates 30..=3600, saves 90s.
  await act(async () => {
    modeSelect().props.onChange({ target: { value: "full_window" } });
  });
  const label = renderer.root.findByProps({ htmlFor: "scrape-fp-duration-secs" });
  assert.ok(label);
  const input = () => renderer.root.findByProps({ id: "scrape-fp-duration-secs" });
  const saveBtn = () => renderer.root.findAllByType("button").find((b) => collectText(b) === "保存设置");

  for (const invalid of ["29", "3601", "90.5"]) {
    await act(async () => {
      input().props.onChange({ target: { value: invalid } });
    });
    assert.equal(saveBtn().props.disabled, true, `expected disabled for ${invalid}`);
  }

  await act(async () => {
    input().props.onChange({ target: { value: "90" } });
  });
  assert.equal(saveBtn().props.disabled, false);
  await act(async () => {
    await saveBtn().props.onClick();
  });
  assert.equal(savedSetting.fingerprint_sampling_mode, "full_window");
  assert.equal(savedSetting.fingerprint_duration_secs, 90);

  // 4) Switch back to default (null): hides input, stops advising duration for adaptive, preserves 90s and explains how to enable it.
  await act(async () => {
    modeSelect().props.onChange({ target: { value: "" } });
  });
  const backToDefaultText = collectText(renderer.toJSON());
  assert.equal(renderer.root.findAllByProps({ id: "scrape-fp-duration-secs" }).length, 0);
  assert.doesNotMatch(backToDefaultText, /STRM.*90~180/);
  assert.match(backToDefaultText, /90\s*秒/);
  assert.match(backToDefaultText, /full_window/);

  // Switching back to full_window restores preserved 90s value.
  await act(async () => {
    modeSelect().props.onChange({ target: { value: "full_window" } });
  });
  assert.equal(input().props.value, 90);

  // 5) Legacy user who previously saved { mode: null, duration: 90 } clearly sees adaptive is active and how to enable 90s.
  await act(async () => renderer.unmount());
  renderer = null;
  initialSetting = { ...initialSetting, fingerprint_sampling_mode: null, fingerprint_duration_secs: 90 };
  const { ScrapeSettingsSection: LegacySection } = makeSection();
  await act(async () => {
    renderer = create(React.createElement(LegacySection));
  });
  await openMarkersTab(renderer);
  const legacyText = collectText(renderer.toJSON());
  assert.equal(renderer.root.findAllByProps({ id: "scrape-fp-duration-secs" }).length, 0);
  assert.match(legacyText, /自适应/);
  assert.match(legacyText, /90\s*秒/);
  assert.match(legacyText, /full_window/);
});

test("ScrapeSettingsSection restores valid duration when leaving full_window with invalid draft", async (t) => {
  const baseSetting = {
    language_priority: [],
    cert_country_priority: [],
    poster_mode: "",
    poster_language_priority: [],
    backdrop_language_priority: [],
    poster_min_width: null,
    backdrop_min_width: null,
    poster_size: "",
    backdrop_size: "",
    still_size: "",
    naming_entry_dir: "",
    naming_movie_file: "",
    naming_season_dir: "",
    naming_episode_file: "",
    mirror_images: null,
    mirror_nfo: null,
    mirror_episode_thumbs: null,
    fanart_api_key: null,
    fanart_language: [],
    fingerprint_duration_secs: null,
    fingerprint_sampling_mode: null,
  };
  let serverSetting = { ...baseSetting };
  const savePayloads = [];
  const errors = [];
  const stableToast = {
    info: () => {},
    success: () => {},
    error: (msg) => errors.push(msg),
  };

  const makeSection = () =>
    loadTsModule("../components/scrape-settings-section.tsx", {
      "@/components/brand-loader": {
        BrandLoader: () => React.createElement("span", null, "loading"),
      },
      "@/components/feedback": {
        useToast: () => stableToast,
      },
      "@/components/fingerprint-settings-card": {
        FingerprintSettingsCard: () => React.createElement("div", null, "fp-card"),
      },
      "@/components/probe-settings-card": {
        ProbeSettingsCard: () => React.createElement("div", null, "probe-card"),
      },
      "@/components/recent-refresh-settings-card": {
        RecentRefreshSettingsCard: () => React.createElement("div", null, "recent-refresh-card"),
      },
      "@/lib/api/scrape": {
        SCRAPE_DEFAULTS: { ...baseSetting },
        getScrapeConfig: async () => ({
          setting: { ...serverSetting },
          effective: {
            language_priority: ["zh-CN"],
            cert_country_priority: ["CN"],
            poster_mode: "default",
            poster_language_priority: [],
            backdrop_language_priority: [],
            poster_min_width: 500,
            backdrop_min_width: 1920,
            poster_size: "w780",
            backdrop_size: "original",
            still_size: "w300",
            naming_entry_dir: "",
            naming_movie_file: "",
            naming_season_dir: "",
            naming_episode_file: "",
            mirror_images: true,
            mirror_nfo: true,
            mirror_episode_thumbs: true,
            theintrodb_enabled: false,
            theintrodb_api_key: null,
            fanart_configured: false,
            fingerprint_duration_secs: serverSetting.fingerprint_duration_secs ?? 180,
            fingerprint_sampling_mode: serverSetting.fingerprint_sampling_mode ?? "adaptive",
            recent_refresh_enabled: true,
            recent_refresh_interval_hours: 24,
            recent_refresh_days: 14,
            recent_refresh_ongoing_tv: true,
          },
        }),
        previewScrapeNaming: async () => ({
          movie: "",
          tv: "",
          movie_media_title: "",
          tv_media_title: "",
        }),
        saveScrapeConfig: async (setting) => {
          const d = setting.fingerprint_duration_secs;
          if (d != null && (!Number.isInteger(d) || d < 30 || d > 3600)) {
            throw new Error("400 scrape.invalid: fingerprint_duration_secs out of range");
          }
          savePayloads.push({ ...setting });
          serverSetting = { ...setting };
          return {
            setting: { ...serverSetting },
            effective: {
              fingerprint_duration_secs: serverSetting.fingerprint_duration_secs ?? 180,
              fingerprint_sampling_mode: serverSetting.fingerprint_sampling_mode ?? "adaptive",
            },
          };
        },
        fetchCountryCandidates: async () => [],
        fetchLanguageCandidates: async () => [],
      },
    });

  let renderer = null;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  const mountOnMarkers = async () => {
    if (renderer) {
      await act(async () => renderer.unmount());
      renderer = null;
    }
    const { ScrapeSettingsSection } = makeSection();
    await act(async () => {
      renderer = create(React.createElement(ScrapeSettingsSection));
    });
    const markersTab = renderer.root
      .findAllByType("button")
      .find((b) => collectText(b) === "片头片尾");
    await act(async () => {
      markersTab.props.onClick();
    });
  };
  const modeSelect = () => renderer.root.findByProps({ "aria-label": "声纹采样模式" });
  const durationInput = () => renderer.root.findByProps({ id: "scrape-fp-duration-secs" });
  const saveBtn = () =>
    renderer.root.findAllByType("button").find((b) => collectText(b) === "保存设置");

  // 1) No saved duration: invalid drafts (29, 3601, 90.5) must restore null when leaving full_window.
  for (const bad of ["29", "3601", "90.5"]) {
    serverSetting = { ...baseSetting, fingerprint_sampling_mode: null, fingerprint_duration_secs: null };
    errors.length = 0;
    await mountOnMarkers();
    await act(async () => {
      modeSelect().props.onChange({ target: { value: "full_window" } });
    });
    await act(async () => {
      durationInput().props.onChange({ target: { value: bad } });
    });
    await act(async () => {
      modeSelect().props.onChange({ target: { value: "adaptive" } });
    });
    const text = collectText(renderer.toJSON());
    assert.doesNotMatch(text, new RegExp(`已保存自定义时长\\s*${bad.replace(".", "\\.")}`));
    assert.equal(saveBtn().props.disabled, false);
    await act(async () => {
      await saveBtn().props.onClick();
    });
    assert.deepEqual(errors, [], `first save after leaving full_window with ${bad} must succeed`);
    assert.equal(savePayloads.at(-1).fingerprint_sampling_mode, "adaptive");
    assert.equal(savePayloads.at(-1).fingerprint_duration_secs, null);

    // Reopen page: displays adaptive; returning to full_window shows empty editable field.
    await mountOnMarkers();
    assert.equal(modeSelect().props.value, "adaptive");
    await act(async () => {
      modeSelect().props.onChange({ target: { value: "full_window" } });
    });
    assert.equal(durationInput().props.value, "");
  }

  // 2) Existing saved duration 90s: invalid drafts restore 90s; saved notice reflects real saved 90s.
  for (const bad of ["29", "3601", "90.5"]) {
    serverSetting = {
      ...baseSetting,
      fingerprint_sampling_mode: "full_window",
      fingerprint_duration_secs: 90,
    };
    errors.length = 0;
    await mountOnMarkers();
    await act(async () => {
      durationInput().props.onChange({ target: { value: bad } });
    });
    await act(async () => {
      modeSelect().props.onChange({ target: { value: "adaptive" } });
    });
    const text = collectText(renderer.toJSON());
    assert.match(text, /已保存自定义时长\s*90\s*秒/);
    await act(async () => {
      await saveBtn().props.onClick();
    });
    assert.deepEqual(errors, [], `first save after invalid ${bad} with saved 90s must succeed`);
    assert.equal(savePayloads.at(-1).fingerprint_sampling_mode, "adaptive");
    assert.equal(savePayloads.at(-1).fingerprint_duration_secs, 90);

    await mountOnMarkers();
    assert.equal(modeSelect().props.value, "adaptive");
    await act(async () => {
      modeSelect().props.onChange({ target: { value: "full_window" } });
    });
    assert.equal(durationInput().props.value, 90);
  }

  // 3) Valid unsaved draft 120s is preserved across switch while saved notice still reflects 90s, and clearing saves null.
  serverSetting = {
    ...baseSetting,
    fingerprint_sampling_mode: "full_window",
    fingerprint_duration_secs: 90,
  };
  await mountOnMarkers();
  await act(async () => {
    durationInput().props.onChange({ target: { value: "120" } });
  });
  await act(async () => {
    modeSelect().props.onChange({ target: { value: "adaptive" } });
  });
  assert.match(collectText(renderer.toJSON()), /已保存自定义时长\s*90\s*秒/);
  assert.doesNotMatch(collectText(renderer.toJSON()), /已保存自定义时长\s*120\s*秒/);
  await act(async () => {
    modeSelect().props.onChange({ target: { value: "full_window" } });
  });
  assert.equal(durationInput().props.value, 120);
  await act(async () => {
    durationInput().props.onChange({ target: { value: "" } });
  });
  await act(async () => {
    await saveBtn().props.onClick();
  });
  assert.equal(savePayloads.at(-1).fingerprint_duration_secs, null);
});

test("MarkerControlPanel validates timestamps strictly, preserves sub-second precision, supports manual unlock, and handles delete while editing", async (t) => {
  const calls = [];
  let changedCount = 0;
  let deleteGate = null;
  const sampleDiagnostics = {
    media_id: "media-1",
    season: 1,
    active: false,
    paused: false,
    job: {
      id: "job-1",
      kind: "marker_refresh",
      season: 1,
      status: "succeeded",
      total: 1,
      completed: 1,
      succeeded: 1,
      failed: 0,
      error: null,
      elapsed_ms: 1200,
      phase: "succeeded",
      sampling_mode: "adaptive",
    },
    episodes: [
      {
        file_id: "file-1",
        file_version: "1:sv-1",
        season: 1,
        episode: 1,
        duration_ms: 1440000,
        multi_unit: false,
        marker: {
          intro_start_ms: 15250,
          intro_end_ms: 105125,
          outro_start_ms: null,
          outro_end_ms: null,
          source: "fingerprint",
          locked: true,
          updated_at: 1000,
        },
        detection: null,
      },
    ],
  };

  const { MarkerControlPanel } = loadTsModule(
    "../components/library-item/marker-control-panel.tsx",
    {
      "@/lib/api/libraries": {
        fetchSeasonMarkers: async () => sampleDiagnostics,
        detectItemMarkers: async () => ({
          queued: true,
          already_running: false,
          skipped_multi_unit: 0,
          job: null,
        }),
        saveManualMarker: async (_lib, _media, body) => {
          calls.push(["saveManual", body]);
          return { ...body, source: "manual", updated_at: 2000 };
        },
        deleteManualMarker: async (_lib, _media, target) => {
          calls.push(["deleteManual", target]);
          if (deleteGate) await deleteGate.promise;
          return { deleted: true };
        },
      },
      "@/lib/api/probe": {
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );

  let renderer;
  t.after(async () => {
    deleteGate?.resolve();
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(
      React.createElement(MarkerControlPanel, {
        libraryId: "lib-1",
        mediaItemId: "media-1",
        seasons: [1],
        selectedSeason: 1,
        selectedEpisode: 1,
        selectedFileId: "file-1",
        onChanged: () => {
          changedCount += 1;
        },
      }),
    );
  });

  const initialText = collectText(renderer.toJSON());
  assert.doesNotMatch(initialText, /阶段：/);
  assert.match(initialText, /模式：自适应采样/);

  const editBtn = () => renderer.root.findAllByType("button").find((b) => collectText(b) === "编辑/锁定");
  await act(async () => {
    editBtn().props.onClick();
  });

  const introStart = () => renderer.root.findByProps({ "aria-label": "片头起点" });
  const introEnd = () => renderer.root.findByProps({ "aria-label": "片头终点" });
  const outroStart = () => renderer.root.findByProps({ "aria-label": "片尾起点" });
  const outroEnd = () => renderer.root.findByProps({ "aria-label": "片尾终点" });
  assert.equal(introStart().props.value, "15.25");
  assert.equal(introEnd().props.value, "105.125");

  const saveBtn = () =>
    renderer.root
      .findAllByType("button")
      .find((b) => collectText(b) === "保存锁定" || collectText(b) === "保存并解锁");

  for (const bad of ["abc", "-5", "01:", ":30", ":", "01:60", "01:60:00", "01:00:60", "90000"]) {
    await act(async () => {
      outroStart().props.onChange({ target: { value: bad } });
      outroEnd().props.onChange({ target: { value: "1400" } });
    });
    await act(async () => {
      await saveBtn().props.onClick();
    });
    assert.equal(calls.length, 0, `malformed "${bad}" must not call saveManualMarker`);
    assert.ok(renderer.root.findAllByProps({ role: "alert" }).length > 0);
  }

  await act(async () => {
    outroStart().props.onChange({ target: { value: "100" } });
    outroEnd().props.onChange({ target: { value: "200" } });
  });
  await act(async () => {
    await saveBtn().props.onClick();
  });
  assert.equal(calls.length, 0, "introEnd > outroStart must be rejected");

  await act(async () => {
    outroStart().props.onChange({ target: { value: "1300" } });
    outroEnd().props.onChange({ target: { value: "1500" } });
  });
  await act(async () => {
    await saveBtn().props.onClick();
  });
  assert.equal(calls.length, 0, "outroEnd > duration_ms (1440s) must be rejected");

  await act(async () => {
    outroStart().props.onChange({ target: { value: "22:00" } });
    outroEnd().props.onChange({ target: { value: "23:30" } });
  });
  const lockCheckbox = renderer.root.findByProps({ "aria-label": "锁定人工标记" });
  assert.equal(lockCheckbox.props.checked, true);
  await act(async () => {
    lockCheckbox.props.onChange({ target: { checked: false } });
  });
  await act(async () => {
    await saveBtn().props.onClick();
  });
  assert.deepEqual(calls[0], [
    "saveManual",
    {
      file_id: "file-1",
      file_version: "1:sv-1",
      season: 1,
      episode: 1,
      intro_start_ms: 15250,
      intro_end_ms: 105125,
      outro_start_ms: 1320000,
      outro_end_ms: 1410000,
      locked: false,
    },
  ]);
  assert.equal(changedCount, 1);

  await act(async () => {
    editBtn().props.onClick();
  });
  assert.ok(renderer.root.findAllByProps({ "aria-label": "片头起点" }).length === 1);
  deleteGate = deferred();
  const clearBtn = () => renderer.root.findAllByType("button").find((b) => collectText(b) === "清除");
  let pendingDelete;
  await act(async () => {
    pendingDelete = clearBtn().props.onClick();
  });
  assert.equal(editBtn().props.disabled, true, "row edit button must be disabled while busy");
  assert.equal(clearBtn().props.disabled, true, "row clear button must be disabled while busy");
  await act(async () => {
    deleteGate.resolve();
    await pendingDelete;
  });
  assert.equal(
    renderer.root.findAllByProps({ "aria-label": "片头起点" }).length,
    0,
    "deleting edited row must close edit form",
  );
  assert.equal(changedCount, 2);
});

test("MarkerControlPanel defers onChanged for async detect until active->false, handles Season 0, cross-season guard, and out-of-order loads", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout", "setInterval"] });
  const calls = [];
  let changedCount = 0;
  let season0Gate = null;
  let activeState = false;
  const phaseState = "capturing";

  const { MarkerControlPanel } = loadTsModule(
    "../components/library-item/marker-control-panel.tsx",
    {
      "@/lib/api/libraries": {
        fetchSeasonMarkers: async (_lib, _media, season) => {
          calls.push(["fetch", season]);
          if (season === 0 && season0Gate) {
            await season0Gate.promise;
          }
          return {
            media_id: "media-1",
            season,
            active: activeState,
            paused: false,
            job: {
              id: "job-2",
              kind: "marker_refresh",
              season,
              status: activeState ? "running" : "succeeded",
              total: 3,
              completed: activeState ? 1 : 3,
              succeeded: activeState ? 1 : 3,
              failed: 0,
              error: null,
              elapsed_ms: 800,
              phase: activeState ? phaseState : "succeeded",
              sampling_mode: "full_window",
            },
            episodes: [
              {
                file_id: `file-s${season}`,
                season,
                episode: 1,
                duration_ms: 1200000,
                multi_unit: false,
                marker: null,
                detection: null,
              },
            ],
          };
        },
        detectItemMarkers: async (_lib, _media, body) => {
          calls.push(["detect", body]);
          if (body.mode === "theintrodb_only") {
            return {
              queued: false,
              already_running: false,
              skipped_multi_unit: 0,
              updated_episodes: 2,
              job: null,
            };
          }
          activeState = true;
          return { queued: true, already_running: false, skipped_multi_unit: 0, job: null };
        },
        saveManualMarker: async () => ({}),
        deleteManualMarker: async () => ({ deleted: true }),
      },
      "@/lib/api/probe": {
        cancelFingerprintQueue: async (opts) => {
          calls.push(["cancel", opts]);
          activeState = false;
          return { cancelled_units: 2, aborted_running: 1 };
        },
      },
    },
  );

  let renderer;
  t.after(async () => {
    season0Gate?.resolve();
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(
      React.createElement(MarkerControlPanel, {
        libraryId: "lib-1",
        mediaItemId: "media-1",
        seasons: [0, 1],
        selectedSeason: undefined,
        selectedEpisode: 1,
        selectedFileId: "file-s0",
        onChanged: () => {
          changedCount += 1;
        },
      }),
    );
  });

  const seasonSelect = renderer.root.findByProps({ "aria-label": "检测季选择" });
  assert.equal(seasonSelect.props.value, 1);
  const optionLabels = seasonSelect.findAllByType("option").map((o) => collectText(o));
  assert.deepEqual(optionLabels, ["特别篇", "第 1 季"]);

  assert.equal(
    renderer.root.findAllByType("button").some((b) => collectText(b).includes("检测第 1 集")),
    false,
    "must hide single-episode detect when selectedSeason !== season",
  );

  const detectSeasonBtn = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "检测本季");
  await act(async () => {
    await detectSeasonBtn.props.onClick();
  });
  assert.equal(changedCount, 0, "async detect enqueue must not call onChanged before completion");
  const activeText = collectText(renderer.toJSON());
  assert.match(activeText, /阶段：采样声纹中/);
  assert.match(activeText, /模式：完整窗口/);

  activeState = false;
  await act(async () => {
    t.mock.timers.tick(2000);
    await Promise.resolve();
  });
  assert.equal(changedCount, 1, "active -> false transition during poll must call onChanged");

  season0Gate = deferred();
  await act(async () => {
    seasonSelect.props.onChange({ target: { value: "0" } });
  });
  await act(async () => {
    seasonSelect.props.onChange({ target: { value: "1" } });
  });
  await act(async () => {
    season0Gate.resolve();
    await Promise.resolve();
  });
  assert.equal(seasonSelect.props.value, 1);

  const modeSelect = renderer.root.findByProps({ "aria-label": "片头片尾检测策略" });
  await act(async () => {
    modeSelect.props.onChange({ target: { value: "theintrodb_only" } });
  });
  await act(async () => {
    await detectSeasonBtn.props.onClick();
  });
  assert.match(collectText(renderer.toJSON()), /2/);
  assert.equal(changedCount, 2);
});

test("Movie ItemChaptersSection + LibraryItemDetailView support Movie markers and refresh ChapterStrip on marker changes", async (t) => {
  const movieCalls = [];
  const { ItemChaptersSection } = loadTsModule(
    "../components/library-item/item-chapters-section.tsx",
    {
      "@/components/chapter-strip": {
        ChapterStrip: ({ chapters }) =>
          React.createElement("div", { "data-chapters": chapters.length }),
      },
      "@/lib/api/libraries": {
        fetchSeasonMarkers: async (_lib, _media, season) => {
          movieCalls.push(["fetch", season]);
          return {
            media_id: "movie-1",
            season: null,
            active: false,
            paused: false,
            job: null,
            episodes: [
              {
                file_id: "movie-file-1",
                file_version: "1:sv-movie-1",
                season: null,
                episode: null,
                duration_ms: 7200000,
                multi_unit: false,
                marker: {
                  intro_start_ms: 0,
                  intro_end_ms: 60000,
                  outro_start_ms: 6900000,
                  outro_end_ms: 7200000,
                  source: "theintrodb",
                  locked: false,
                  updated_at: 1000,
                },
                detection: null,
              },
            ],
          };
        },
        detectItemMarkers: async (_lib, _media, body) => {
          movieCalls.push(["detect", body]);
          return {
            queued: false,
            already_running: false,
            skipped_multi_unit: 0,
            updated_episodes: 1,
            job: null,
          };
        },
        saveManualMarker: async (_lib, _media, body) => {
          movieCalls.push(["save", body]);
          return { ...body, source: "manual", updated_at: 2000 };
        },
        deleteManualMarker: async (_lib, _media, target) => {
          movieCalls.push(["delete", target]);
          return { deleted: true };
        },
      },
      "@/lib/api/probe": {
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );

  let changed = 0;
  let sectionRenderer;
  t.after(async () => {
    if (sectionRenderer) await act(async () => sectionRenderer.unmount());
  });
  await act(async () => {
    sectionRenderer = create(
      React.createElement(ItemChaptersSection, {
        libraryId: "lib-movie",
        mediaItemId: "movie-1",
        seasons: [],
        isTv: false,
        canManageLibraries: true,
        chapterTarget: { file_id: "movie-file-1" },
        chapters: [],
        frameTask: null,
        chapterError: null,
        chaptersBusy: false,
        probing: false,
        resumeMs: null,
        onRefreshChapters: () => {},
        onRegenerateChapters: () => {},
        onProbeMedia: () => {},
        onPlayChapter: () => {},
        onMarkersChanged: () => {
          changed += 1;
        },
      }),
    );
  });

  const toggleBtn = sectionRenderer.root
    .findAllByType("button")
    .find((b) => collectText(b).includes("片头片尾控制"));
  assert.ok(toggleBtn, "Movie item must render 片头片尾控制 toggle button");
  assert.equal(toggleBtn.props["aria-expanded"], false);

  await act(async () => {
    toggleBtn.props.onClick();
  });
  assert.equal(toggleBtn.props["aria-expanded"], true);

  const movieText = collectText(sectionRenderer.toJSON());
  assert.match(movieText, /正片/);
  assert.doesNotMatch(movieText, /Enull|E00/);
  assert.equal(sectionRenderer.root.findAllByProps({ "aria-label": "检测季选择" }).length, 0);

  const modeOptions = sectionRenderer.root
    .findByProps({ "aria-label": "片头片尾检测策略" })
    .findAllByType("option")
    .map((o) => o.props.value);
  assert.deepEqual(modeOptions, ["theintrodb_only"]);

  const detectMovieBtn = sectionRenderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "同步云端标记");
  await act(async () => {
    await detectMovieBtn.props.onClick();
  });
  assert.deepEqual(movieCalls.find((c) => c[0] === "detect"), [
    "detect",
    { mode: "theintrodb_only" },
  ]);
  assert.equal(changed, 1);

  const editMovieBtn = sectionRenderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "编辑/锁定");
  await act(async () => {
    editMovieBtn.props.onClick();
  });
  const saveMovieBtn = sectionRenderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "保存锁定");
  await act(async () => {
    await saveMovieBtn.props.onClick();
  });
  const savedPayload = movieCalls.find((c) => c[0] === "save")[1];
  assert.equal("season" in savedPayload, false);
  assert.equal("episode" in savedPayload, false);

  const deleteMovieBtn = sectionRenderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "清除");
  await act(async () => {
    await deleteMovieBtn.props.onClick();
  });
  assert.deepEqual(movieCalls.find((c) => c[0] === "delete"), [
    "delete",
    { file_id: "movie-file-1", file_version: "1:sv-movie-1" },
  ]);

  await act(async () => {
    sectionRenderer.unmount();
    sectionRenderer = null;
  });

  // Full LibraryItemDetailView -> ItemChaptersSection -> MarkerControlPanel -> ChapterStrip reload wiring
  let chapterLoads = 0;
  let frameLoads = 0;
  let chapterRows = [];
  const leaf = () => null;
  const passthrough = ({ children: c }) => c;
  const fallback = new Proxy({}, { get: (_, k) => (k === "__esModule" ? false : leaf) });
  globalThis.window = {
    location: { pathname: "/library/lib-1/item/movie-1", search: "" },
    sessionStorage: { setItem: () => {} },
  };
  const stableDetailToast = { info: () => {}, success: () => {}, error: () => {} };
  const stableConfirm = async () => true;
  const stableBackdrop = { setOverrideBackdrop: () => {} };
  const stableTheme = { id: "default" };
  const stablePerms = { canManageLibraries: true, isAdmin: true };
  const stableSubEntry = { canSubscribe: false };
  const noopNav = () => {};
  const { LibraryItemDetailView } = loadTsModule("../components/library-item-detail-view.tsx", {
    "react-router-dom": { Link: "a", useNavigate: () => noopNav },
    "@radix-ui/react-dropdown-menu": {
      Root: passthrough,
      Trigger: passthrough,
      Portal: passthrough,
      Content: passthrough,
      Separator: leaf,
      Item: ({ children: c, onSelect }) =>
        React.createElement("button", { type: "button", onClick: onSelect }, c),
    },
    "@/components/page-nav": {
      PAGE_NAV_BUTTON_CLASS: "nav-btn",
      PageNav: ({ actions }) => React.createElement("nav", null, actions),
    },
    "@/components/chapter-strip": {
      ChapterStrip: ({ chapters }) =>
        React.createElement(
          "div",
          { "data-chapter-strip": "true" },
          chapters.map((ch) => ch.title).join(","),
        ),
    },
    "@/components/artwork-image": { ArtworkImage: leaf },
    "@/components/cast-row": { CastRow: leaf },
    "@/components/collections-add-button": { CollectionsAddButton: leaf },
    "@/components/media-row": { MediaRow: leaf },
    "@/components/media-track-rows": { MediaTrackRows: leaf },
    "@/components/modal": { Modal: leaf },
    "@/components/tooltip": { Tooltip: passthrough },
    "@/components/h-scroller": { HScroller: passthrough },
    "@/components/feedback": {
      useConfirm: () => stableConfirm,
      useToast: () => stableDetailToast,
    },
    "@/components/subscribe-entry": { useSubscribeEntry: () => stableSubEntry },
    "@/lib/permissions": { usePermissions: () => stablePerms },
    "@/lib/backdrop": { useBackdrop: () => stableBackdrop },
    "@/lib/ui-prefs": { useTheme: () => stableTheme },
    "@/lib/use-media-query": { useIsMobile: () => false },
    "@/lib/use-page-title": { usePageTitle: noopNav },
    "@/lib/back-navigation": { useBackNavigation: () => noopNav },
    "@/lib/library-file-pages": libraryFilePages,
    "@/lib/chapter-frame-task": chapterFrames,
    "@/lib/library-item-probe": itemProbe,
    "@/lib/player/play-links": playLinks,
    "@/lib/player/active-target": activeTarget,
    "@/lib/format": format,
    "@/lib/player/timeline": timeline,
    "@/lib/api/playback": {
      fetchResumeState: async () => null,
      fetchPlaybackMarks: async () => ({ played: false, is_favorite: false, unplayed_count: null }),
      setPlaybackMarks: async () => ({ played: false, is_favorite: false, unplayed_count: null }),
      clearPlaybackHistory: async () => ({ deleted_states: 0 }),
    },
    "@/lib/api/probe": {
      cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
    },
    "@/lib/api/libraries": {
      ...fallback,
      getLibraryItemDetail: async () => ({
        media_item_id: "movie-1",
        kind: "movie",
        title: "Test Movie",
        year: 2025,
        original_title: null,
        tmdb_id: null,
        poster_url: null,
        backdrop_url: null,
        overview: null,
        rating: null,
        runtime_minutes: 120,
        brands: [],
        genres: [],
        cast: [],
        seasons: [],
        files: [
          {
            file_id: "movie-file-1",
            path: "/movies/test.mkv",
            presence: "present",
            publication: "published",
            units: [{ season: 0, episode: 0 }],
            season: null,
            episode: null,
            resolution: "1080p",
            codec: "hevc",
            hdr: null,
            quality_source: "probe",
            audio_tracks: [],
            subtitle_tracks: [],
            video_track: null,
            probed: true,
            probe_queued: false,
          },
        ],
      }),
      getLibrary: async () => ({ id: "lib-1", name: "Movies", kind: "movie" }),
      fetchItemChapters: async () => {
        chapterLoads += 1;
        return chapterRows;
      },
      fetchChapterFrameStatus: async () => {
        frameLoads += 1;
        return { task: null, empty: chapterRows.length === 0 };
      },
      fetchSeasonMarkers: async () => ({
        media_id: "movie-1",
        season: null,
        active: false,
        paused: false,
        job: null,
        episodes: [
          {
            file_id: "movie-file-1",
            season: null,
            episode: null,
            duration_ms: 7200000,
            multi_unit: false,
            marker: null,
            detection: null,
          },
        ],
      }),
      saveManualMarker: async () => {
        chapterRows = [{ start_ms: 0, end_ms: 60000, title: "片头", image_url: null }];
        return {
          intro_start_ms: 0,
          intro_end_ms: 60000,
          outro_start_ms: null,
          outro_end_ms: null,
          source: "manual",
          locked: true,
          updated_at: 1000,
        };
      },
    },
  });

  let detailRenderer;
  t.after(async () => {
    if (detailRenderer) await act(async () => detailRenderer.unmount());
  });
  await act(async () => {
    detailRenderer = create(
      React.createElement(LibraryItemDetailView, {
        libraryId: "lib-1",
        mediaItemId: "movie-1",
      }),
    );
  });

  const beforeChapterLoads = chapterLoads;
  const beforeFrameLoads = frameLoads;
  const openPanelBtn = detailRenderer.root
    .findAllByType("button")
    .find((b) => collectText(b).includes("片头片尾控制"));
  await act(async () => {
    openPanelBtn.props.onClick();
  });
  const rowEditBtn = detailRenderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "编辑/锁定");
  await act(async () => {
    rowEditBtn.props.onClick();
  });
  await act(async () => {
    detailRenderer.root
      .findByProps({ "aria-label": "片头起点" })
      .props.onChange({ target: { value: "0" } });
    detailRenderer.root
      .findByProps({ "aria-label": "片头终点" })
      .props.onChange({ target: { value: "60" } });
  });
  const saveDetailMarkerBtn = detailRenderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "保存锁定");
  await act(async () => {
    await saveDetailMarkerBtn.props.onClick();
  });

  assert.ok(chapterLoads > beforeChapterLoads, "saving manual marker must reload item chapters");
  assert.ok(frameLoads > beforeFrameLoads, "saving manual marker must rediscover chapter frames");
  assert.match(
    collectText(detailRenderer.root.findByProps({ "data-chapter-strip": "true" })),
    /片头/,
  );
});

test("MarkerControlPanel preserves manual season switch when selectedSeason is set and sends library_id on cancel", async (t) => {
  const calls = [];
  let season2Gate = null;
  const { MarkerControlPanel } = loadTsModule(
    "../components/library-item/marker-control-panel.tsx",
    {
      "@/lib/api/libraries": {
        fetchSeasonMarkers: async (_lib, _media, season) => {
          calls.push(["fetch", _lib, season]);
          if (season === 2 && season2Gate) {
            await season2Gate.promise;
          }
          return {
            media_id: "media-shared",
            season,
            active: true,
            paused: false,
            job: {
              id: `job-s${season}`,
              kind: "marker_refresh",
              season,
              status: "running",
              total: season === 2 ? 9 : 2,
              completed: 0,
              succeeded: 0,
              failed: 0,
              error: null,
              elapsed_ms: 100,
              phase: "capturing",
              sampling_mode: "full_window",
            },
            episodes: [
              {
                file_id: `file-s${season}-e1`,
                season,
                episode: 1,
                duration_ms: 1200000,
                multi_unit: false,
                marker: null,
                detection: {
                  job_id: `job-s${season}`,
                  stage: "fingerprint",
                  status: "running",
                  error: null,
                  intro: null,
                  outro: null,
                },
              },
            ],
          };
        },
        detectItemMarkers: async (_lib, _media, body) => {
          calls.push(["detect", _lib, body]);
          return { queued: true, already_running: false, skipped_multi_unit: 0, job: null };
        },
        saveManualMarker: async () => ({}),
        deleteManualMarker: async () => ({ deleted: true }),
      },
      "@/lib/api/probe": {
        cancelFingerprintQueue: async (opts) => {
          calls.push(["cancel", opts]);
          return { cancelled_units: 1, aborted_running: 1 };
        },
      },
    },
  );

  let renderer;
  t.after(async () => {
    season2Gate?.resolve();
    if (renderer) await act(async () => renderer.unmount());
  });

  const renderPanel = (props) =>
    React.createElement(MarkerControlPanel, {
      libraryId: "lib-a",
      mediaItemId: "media-shared",
      seasons: [0, 1, 2],
      selectedSeason: 1,
      selectedEpisode: 1,
      selectedFileId: "file-s1-e1",
      ...props,
    });

  await act(async () => {
    renderer = create(renderPanel({}));
  });

  const selector = () => renderer.root.findByProps({ "aria-label": "检测季选择" });
  assert.equal(selector().props.value, 1);

  // Item 5: manual season selection must NOT snap back to selectedSeason=1.
  await act(async () => {
    selector().props.onChange({ target: { value: "2" } });
  });
  assert.equal(selector().props.value, 2);

  // Re-rendering with a new array reference having the same seasons must preserve manual selection.
  await act(async () => {
    renderer.update(renderPanel({ seasons: [0, 1, 2] }));
  });
  assert.equal(selector().props.value, 2);
  assert.equal(
    renderer.root.findAllByType("button").some((b) => collectText(b).includes("检测第 1 集")),
    false,
    "single-episode button from season 1 must hide while viewing season 2",
  );

  // Season detect + season cancel + row cancel must carry season=2 and library_id="lib-a".
  const detectSeasonBtn = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "检测本季");
  await act(async () => {
    await detectSeasonBtn.props.onClick();
  });
  assert.deepEqual(
    calls.find((c) => c[0] === "detect"),
    ["detect", "lib-a", { season: 2, mode: "reuse_valid" }],
  );

  const stopSeasonBtn = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "取消当前检测");
  await act(async () => {
    await stopSeasonBtn.props.onClick();
  });
  const rowStopBtn = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "停止");
  await act(async () => {
    await rowStopBtn.props.onClick();
  });
  const cancelCalls = calls.filter((c) => c[0] === "cancel").map((c) => c[1]);
  assert.deepEqual(cancelCalls[0], {
    library_id: "lib-a",
    media_id: "media-shared",
    season: 2,
    include_running: true,
  });
  assert.deepEqual(cancelCalls[1], {
    library_id: "lib-a",
    media_id: "media-shared",
    season: 2,
    file_id: "file-s2-e1",
    include_running: true,
  });

  // External chapter switch to season 0 (特别篇) must sync panel to 0.
  await act(async () => {
    renderer.update(renderPanel({ selectedSeason: 0, selectedEpisode: 1 }));
  });
  assert.equal(selector().props.value, 0);

  // Out-of-order GET: slow season 2 response resolving after switching back to 0 must not overwrite 0.
  season2Gate = deferred();
  await act(async () => {
    selector().props.onChange({ target: { value: "2" } });
  });
  await act(async () => {
    selector().props.onChange({ target: { value: "0" } });
  });
  await act(async () => {
    season2Gate.resolve();
    await Promise.resolve();
  });
  season2Gate = null;
  assert.equal(selector().props.value, 0);
  const afterStaleResolve = collectText(renderer.toJSON());
  assert.match(afterStaleResolve, /进度：0\/2/);
  assert.doesNotMatch(afterStaleResolve, /进度：0\/9/);

  // Shrinking seasons list to exclude manual choice must fall back cleanly; empty list keeps current.
  await act(async () => {
    selector().props.onChange({ target: { value: "2" } });
  });
  assert.equal(selector().props.value, 2);
  await act(async () => {
    renderer.update(renderPanel({ selectedSeason: 0, seasons: [0, 1] }));
  });
  assert.equal(selector().props.value, 1);
  await act(async () => {
    renderer.update(renderPanel({ selectedSeason: 0, seasons: [] }));
  });
  assert.equal(
    renderer.root.findAllByProps({ "aria-label": "检测季选择" }).length,
    0,
    "empty seasons list hides season dropdown",
  );
  const detectCountBefore = calls.filter((c) => c[0] === "detect").length;
  await act(async () => {
    await renderer.root
      .findAllByType("button")
      .find((b) => collectText(b) === "检测本季")
      .props.onClick();
  });
  const detectCalls = calls.filter((c) => c[0] === "detect");
  assert.equal(detectCalls.length, detectCountBefore + 1);
  assert.deepEqual(detectCalls.at(-1), ["detect", "lib-a", { season: 1, mode: "reuse_valid" }]);
});

test("MarkerControlPanel isolates async ops across season switch and unmount, and validates detect receipt message", async (t) => {
  const calls = [];
  let s1DetectGate = null;
  let s2FetchGate = null;
  let s1SaveGate = null;
  let detectReceipt = { queued: true, already_running: false, skipped_multi_unit: 0, job: null };
  let onChangedCount = 0;
  let lastChange;

  const makeDiag = (season) => ({
    media_id: "media-race",
    season,
    active: false,
    paused: false,
    job: null,
    episodes: [
      {
        file_id: `file-s${season}-e1`,
        file_version: `1:sv-s${season}-e1`,
        season,
        episode: 1,
        duration_ms: 1200000,
        multi_unit: false,
        marker: {
          intro_start_ms: season * 10000,
          intro_end_ms: season * 10000 + 30000,
          outro_start_ms: null,
          outro_end_ms: null,
          source: "manual",
          locked: true,
        },
        detection: null,
      },
    ],
  });

  const { MarkerControlPanel } = loadTsModule(
    "../components/library-item/marker-control-panel.tsx",
    {
      "@/lib/api/libraries": {
        fetchSeasonMarkers: async (_lib, _media, season) => {
          calls.push(["fetch", season]);
          if (season === 2 && s2FetchGate) {
            await s2FetchGate.promise;
          }
          return makeDiag(season);
        },
        detectItemMarkers: async (_lib, _media, body) => {
          calls.push(["detect", body]);
          if (body.season === 1 && s1DetectGate) {
            await s1DetectGate.promise;
          }
          return detectReceipt;
        },
        saveManualMarker: async (_lib, _media, body) => {
          calls.push(["save", body]);
          if (s1SaveGate) {
            await s1SaveGate.promise;
          }
          return {};
        },
        deleteManualMarker: async (_lib, _media, body) => {
          calls.push(["delete", body]);
          return { deleted: true };
        },
      },
      "@/lib/api/probe": {
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );

  let renderer;
  t.after(async () => {
    s1DetectGate?.resolve();
    s2FetchGate?.resolve();
    s1SaveGate?.resolve();
    if (renderer) await act(async () => renderer.unmount());
  });

  await act(async () => {
    renderer = create(
      React.createElement(MarkerControlPanel, {
        libraryId: "lib-race",
        mediaItemId: "media-race",
        seasons: [1, 2],
        selectedSeason: 1,
        onChanged: (change) => {
          onChangedCount += 1;
          lastChange = change;
        },
      }),
    );
  });

  const selector = () => renderer.root.findByProps({ "aria-label": "检测季选择" });
  assert.match(collectText(renderer.toJSON()), /00:10–00:40/);

  // 1. Start deferred S1 detect, switch to S2 (with S2 fetch pending), verify S1 rows vanish immediately.
  s1DetectGate = deferred();
  s2FetchGate = deferred();
  let s1DetectPromise;
  await act(async () => {
    const detectBtn = renderer.root
      .findAllByType("button")
      .find((b) => collectText(b) === "检测本季");
    s1DetectPromise = detectBtn.props.onClick();
    await Promise.resolve();
  });
  await act(async () => {
    selector().props.onChange({ target: { value: "2" } });
    await Promise.resolve();
  });
  assert.equal(selector().props.value, 2);
  assert.doesNotMatch(
    collectText(renderer.toJSON()),
    /00:10–00:40/,
    "switching to season 2 must clear season 1 episode rows while season 2 loads",
  );

  // Resolve S2 fetch, then let late S1 detect complete -> S2 must keep file-s2-e1 & not fire stale onChanged.
  await act(async () => {
    s2FetchGate.resolve();
    await Promise.resolve();
  });
  s2FetchGate = null;
  assert.match(collectText(renderer.toJSON()), /00:20–00:50/);

  const changedBeforeLateResolve = onChangedCount;
  await act(async () => {
    s1DetectGate.resolve();
    await s1DetectPromise;
    await Promise.resolve();
  });
  s1DetectGate = null;
  assert.equal(selector().props.value, 2);
  assert.match(collectText(renderer.toJSON()), /00:20–00:50/);
  assert.doesNotMatch(collectText(renderer.toJSON()), /00:10–00:40/);
  assert.equal(
    onChangedCount,
    changedBeforeLateResolve,
    "late season 1 detect completion must not trigger onChanged after switching to season 2",
  );

  // Clicking 清除 while viewing S2 must target file-s2-e1 (season 2), never S1.
  const delBtn = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "清除");
  await act(async () => {
    await delBtn.props.onClick();
  });
  assert.deepEqual(calls.filter((c) => c[0] === "delete").at(-1), [
    "delete",
    { season: 2, episode: 1, file_id: "file-s2-e1", file_version: "1:sv-s2-e1" },
  ]);

  // 2. Non-queued / non-running receipt must NOT claim "已提交".
  detectReceipt = { queued: false, already_running: false, skipped_multi_unit: 0, job: null };
  await act(async () => {
    const detectBtn = renderer.root
      .findAllByType("button")
      .find((b) => collectText(b) === "检测本季");
    await detectBtn.props.onClick();
  });
  assert.doesNotMatch(
    collectText(renderer.toJSON()),
    /已提交/,
    "queued=false, already_running=false must not claim task was submitted",
  );

  // 3. A persisted save reports its original target even after the panel unmounts.
  s1SaveGate = deferred();
  const editBtn = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "编辑/锁定");
  await act(async () => {
    editBtn.props.onClick();
  });
  const saveBtn = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "保存锁定");
  let savePromise;
  await act(async () => {
    savePromise = saveBtn.props.onClick();
    await Promise.resolve();
  });
  const changedBeforeUnmount = onChangedCount;
  await act(async () => {
    renderer.unmount();
    renderer = null;
  });
  await act(async () => {
    s1SaveGate.resolve();
    await savePromise;
    await Promise.resolve();
  });
  assert.equal(onChangedCount, changedBeforeUnmount + 1);
  assert.deepEqual(lastChange, {
    kind: "saved",
    target: { file_id: "file-s2-e1", season: 2, episode: 1 },
  });
});

test("MarkerControlPanel waits for slow diagnostics response before next poll and drops old season response", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout", "setInterval"] });
  let slowPollGate = null;
  let s1FetchCount = 0;
  let changedCount = 0;

  const makeDiag = (season, active) => ({
    media_id: "media-slow",
    season,
    active,
    paused: false,
    job: {
      id: `job-s${season}`,
      kind: "marker_refresh",
      season,
      status: active ? "running" : "succeeded",
      total: 2,
      completed: active ? 0 : 2,
      succeeded: active ? 0 : 2,
      failed: 0,
      error: null,
      elapsed_ms: 500,
      phase: active ? "capturing" : null,
      sampling_mode: "full_window",
    },
    episodes: [],
  });

  const { MarkerControlPanel } = loadTsModule(
    "../components/library-item/marker-control-panel.tsx",
    {
      "@/lib/api/libraries": {
        fetchSeasonMarkers: async (_lib, _media, season, signal) => {
          if (season === 1) {
            s1FetchCount += 1;
            if (s1FetchCount === 1) return makeDiag(1, true);
            slowPollGate = deferred();
            if (signal) {
              signal.addEventListener("abort", () => {
                slowPollGate?.reject(new Error("aborted"));
              });
            }
            return slowPollGate.promise;
          }
          return makeDiag(season, false);
        },
        detectItemMarkers: async () => ({
          queued: true,
          already_running: false,
          skipped_multi_unit: 0,
          job: null,
        }),
        saveManualMarker: async () => ({}),
        deleteManualMarker: async () => ({ deleted: true }),
      },
      "@/lib/api/probe": {
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );

  let renderer;
  t.after(async () => {
    slowPollGate?.resolve(makeDiag(1, false));
    if (renderer) await act(async () => renderer.unmount());
  });

  await act(async () => {
    renderer = create(
      React.createElement(MarkerControlPanel, {
        libraryId: "lib-slow",
        mediaItemId: "media-slow",
        seasons: [1, 2],
        selectedSeason: 1,
        onChanged: () => {
          changedCount += 1;
        },
      }),
    );
  });
  assert.match(collectText(renderer.toJSON()), /进行中/);
  assert.equal(s1FetchCount, 1);

  // Advance past 3 polling intervals (6000ms) while the 2nd GET is still in flight:
  // single-flight polling must NOT abort and re-issue a 3rd GET before the 2nd settles.
  await act(async () => {
    t.mock.timers.tick(2000);
    await Promise.resolve();
  });
  assert.equal(s1FetchCount, 2);
  await act(async () => {
    t.mock.timers.tick(2000);
    t.mock.timers.tick(2000);
    await Promise.resolve();
  });
  assert.equal(
    s1FetchCount,
    2,
    "slow in-flight diagnostics poll must not be aborted and re-fired before settling",
  );

  // Now resolve the slow poll with active=false -> panel must leave 进行中 and notify onChanged once.
  await act(async () => {
    slowPollGate.resolve(makeDiag(1, false));
    await Promise.resolve();
  });
  assert.equal(changedCount, 1);
  assert.doesNotMatch(collectText(renderer.toJSON()), /进行中/);

  // Control: switching season during a slow poll drops old season result cleanly.
  s1FetchCount = 0;
  await act(async () => {
    renderer.root
      .findByProps({ "aria-label": "检测季选择" })
      .props.onChange({ target: { value: "2" } });
    await Promise.resolve();
  });
  await act(async () => {
    renderer.root
      .findByProps({ "aria-label": "检测季选择" })
      .props.onChange({ target: { value: "1" } });
    await Promise.resolve();
  });
  await act(async () => {
    t.mock.timers.tick(2000);
    await Promise.resolve();
  });
  const staleGate = slowPollGate;
  await act(async () => {
    renderer.root
      .findByProps({ "aria-label": "检测季选择" })
      .props.onChange({ target: { value: "2" } });
    await Promise.resolve();
  });
  await act(async () => {
    staleGate?.resolve(makeDiag(1, false));
    await Promise.resolve();
  });
  assert.equal(renderer.root.findByProps({ "aria-label": "检测季选择" }).props.value, 2);
  assert.equal(changedCount, 1, "stale season 1 response after switch must not call onChanged");
});

test("MarkerControlPanel continues polling after manual refresh supersedes an in-flight poll", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout", "setInterval"] });

  const makeDiag = (active) => ({
    media_id: "media-manual-poll",
    season: 1,
    active,
    paused: false,
    job: {
      id: "job-mp-1",
      kind: "marker_refresh",
      season: 1,
      status: active ? "running" : "succeeded",
      total: 2,
      completed: active ? 1 : 2,
      succeeded: active ? 1 : 2,
      failed: 0,
      error: null,
      elapsed_ms: 400,
      phase: active ? "capturing" : null,
      sampling_mode: "full_window",
    },
    episodes: [],
  });

  for (const lateOutcome of ["resolve", "reject"]) {
    let fetchCount = 0;
    let oldPoll = null;
    let serverActive = true;
    let changedCount = 0;

    const { MarkerControlPanel } = loadTsModule(
      "../components/library-item/marker-control-panel.tsx",
      {
        "@/lib/api/libraries": {
          fetchSeasonMarkers: async () => {
            fetchCount += 1;
            if (fetchCount === 1) return makeDiag(true);
            if (fetchCount === 2) {
              oldPoll = deferred();
              return oldPoll.promise;
            }
            return makeDiag(serverActive);
          },
          detectItemMarkers: async () => ({
            queued: true,
            already_running: false,
            skipped_multi_unit: 0,
            job: null,
          }),
          saveManualMarker: async () => ({}),
          deleteManualMarker: async () => ({ deleted: true }),
        },
        "@/lib/api/probe": {
          cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
        },
      },
    );

    let renderer;
    await act(async () => {
      renderer = create(
        React.createElement(MarkerControlPanel, {
          libraryId: "lib-mp",
          mediaItemId: "media-manual-poll",
          seasons: [1],
          selectedSeason: 1,
          onChanged: () => {
            changedCount += 1;
          },
        }),
      );
    });
    assert.match(collectText(renderer.toJSON()), /进行中/);

    // 1. Trigger first automatic poll and hold it in flight.
    await act(async () => {
      t.mock.timers.tick(2000);
      await Promise.resolve();
    });
    assert.equal(fetchCount, 2);
    assert.ok(oldPoll, "first auto poll must be in flight");

    // 2. Click "刷新诊断" while first auto poll is in flight; manual refresh returns active=true.
    const refreshBtn = renderer.root
      .findAllByType("button")
      .find((b) => collectText(b) === "刷新诊断");
    await act(async () => {
      await refreshBtn.props.onClick();
    });
    assert.equal(fetchCount, 3);
    assert.match(collectText(renderer.toJSON()), /进行中/);

    // 3. Settle the superseded old poll (either late resolve or late reject), then move server to terminal.
    serverActive = false;
    await act(async () => {
      if (lateOutcome === "resolve") {
        oldPoll.resolve(makeDiag(true));
      } else {
        oldPoll.reject(new Error("late superseded poll failure"));
      }
      await Promise.resolve();
    });

    // 4. Advance two polling intervals; polling must still be alive and observe active=false.
    await act(async () => {
      t.mock.timers.tick(2000);
      await Promise.resolve();
    });
    await act(async () => {
      t.mock.timers.tick(2000);
      await Promise.resolve();
    });

    assert.equal(
      changedCount,
      1,
      `late ${lateOutcome}: polling must continue and fire onChanged once`,
    );
    assert.doesNotMatch(
      collectText(renderer.toJSON()),
      /进行中/,
      `late ${lateOutcome}: panel must reach terminal state`,
    );
    assert.doesNotMatch(
      collectText(renderer.toJSON()),
      /读取片头片尾诊断失败/,
      `late ${lateOutcome}: superseded poll error must not display alert`,
    );

    await act(async () => renderer.unmount());
  }
});

test("FingerprintSettingsCard discards stale poll GET after pause or resume and preserves paused state on save", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });

  for (const direction of ["pause", "resume"]) {
    const startPaused = direction === "resume";
    const toggledPaused = !startPaused;
    const calls = [];
    let pollGate = null;
    let statusCalls = 0;

    const baseStatus = {
      paused: startPaused,
      background_paused: false,
      remote_reads_paused: false,
      workers: 1,
      active_workers: 1,
      queued_fingerprint: 2,
      running_fingerprint: 1,
      queued_analysis: 0,
    };

    const { FingerprintSettingsCard } = loadTsModule(
      "../components/fingerprint-settings-card.tsx",
      {
        "@/lib/api/probe": {
          getFingerprintSettings: async () => ({ workers: 1, paused: startPaused }),
          patchFingerprintWorkers: async (workers) => {
            calls.push(["patchWorkers", workers]);
            return { workers, paused: toggledPaused };
          },
          saveFingerprintSettings: async (next) => {
            calls.push(["saveSettings", next]);
            return next;
          },
          getFingerprintQueueStatus: async () => {
            statusCalls += 1;
            if (statusCalls === 1) return baseStatus;
            if (statusCalls === 2) {
              pollGate = deferred();
              return pollGate.promise;
            }
            return { ...baseStatus, paused: toggledPaused, queued_fingerprint: 7 };
          },
          pauseFingerprintQueue: async () => {
            calls.push(["pause"]);
            return { ...baseStatus, paused: true, active_workers: 0, running_fingerprint: 0 };
          },
          resumeFingerprintQueue: async () => {
            calls.push(["resume"]);
            return { ...baseStatus, paused: false };
          },
          cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
        },
      },
    );

    let renderer;
    await act(async () => {
      renderer = create(React.createElement(FingerprintSettingsCard));
    });

    // Trigger poll #1 and hold it in flight.
    await act(async () => {
      t.mock.timers.tick(3000);
      await Promise.resolve();
    });
    assert.ok(pollGate, `${direction}: poll must be in flight`);

    // Click toggle button while old poll is in flight.
    const toggleLabel = startPaused ? "恢复声纹队列" : "暂停声纹队列";
    const expectedAfterToggle = toggledPaused ? /恢复声纹队列/ : /暂停声纹队列/;
    const toggleBtn = renderer.root
      .findAllByType("button")
      .find((b) => collectText(b) === toggleLabel);
    await act(async () => {
      await toggleBtn.props.onClick();
    });
    assert.match(collectText(renderer.toJSON()), expectedAfterToggle);

    // Resolve stale poll with the pre-toggle paused value; UI & saved paused state must ignore it.
    await act(async () => {
      pollGate.resolve({ ...baseStatus, paused: startPaused });
      await Promise.resolve();
    });
    assert.match(
      collectText(renderer.toJSON()),
      expectedAfterToggle,
      `${direction}: stale poll must not revert toggle button`,
    );

    // Change workers to 2 and save; full settings PUT must preserve the confirmed toggled paused value.
    const workerInput = renderer.root.findByProps({ "aria-label": "声纹检测并发" });
    await act(async () => {
      workerInput.props.onChange({ target: { value: "2" } });
    });
    const saveBtn = renderer.root
      .findAllByType("button")
      .find((b) => collectText(b) === "保存声纹设置");
    await act(async () => {
      await saveBtn.props.onClick();
    });
    assert.deepEqual(
      calls.find(([name]) => name === "patchWorkers"),
      ["patchWorkers", 2],
      `${direction}: handleSave must PATCH only workers`,
    );
    assert.match(collectText(renderer.toJSON()), /活动 \d+\/2/);

    // Subsequent fresh poll after toggle must still update queue counts.
    await act(async () => {
      t.mock.timers.tick(3000);
      await Promise.resolve();
    });
    assert.match(collectText(renderer.toJSON()), /排队采集 7/);

    await act(async () => renderer.unmount());
  }
});

test("MarkerControlPanel refreshes chapters when fast detection completes before first diagnostics poll", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout", "setInterval"] });

  for (const receiptKind of ["queued", "already_running"]) {
    let changedCount = 0;
    let fetchCount = 0;

    const idleDiag = (job) => ({
      media_id: "media-fast",
      season: 1,
      active: false,
      paused: false,
      job,
      episodes: [],
    });

    const { MarkerControlPanel } = loadTsModule(
      "../components/library-item/marker-control-panel.tsx",
      {
        "@/lib/api/libraries": {
          fetchSeasonMarkers: async () => {
            fetchCount += 1;
            if (fetchCount === 1) return idleDiag(null);
            return idleDiag({
              id: "job-fast-1",
              kind: "marker_refresh",
              season: 1,
              status: "succeeded",
              total: 2,
              completed: 2,
              succeeded: 2,
              failed: 0,
              error: null,
              elapsed_ms: 150,
              phase: "succeeded",
              sampling_mode: "full_window",
            });
          },
          detectItemMarkers: async () => ({
            queued: receiptKind === "queued",
            already_running: receiptKind === "already_running",
            skipped_multi_unit: 0,
            job: {
              id: "job-fast-1",
              kind: "marker_refresh",
              season: 1,
              status: "running",
              total: 2,
              completed: 0,
              succeeded: 0,
              failed: 0,
              error: null,
              elapsed_ms: 10,
              phase: "capturing",
              sampling_mode: "full_window",
            },
          }),
          saveManualMarker: async () => ({}),
          deleteManualMarker: async () => ({ deleted: true }),
        },
        "@/lib/api/probe": {
          cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
        },
      },
    );

    let renderer;
    await act(async () => {
      renderer = create(
        React.createElement(MarkerControlPanel, {
          libraryId: "lib-fast",
          mediaItemId: "media-fast",
          seasons: [1],
          selectedSeason: 1,
          onChanged: () => {
            changedCount += 1;
          },
        }),
      );
    });

    const detectBtn = renderer.root
      .findAllByType("button")
      .find((b) => collectText(b) === "检测本季");
    await act(async () => {
      await detectBtn.props.onClick();
    });
    assert.match(collectText(renderer.toJSON()), /已完成/);
    assert.equal(
      changedCount,
      1,
      `${receiptKind}: fast-completing detect must fire onChanged once`,
    );
    await act(async () => {
      t.mock.timers.tick(10_000);
      await Promise.resolve();
    });
    assert.equal(changedCount, 1);

    await act(async () => renderer.unmount());
  }
});

test("MarkerControlPanel distinguishes multi-file episodes and movies by file_name, current badge, and duplicate ID disambiguation", async () => {
  for (const isTv of [true, false]) {
    for (const reversed of [false, true]) {
      const requests = [];
      const marker = {
        intro_start_ms: 10_000,
        intro_end_ms: 40_000,
        outro_start_ms: null,
        outro_end_ms: null,
        source: "manual",
        locked: true,
        updated_at: 1000,
      };
      const baseRows = [
        {
          file_id: "file-a",
          file_name: isTv ? "Show.S01E01.1080p.mkv" : "Movie.1080p.mkv",
          season: isTv ? 1 : null,
          episode: isTv ? 1 : null,
          duration_ms: 1_800_000,
          multi_unit: false,
          marker,
          detection: null,
        },
        {
          file_id: "file-b",
          file_name: isTv ? "Show.S01E01.2160p.mkv" : "Movie.2160p.mkv",
          season: isTv ? 1 : null,
          episode: isTv ? 1 : null,
          duration_ms: 1_800_000,
          multi_unit: false,
          marker,
          detection: null,
        },
      ];
      const rows = reversed ? [...baseRows].reverse() : baseRows;
      const targetName = isTv ? "Show.S01E01.2160p.mkv" : "Movie.2160p.mkv";

      const { MarkerControlPanel } = loadTsModule(
        "../components/library-item/marker-control-panel.tsx",
        {
          "@/lib/api/libraries": {
            fetchSeasonMarkers: async () => ({
              media_id: isTv ? "tv-multi" : "movie-multi",
              season: isTv ? 1 : null,
              active: false,
              paused: false,
              job: null,
              episodes: rows,
            }),
            detectItemMarkers: async () => ({
              queued: false,
              already_running: false,
              skipped_multi_unit: 0,
              job: null,
            }),
            saveManualMarker: async () => ({}),
            deleteManualMarker: async (_lib, _media, target) => {
              requests.push(target);
              return { deleted: true };
            },
          },
          "@/lib/api/probe": {
            cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
          },
        },
      );

      let renderer;
      await act(async () => {
        renderer = create(
          React.createElement(MarkerControlPanel, {
            libraryId: "lib-m",
            mediaItemId: isTv ? "tv-multi" : "movie-multi",
            seasons: isTv ? [1] : [],
            isTv,
            selectedSeason: isTv ? 1 : undefined,
            selectedEpisode: isTv ? 1 : undefined,
            selectedFileId: "file-b",
          }),
        );
      });

      const row = renderer.root
        .findAllByType("tr")
        .find((item) => collectText(item).includes(targetName));
      assert.ok(row, `isTv=${isTv} reversed=${reversed}: row with ${targetName} must exist`);
      assert.match(collectText(row), /当前文件/);

      await act(async () => {
        await row
          .findAllByType("button")
          .find((button) => collectText(button) === "清除")
          .props.onClick();
      });
      assert.equal(requests.at(-1).file_id, "file-b");

      // Edit form must also show the selected file's label.
      await act(async () => {
        row
          .findAllByType("button")
          .find((button) => collectText(button) === "编辑/锁定")
          .props.onClick();
      });
      assert.match(collectText(renderer.toJSON()), new RegExp(targetName.replace(/\./g, "\\.")));

      await act(async () => renderer.unmount());
    }
  }

  // Duplicate file_name within the same unit must be disambiguated using file_id.
  const { MarkerControlPanel } = loadTsModule(
    "../components/library-item/marker-control-panel.tsx",
    {
      "@/lib/api/libraries": {
        fetchSeasonMarkers: async () => ({
          media_id: "tv-dup",
          season: 1,
          active: false,
          paused: false,
          job: null,
          episodes: [
            {
              file_id: "dup-file-1111",
              file_name: "SameName.mkv",
              season: 1,
              episode: 1,
              duration_ms: 1_800_000,
              multi_unit: false,
              marker: null,
              detection: null,
            },
            {
              file_id: "dup-file-2222",
              file_name: "SameName.mkv",
              season: 1,
              episode: 1,
              duration_ms: 1_800_000,
              multi_unit: false,
              marker: null,
              detection: null,
            },
          ],
        }),
        detectItemMarkers: async () => ({
          queued: false,
          already_running: false,
          skipped_multi_unit: 0,
          job: null,
        }),
        saveManualMarker: async () => ({}),
        deleteManualMarker: async () => ({ deleted: true }),
      },
      "@/lib/api/probe": {
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );
  let renderer;
  await act(async () => {
    renderer = create(
      React.createElement(MarkerControlPanel, {
        libraryId: "lib-dup",
        mediaItemId: "tv-dup",
        seasons: [1],
        selectedSeason: 1,
      }),
    );
  });
  const bodyRows = renderer.root
    .findAllByType("tr")
    .filter((tr) => collectText(tr).includes("SameName.mkv"));
  assert.equal(bodyRows.length, 2);
  assert.notEqual(collectText(bodyRows[0]), collectText(bodyRows[1]));
  assert.match(collectText(bodyRows[0]), /dup-file-1111/);
  assert.match(collectText(bodyRows[1]), /dup-file-2222/);
  await act(async () => renderer.unmount());
});

test("FingerprintSettingsCard PATCHes only workers so cross-tab pause and resume states are preserved", async (t) => {
  const server = { workers: 1, paused: false };
  const patchCalls = [];
  const makeStatus = () => ({
    paused: server.paused,
    background_paused: false,
    remote_reads_paused: false,
    workers: server.workers,
    active_workers: 0,
    queued_fingerprint: 0,
    running_fingerprint: 0,
    queued_analysis: 0,
    running_analysis: 0,
  });

  const { FingerprintSettingsCard } = loadTsModule(
    "../components/fingerprint-settings-card.tsx",
    {
      "@/lib/api/probe": {
        getFingerprintSettings: async () => ({ ...server }),
        patchFingerprintWorkers: async (workers) => {
          patchCalls.push(workers);
          server.workers = workers;
          return { ...server };
        },
        saveFingerprintSettings: async () => {
          throw new Error("handleSave must use PATCH workers, not full PUT");
        },
        getFingerprintQueueStatus: async () => makeStatus(),
        pauseFingerprintQueue: async () => {
          server.paused = true;
          return makeStatus();
        },
        resumeFingerprintQueue: async () => {
          server.paused = false;
          return makeStatus();
        },
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );

  let cardA;
  let cardB;
  t.after(async () => {
    if (cardA) await act(async () => cardA.unmount());
    if (cardB) await act(async () => cardB.unmount());
  });
  await act(async () => {
    cardA = create(React.createElement(FingerprintSettingsCard));
    cardB = create(React.createElement(FingerprintSettingsCard));
  });

  // Tab A pauses while queue is idle; Tab B saves workers=3 without overwriting paused=true.
  const pauseBtnA = cardA.root.findAllByType("button").find((b) => collectText(b) === "暂停声纹队列");
  await act(async () => {
    await pauseBtnA.props.onClick();
  });
  assert.deepEqual(server, { workers: 1, paused: true });

  const inputB = cardB.root.findByProps({ "aria-label": "声纹检测并发" });
  await act(async () => {
    inputB.props.onChange({ target: { value: "3" } });
  });
  const saveBtnB = cardB.root.findAllByType("button").find((b) => collectText(b) === "保存声纹设置");
  await act(async () => {
    await saveBtnB.props.onClick();
  });
  assert.deepEqual(server, { workers: 3, paused: true });
  assert.deepEqual(patchCalls, [3]);
  const textB1 = collectText(cardB.toJSON());
  assert.match(textB1, /恢复声纹队列/);
  assert.match(textB1, /活动 0\/3/);

  // Tab A resumes; Tab B changes workers=4 -> final state remains running (paused=false).
  const resumeBtnA = cardA.root.findAllByType("button").find((b) => collectText(b) === "恢复声纹队列");
  await act(async () => {
    await resumeBtnA.props.onClick();
  });
  assert.deepEqual(server, { workers: 3, paused: false });

  await act(async () => {
    cardB.root.findByProps({ "aria-label": "声纹检测并发" }).props.onChange({ target: { value: "4" } });
  });
  await act(async () => {
    await cardB.root.findAllByType("button").find((b) => collectText(b) === "保存声纹设置").props.onClick();
  });
  assert.deepEqual(server, { workers: 4, paused: false });
  const textB2 = collectText(cardB.toJSON());
  assert.match(textB2, /暂停声纹队列/);
  assert.match(textB2, /活动 0\/4/);
});

test("FingerprintSettingsCard keeps polling when only analysis is running", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  let polls = 0;
  const { FingerprintSettingsCard } = loadTsModule(
    "../components/fingerprint-settings-card.tsx",
    {
      "@/lib/api/probe": {
        getFingerprintSettings: async () => ({ workers: 1, paused: false }),
        patchFingerprintWorkers: async (workers) => ({ workers, paused: false }),
        getFingerprintQueueStatus: async () => {
          polls += 1;
          return {
            paused: false,
            background_paused: false,
            remote_reads_paused: false,
            workers: 1,
            active_workers: 0,
            queued_fingerprint: 0,
            running_fingerprint: 0,
            queued_analysis: 0,
            running_analysis: polls === 1 ? 1 : 0,
          };
        },
        pauseFingerprintQueue: async () => ({}),
        resumeFingerprintQueue: async () => ({}),
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );
  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(React.createElement(FingerprintSettingsCard));
  });
  assert.match(collectText(renderer.toJSON()), /正在分析 1/);
  await act(async () => {
    t.mock.timers.tick(3000);
    await Promise.resolve();
  });
  assert.equal(polls, 2, "must poll while running_analysis > 0");
  assert.match(collectText(renderer.toJSON()), /正在分析 0/);
});

test("FingerprintSettingsCard polls while idle to discover new tasks, allows cancelling with zero counts, and stops on unmount", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  let polls = 0;
  let cancelCalls = 0;
  let activeFromOtherTab = false;
  const { FingerprintSettingsCard } = loadTsModule(
    "../components/fingerprint-settings-card.tsx",
    {
      "@/lib/api/probe": {
        getFingerprintSettings: async () => ({ workers: 1, paused: false }),
        patchFingerprintWorkers: async (workers) => ({ workers, paused: false }),
        getFingerprintQueueStatus: async () => {
          polls += 1;
          return {
            paused: false,
            background_paused: false,
            remote_reads_paused: false,
            workers: 1,
            active_workers: activeFromOtherTab ? 1 : 0,
            queued_fingerprint: activeFromOtherTab ? 2 : 0,
            running_fingerprint: activeFromOtherTab ? 1 : 0,
            queued_analysis: 0,
            running_analysis: 0,
          };
        },
        pauseFingerprintQueue: async () => ({}),
        resumeFingerprintQueue: async () => ({}),
        cancelFingerprintQueue: async (body) => {
          cancelCalls += 1;
          assert.equal(body.include_running, true);
          activeFromOtherTab = false;
          return { cancelled_units: 1, aborted_running: 0 };
        },
      },
    },
  );

  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(React.createElement(FingerprintSettingsCard));
  });
  assert.equal(polls, 1);

  // Even when all four counts are 0 (e.g. explicit metadata running before fingerprint handoff),
  // cancel button must remain enabled so the user can stop pending fingerprint handoffs.
  const cancelBtn = () =>
    renderer.root.findAllByType("button").find((b) => collectText(b) === "终止声纹任务");
  assert.equal(cancelBtn().props.disabled, false, "cancel button must stay enabled at 0 counts");
  await act(async () => {
    await cancelBtn().props.onClick();
  });
  assert.equal(cancelCalls, 1);
  assert.match(collectText(renderer.toJSON()), /已取消 1 项/);

  // Another tab starts a task while this card is idle: within 24s it must discover and show updated counts.
  const pollsBeforeIdleWait = polls;
  activeFromOtherTab = true;
  await act(async () => {
    t.mock.timers.tick(24_000);
    await Promise.resolve();
  });
  assert.ok(
    polls > pollsBeforeIdleWait,
    `idle card must keep refreshing while visible (before=${pollsBeforeIdleWait}, after=${polls})`,
  );
  assert.match(collectText(renderer.toJSON()), /正在提取 1/);
  assert.match(collectText(renderer.toJSON()), /排队采集 2/);

  // Once task finishes, active 3s poll observes return to 0.
  activeFromOtherTab = false;
  await act(async () => {
    t.mock.timers.tick(3_000);
    await Promise.resolve();
  });
  assert.match(collectText(renderer.toJSON()), /正在提取 0/);

  // Unmount stops all polling.
  await act(async () => renderer.unmount());
  renderer = null;
  const pollsAfterUnmount = polls;
  await act(async () => {
    t.mock.timers.tick(30_000);
    await Promise.resolve();
  });
  assert.equal(polls, pollsAfterUnmount, "unmounted card must stop polling");
});

test("FingerprintSettingsCard confirms paused state from settings when toggle POST fails and ignores stale polls", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  let serverPaused = false;
  let settingsFails = false;
  let saveFails = false;
  let toggleFailsAfterCommit = true;
  let toggleFailsBeforeCommit = false;
  let stalePollGate = null;

  const { FingerprintSettingsCard } = loadTsModule(
    "../components/fingerprint-settings-card.tsx",
    {
      "@/lib/api/probe": {
        getFingerprintSettings: async () => {
          if (settingsFails) throw new Error("settings 503");
          return { workers: 1, paused: serverPaused };
        },
        patchFingerprintWorkers: async (workers) => {
          if (saveFails) throw new Error("HTTP 500 workers save failed");
          return { workers, paused: serverPaused };
        },
        getFingerprintQueueStatus: async () => {
          if (stalePollGate) {
            const gate = stalePollGate;
            stalePollGate = null;
            return gate.promise;
          }
          return {
            paused: serverPaused,
            background_paused: false,
            remote_reads_paused: false,
            workers: 1,
            active_workers: 1,
            queued_fingerprint: 1,
            running_fingerprint: 0,
            queued_analysis: 0,
            running_analysis: 0,
          };
        },
        pauseFingerprintQueue: async () => {
          if (!toggleFailsBeforeCommit) {
            serverPaused = true;
          }
          if (toggleFailsAfterCommit || toggleFailsBeforeCommit) {
            throw new Error("HTTP 503 queue status unavailable");
          }
          return {
            paused: serverPaused,
            background_paused: false,
            remote_reads_paused: false,
            workers: 1,
            active_workers: 1,
            queued_fingerprint: 1,
            running_fingerprint: 0,
            queued_analysis: 0,
            running_analysis: 0,
          };
        },
        resumeFingerprintQueue: async () => {
          serverPaused = false;
          throw new Error("HTTP 503 queue status unavailable");
        },
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );

  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(React.createElement(FingerprintSettingsCard));
  });

  const toggleBtn = () =>
    renderer.root
      .findAllByType("button")
      .find((b) => ["暂停声纹队列", "恢复声纹队列"].includes(collectText(b)));

  // Start a slow poll that will resolve later with stale paused=false.
  const pendingPoll = deferred();
  stalePollGate = pendingPoll;
  await act(async () => {
    t.mock.timers.tick(3_000);
    await Promise.resolve();
  });

  // 1) Pause commits paused=true then returns 503: settings GET confirms paused=true -> button becomes "恢复声纹队列".
  assert.equal(collectText(toggleBtn()), "暂停声纹队列");
  await act(async () => {
    await toggleBtn().props.onClick();
  });
  assert.equal(collectText(toggleBtn()), "恢复声纹队列");
  assert.match(collectText(renderer.toJSON()), /声纹队列已暂停/);
  assert.match(collectText(renderer.toJSON()), /503/);

  // Stale earlier poll resolves with paused=false: must NOT overwrite confirmed paused=true.
  await act(async () => {
    pendingPoll.resolve({
      paused: false,
      background_paused: false,
      remote_reads_paused: false,
      workers: 1,
      active_workers: 1,
      queued_fingerprint: 1,
      running_fingerprint: 0,
      queued_analysis: 0,
      running_analysis: 0,
    });
    await Promise.resolve();
  });
  assert.equal(collectText(toggleBtn()), "恢复声纹队列");

  // 2) Resume commits paused=false then returns 503: settings GET confirms paused=false -> button becomes "暂停声纹队列".
  await act(async () => {
    await toggleBtn().props.onClick();
  });
  assert.equal(collectText(toggleBtn()), "暂停声纹队列");
  assert.match(collectText(renderer.toJSON()), /声纹队列已启用/);

  // 3) Pause fails BEFORE commit (server remains paused=false): settings GET confirms server truth paused=false.
  toggleFailsBeforeCommit = true;
  await act(async () => {
    await toggleBtn().props.onClick();
  });
  assert.equal(collectText(toggleBtn()), "暂停声纹队列");

  // 4) Both POST and settings GET fail: shows unconfirmed state + retry reload button.
  settingsFails = true;
  await act(async () => {
    await toggleBtn().props.onClick();
  });
  const textUnconfirmed = collectText(renderer.toJSON());
  assert.match(textUnconfirmed, /待确认/);
  const findRetryBtn = () =>
    renderer.root
      .findAllByType("button")
      .find((b) => collectText(b).includes("重试"));
  assert.ok(findRetryBtn(), "must offer reload button when settings confirmation also fails");

  // 5) Next poll succeeds with authoritative paused=true: badge, button, retry button, and unconfirmed warning all reconcile.
  serverPaused = true;
  await act(async () => {
    t.mock.timers.tick(3_000);
    await Promise.resolve();
    await Promise.resolve();
  });
  const textRecoveredPaused = collectText(renderer.toJSON());
  assert.equal(collectText(toggleBtn()), "恢复声纹队列");
  assert.match(textRecoveredPaused, /声纹队列已暂停/);
  assert.doesNotMatch(textRecoveredPaused, /待确认/);
  assert.equal(findRetryBtn(), undefined, "retry button must disappear once queue status is reconfirmed");

  // 6) Trigger unconfirmed again, then next poll returns authoritative paused=false: badge, button, and warning all reconcile.
  await act(async () => {
    await toggleBtn().props.onClick();
  });
  assert.match(collectText(renderer.toJSON()), /待确认/);
  serverPaused = false;
  await act(async () => {
    t.mock.timers.tick(3_000);
    await Promise.resolve();
    await Promise.resolve();
  });
  const textRecoveredRunning = collectText(renderer.toJSON());
  assert.equal(collectText(toggleBtn()), "暂停声纹队列");
  assert.match(textRecoveredRunning, /声纹队列已启用/);
  assert.doesNotMatch(textRecoveredRunning, /待确认/);
  assert.equal(findRetryBtn(), undefined);

  // 7) Independent settings save error must remain visible across subsequent successful queue polls.
  saveFails = true;
  const workersInput = renderer.root.findByProps({ "aria-label": "声纹检测并发" });
  await act(async () => {
    workersInput.props.onChange({ target: { value: "2" } });
  });
  const saveBtn = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "保存声纹设置");
  await act(async () => {
    await saveBtn.props.onClick();
  });
  assert.match(collectText(renderer.toJSON()), /保存声纹设置失败：HTTP 500 workers save failed/);

  await act(async () => {
    t.mock.timers.tick(3_000);
    await Promise.resolve();
    await Promise.resolve();
  });
  assert.match(
    collectText(renderer.toJSON()),
    /保存声纹设置失败：HTTP 500 workers save failed/,
    "successful queue poll must not clear an independent settings save error",
  );
});

test("MarkerControlPanel tracks detect to terminal state even after initial 503 diagnostics failure", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout", "setInterval"] });

  const makeDiag = (season, active, status) => ({
    media_id: "media-503",
    season,
    active,
    paused: false,
    job: status
      ? {
          id: `job-503-s${season}`,
          kind: "marker_refresh",
          season,
          status,
          total: 2,
          completed: active ? 1 : 2,
          succeeded: active ? 1 : 2,
          failed: 0,
          error: null,
          elapsed_ms: 200,
          phase: active ? "capturing" : "succeeded",
          sampling_mode: "full_window",
        }
      : null,
    episodes: [],
  });

  for (const scenario of [
    { receiptKind: "queued", sequence: ["idle", "503", "running", "succeeded"] },
    { receiptKind: "already_running", sequence: ["idle", "503", "running", "succeeded"] },
    { receiptKind: "queued", sequence: ["idle", "503", "succeeded"] },
  ]) {
    let idx = 0;
    let changedCount = 0;
    const { MarkerControlPanel } = loadTsModule(
      "../components/library-item/marker-control-panel.tsx",
      {
        "@/lib/api/libraries": {
          fetchSeasonMarkers: async (_lib, _mid, season) => {
            const step = scenario.sequence[Math.min(idx, scenario.sequence.length - 1)];
            idx += 1;
            if (step === "503") throw new Error("HTTP 503 service unavailable");
            if (step === "idle") return makeDiag(season, false, null);
            if (step === "running") return makeDiag(season, true, "running");
            return makeDiag(season, false, "succeeded");
          },
          detectItemMarkers: async () => ({
            queued: scenario.receiptKind === "queued",
            already_running: scenario.receiptKind === "already_running",
            skipped_multi_unit: 0,
            job: null,
          }),
          saveManualMarker: async () => ({}),
          deleteManualMarker: async () => ({ deleted: true }),
        },
        "@/lib/api/probe": {
          cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
        },
      },
    );

    let renderer;
    await act(async () => {
      renderer = create(
        React.createElement(MarkerControlPanel, {
          libraryId: "lib-503",
          mediaItemId: "media-503",
          seasons: [1, 2],
          selectedSeason: 1,
          onChanged: () => {
            changedCount += 1;
          },
        }),
      );
    });

    const detectBtn = renderer.root
      .findAllByType("button")
      .find((b) => collectText(b) === "检测本季");
    await act(async () => {
      await detectBtn.props.onClick();
    });
    assert.match(collectText(renderer.toJSON()), /HTTP 503/);

    for (let tick = 0; tick < 2; tick += 1) {
      await act(async () => {
        t.mock.timers.tick(2000);
        await Promise.resolve();
      });
    }
    const doneText = collectText(renderer.toJSON());
    assert.doesNotMatch(doneText, /HTTP 503/, "error must clear after successful diagnostics load");
    assert.match(doneText, /已完成/);
    assert.equal(changedCount, 1, `${scenario.receiptKind} (${scenario.sequence.join("->")}): onChanged once`);

    // Advancing 10s after terminal state must not poll or fire onChanged again.
    const fetchesAtTerminal = idx;
    await act(async () => {
      t.mock.timers.tick(10_000);
      await Promise.resolve();
    });
    assert.equal(changedCount, 1);
    assert.equal(idx, fetchesAtTerminal, "must stop polling once terminal state is reached");

    await act(async () => renderer.unmount());
  }

  // Season switch after 503 cancels old scope tracking and never fires onChanged for old season.
  let changedSwitch = 0;
  let s1Calls = 0;
  const { MarkerControlPanel } = loadTsModule(
    "../components/library-item/marker-control-panel.tsx",
    {
      "@/lib/api/libraries": {
        fetchSeasonMarkers: async (_lib, _mid, season) => {
          if (season === 1) {
            s1Calls += 1;
            if (s1Calls === 1) return makeDiag(1, false, null);
            throw new Error("HTTP 503 season 1");
          }
          return makeDiag(2, false, null);
        },
        detectItemMarkers: async () => ({
          queued: true,
          already_running: false,
          skipped_multi_unit: 0,
          job: null,
        }),
        saveManualMarker: async () => ({}),
        deleteManualMarker: async () => ({ deleted: true }),
      },
      "@/lib/api/probe": {
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );
  let rendererSwitch;
  await act(async () => {
    rendererSwitch = create(
      React.createElement(MarkerControlPanel, {
        libraryId: "lib-503-sw",
        mediaItemId: "media-503",
        seasons: [1, 2],
        selectedSeason: 1,
        onChanged: () => {
          changedSwitch += 1;
        },
      }),
    );
  });
  await act(async () => {
    await rendererSwitch.root
      .findAllByType("button")
      .find((b) => collectText(b) === "检测本季")
      .props.onClick();
  });
  await act(async () => {
    rendererSwitch.root
      .findByProps({ "aria-label": "检测季选择" })
      .props.onChange({ target: { value: "2" } });
    await Promise.resolve();
  });
  await act(async () => {
    t.mock.timers.tick(6000);
    await Promise.resolve();
  });
  assert.equal(changedSwitch, 0, "season switch must cancel old 503 pending tracking");
  await act(async () => rendererSwitch.unmount());
});

test("MarkerControlPanel refreshes persisted markers and notifies onChanged once after partial season cloud sync 503", async (t) => {
  let e01Marker = null;
  let fetchCount = 0;
  let failReloadOnce = false;
  let changedCount = 0;

  const makeDiag = (season) => ({
    media_id: "media-cloud-partial",
    season,
    active: false,
    paused: false,
    job: null,
    episodes: [
      {
        file_id: "f-e01",
        file_name: "Show.S01E01.mkv",
        season,
        episode: 1,
        duration_ms: 2_400_000,
        multi_unit: false,
        marker: e01Marker,
        detection: null,
      },
      {
        file_id: "f-e02",
        file_name: "Show.S01E02.mkv",
        season,
        episode: 2,
        duration_ms: 2_400_000,
        multi_unit: false,
        marker: null,
        detection: null,
      },
    ],
  });

  const { MarkerControlPanel } = loadTsModule(
    "../components/library-item/marker-control-panel.tsx",
    {
      "@/lib/api/libraries": {
        fetchSeasonMarkers: async (_lib, _mid, season) => {
          fetchCount += 1;
          if (failReloadOnce) {
            failReloadOnce = false;
            throw new Error("diagnostics reload timeout");
          }
          return makeDiag(season);
        },
        detectItemMarkers: async (_lib, _mid, payload) => {
          if (payload.mode === "theintrodb_only") {
            e01Marker = {
              intro_start_ms: 10_000,
              intro_end_ms: 40_000,
              outro_start_ms: null,
              outro_end_ms: null,
              source: "theintrodb",
              locked: false,
            };
            throw new Error("TheIntroDB 503 upstream failure");
          }
          throw new Error("queue full 503");
        },
        saveManualMarker: async () => ({}),
        deleteManualMarker: async () => ({ deleted: true }),
      },
      "@/lib/api/probe": {
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );

  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(
      React.createElement(MarkerControlPanel, {
        libraryId: "lib-cloud",
        mediaItemId: "media-cloud-partial",
        seasons: [1, 2],
        selectedSeason: 1,
        selectedFileId: "f-e01",
        onChanged: () => {
          changedCount += 1;
        },
      }),
    );
  });
  assert.equal(fetchCount, 1);
  assert.equal(changedCount, 0);

  // Switch to theintrodb_only and trigger season sync: E01 persists before E02 fails with 503.
  const modeSelect = renderer.root.findByProps({ "aria-label": "片头片尾检测策略" });
  await act(async () => {
    modeSelect.props.onChange({ target: { value: "theintrodb_only" } });
  });
  const detectBtn = () =>
    renderer.root.findAllByType("button").find((b) => collectText(b) === "检测本季");
  await act(async () => {
    await detectBtn().props.onClick();
  });

  const text = collectText(renderer.toJSON());
  assert.equal(fetchCount, 2, "must reload diagnostics after partial cloud sync failure");
  assert.equal(changedCount, 1, "must notify parent chapters refresh once");
  assert.match(text, /503/, "original 503 error must remain visible after reload");
  assert.match(text, /0:10\s*[-–~]\s*0:40|00:10\s*[-–~]\s*00:40/, "persisted E01 range must render");

  // If diagnostics reload fails after cloud sync 503, original error stays visible and retry remains available.
  failReloadOnce = true;
  await act(async () => {
    await detectBtn().props.onClick();
  });
  const failReloadText = collectText(renderer.toJSON());
  assert.match(failReloadText, /503/);
  assert.match(failReloadText, /diagnostics reload timeout/);
  const refreshBtn = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "刷新诊断");
  assert.equal(refreshBtn.props.disabled, false);
  await act(async () => {
    await refreshBtn.props.onClick();
  });
  assert.doesNotMatch(collectText(renderer.toJSON()), /diagnostics reload timeout/);

  // Regular fingerprint enqueue failure keeps original error and does NOT trigger extra reload or onChanged.
  const fetchesBeforeFpFail = fetchCount;
  const changedBeforeFpFail = changedCount;
  await act(async () => {
    modeSelect.props.onChange({ target: { value: "reuse_valid" } });
  });
  await act(async () => {
    await detectBtn().props.onClick();
  });
  assert.match(collectText(renderer.toJSON()), /queue full 503/);
  assert.equal(fetchCount, fetchesBeforeFpFail);
  assert.equal(changedCount, changedBeforeFpFail);
});

test("MarkerControlPanel suppresses stale cloud sync failure callbacks across season switch and unmount, and notifies once on success", async (t) => {
  // 1) Season switch while cloud sync POST is pending.
  const postGate = deferred();
  let changedSwitchPost = 0;
  let reloadGate = null;
  let fetchCalls = 0;
  const makePanel = (detectImpl, fetchImpl) =>
    loadTsModule("../components/library-item/marker-control-panel.tsx", {
      "@/lib/api/libraries": {
        fetchSeasonMarkers: fetchImpl,
        detectItemMarkers: detectImpl,
        saveManualMarker: async () => ({}),
        deleteManualMarker: async () => ({ deleted: true }),
      },
      "@/lib/api/probe": {
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    });

  const { MarkerControlPanel: Panel1 } = makePanel(
    async () => postGate.promise,
    async (_lib, _mid, season) => {
      fetchCalls += 1;
      return { media_id: "m-sw", season, active: false, paused: false, job: null, episodes: [] };
    },
  );
  let r1;
  t.after(async () => {
    if (r1) await act(async () => r1.unmount());
  });
  await act(async () => {
    r1 = create(
      React.createElement(Panel1, {
        libraryId: "lib-sw",
        mediaItemId: "m-sw",
        seasons: [1, 2],
        selectedSeason: 1,
        onChanged: () => {
          changedSwitchPost += 1;
        },
      }),
    );
  });
  await act(async () => {
    r1.root.findByProps({ "aria-label": "片头片尾检测策略" }).props.onChange({
      target: { value: "theintrodb_only" },
    });
  });
  let clickPromise;
  await act(async () => {
    clickPromise = r1.root
      .findAllByType("button")
      .find((b) => collectText(b) === "检测本季")
      .props.onClick();
    await Promise.resolve();
  });
  await act(async () => {
    r1.root.findByProps({ "aria-label": "检测季选择" }).props.onChange({ target: { value: "2" } });
    await Promise.resolve();
  });
  await act(async () => {
    postGate.reject(new Error("old season 503"));
    await clickPromise;
  });
  assert.equal(changedSwitchPost, 0);
  assert.doesNotMatch(collectText(r1.toJSON()), /old season 503/);
  await act(async () => r1.unmount());
  r1 = null;

  // 2) Unmount while diagnostics reload after cloud sync failure is pending.
  let changedUnmount = 0;
  let unmountFetchIdx = 0;
  reloadGate = deferred();
  const { MarkerControlPanel: Panel2 } = makePanel(
    async () => {
      throw new Error("unmount 503");
    },
    async (_lib, _mid, season) => {
      unmountFetchIdx += 1;
      if (unmountFetchIdx === 1) {
        return { media_id: "m-un", season, active: false, paused: false, job: null, episodes: [] };
      }
      return reloadGate.promise;
    },
  );
  let r2;
  await act(async () => {
    r2 = create(
      React.createElement(Panel2, {
        libraryId: "lib-un",
        mediaItemId: "m-un",
        seasons: [1],
        selectedSeason: 1,
        onChanged: () => {
          changedUnmount += 1;
        },
      }),
    );
  });
  await act(async () => {
    r2.root.findByProps({ "aria-label": "片头片尾检测策略" }).props.onChange({
      target: { value: "theintrodb_only" },
    });
  });
  let p2;
  await act(async () => {
    p2 = r2.root
      .findAllByType("button")
      .find((b) => collectText(b) === "检测本季")
      .props.onClick();
    await Promise.resolve();
  });
  await act(async () => {
    r2.unmount();
  });
  await act(async () => {
    reloadGate.resolve({
      media_id: "m-un",
      season: 1,
      active: false,
      paused: false,
      job: null,
      episodes: [],
    });
    await p2;
  });
  assert.equal(changedUnmount, 0, "unmounted panel must not fire onChanged");

  // 3) Successful cloud sync still triggers onChanged exactly once.
  let changedSuccess = 0;
  const { MarkerControlPanel: Panel3 } = makePanel(
    async () => ({ queued: false, already_running: false, skipped_multi_unit: 0, updated_episodes: 2 }),
    async (_lib, _mid, season) => ({
      media_id: "m-ok",
      season,
      active: false,
      paused: false,
      job: null,
      episodes: [],
    }),
  );
  let r3;
  await act(async () => {
    r3 = create(
      React.createElement(Panel3, {
        libraryId: "lib-ok",
        mediaItemId: "m-ok",
        seasons: [1],
        selectedSeason: 1,
        onChanged: () => {
          changedSuccess += 1;
        },
      }),
    );
  });
  await act(async () => {
    r3.root.findByProps({ "aria-label": "片头片尾检测策略" }).props.onChange({
      target: { value: "theintrodb_only" },
    });
  });
  await act(async () => {
    await r3.root
      .findAllByType("button")
      .find((b) => collectText(b) === "检测本季")
      .props.onClick();
  });
  assert.equal(changedSuccess, 1);
  assert.ok(fetchCalls >= 2);
  await act(async () => r3.unmount());
});

test("FingerprintSettingsCard skips polling and visibilitychange during pause/resume mutation so receipts are never dropped", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  let serverPaused = false;
  let pollCalls = 0;
  let pauseGate = null;
  let resumeGate = null;
  let confirmGate = null;
  let failPoll = false;
  let nextPollGate = null;

  const listeners = new Map();
  const prevDoc = globalThis.document;
  globalThis.document = {
    visibilityState: "visible",
    addEventListener: (name, fn) => {
      const set = listeners.get(name) ?? new Set();
      set.add(fn);
      listeners.set(name, set);
    },
    removeEventListener: (name, fn) => {
      listeners.get(name)?.delete(fn);
    },
  };
  const emitVisibility = (state) => {
    globalThis.document.visibilityState = state;
    for (const fn of listeners.get("visibilitychange") ?? []) fn();
  };

  const makeStatus = (paused) => ({
    paused,
    background_paused: false,
    remote_reads_paused: false,
    workers: 1,
    active_workers: 0,
    queued_fingerprint: 0,
    running_fingerprint: 0,
    queued_analysis: 0,
    running_analysis: 0,
  });

  const { FingerprintSettingsCard } = loadTsModule(
    "../components/fingerprint-settings-card.tsx",
    {
      "@/lib/api/probe": {
        getFingerprintSettings: async () => {
          if (confirmGate) {
            const g = confirmGate;
            confirmGate = null;
            return g.promise;
          }
          return { workers: 1, paused: serverPaused };
        },
        patchFingerprintWorkers: async (workers) => ({ workers, paused: serverPaused }),
        getFingerprintQueueStatus: async () => {
          pollCalls += 1;
          if (nextPollGate) {
            const g = nextPollGate;
            nextPollGate = null;
            return g.promise;
          }
          if (failPoll) throw new Error("poll 503");
          return makeStatus(serverPaused);
        },
        pauseFingerprintQueue: async () => {
          if (pauseGate) {
            const g = pauseGate;
            pauseGate = null;
            return g.promise;
          }
          serverPaused = true;
          return makeStatus(true);
        },
        resumeFingerprintQueue: async () => {
          if (resumeGate) {
            const g = resumeGate;
            resumeGate = null;
            return g.promise;
          }
          serverPaused = false;
          return makeStatus(false);
        },
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );

  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
    globalThis.document = prevDoc;
  });
  await act(async () => {
    renderer = create(React.createElement(FingerprintSettingsCard));
  });

  const toggleBtn = () =>
    renderer.root
      .findAllByType("button")
      .find((b) => ["暂停声纹队列", "恢复声纹队列"].includes(collectText(b)));
  assert.equal(collectText(toggleBtn()), "暂停声纹队列");

  // 1) Pause POST pending across 10s idle tick + visibilitychange: poll must be skipped, POST receipt applied immediately.
  const p1 = deferred();
  pauseGate = p1;
  const pollsBeforePause = pollCalls;
  let pauseClick;
  await act(async () => {
    pauseClick = toggleBtn().props.onClick();
    await Promise.resolve();
  });
  await act(async () => {
    t.mock.timers.tick(10_000);
    emitVisibility("visible");
    await Promise.resolve();
  });
  assert.equal(pollCalls, pollsBeforePause, "polling and visibilitychange must skip while pause POST is in flight");
  await act(async () => {
    serverPaused = true;
    p1.resolve(makeStatus(true));
    await pauseClick;
  });
  assert.equal(
    collectText(toggleBtn()),
    "恢复声纹队列",
    "pause receipt must immediately update button before next poll",
  );

  // 2) An earlier in-flight poll that started BEFORE resume resolves stale AFTER resume succeeds -> ignored.
  const stalePoll = deferred();
  nextPollGate = stalePoll;
  await act(async () => {
    t.mock.timers.tick(10_000);
    await Promise.resolve();
  });
  const r1 = deferred();
  resumeGate = r1;
  let resumeClick;
  await act(async () => {
    resumeClick = toggleBtn().props.onClick();
    await Promise.resolve();
  });
  // Failed visibilitychange / timer tick during resume must not interfere.
  failPoll = true;
  await act(async () => {
    t.mock.timers.tick(10_000);
    emitVisibility("visible");
    await Promise.resolve();
  });
  await act(async () => {
    serverPaused = false;
    r1.resolve(makeStatus(false));
    await resumeClick;
  });
  assert.equal(collectText(toggleBtn()), "暂停声纹队列");
  await act(async () => {
    stalePoll.resolve(makeStatus(true));
    await Promise.resolve();
  });
  assert.equal(collectText(toggleBtn()), "暂停声纹队列", "stale poll must not overwrite resume receipt");

  // 3) POST fails after commit -> confirm GET pending across 10s tick + visibilitychange -> confirm GET still wins,
  //    then subsequent poll reflects external change from another terminal.
  failPoll = false;
  const p2 = deferred();
  const c2 = deferred();
  pauseGate = p2;
  confirmGate = c2;
  let failClick;
  await act(async () => {
    failClick = toggleBtn().props.onClick();
    await Promise.resolve();
  });
  const pollsBeforeConfirm = pollCalls;
  await act(async () => {
    serverPaused = true;
    p2.reject(new Error("HTTP 503 queue status unavailable"));
    await Promise.resolve();
    t.mock.timers.tick(10_000);
    emitVisibility("visible");
    await Promise.resolve();
  });
  assert.equal(pollCalls, pollsBeforeConfirm, "polling must stay skipped while confirm GET is in flight");
  await act(async () => {
    c2.resolve({ workers: 1, paused: true });
    await failClick;
  });
  assert.equal(collectText(toggleBtn()), "恢复声纹队列");

  // After mutation settles, external change (paused -> false) is picked up by next poll.
  serverPaused = false;
  await act(async () => {
    t.mock.timers.tick(10_000);
    await Promise.resolve();
  });
  assert.equal(collectText(toggleBtn()), "暂停声纹队列");

  // 4) Unmount while pause POST is pending must safely ignore late resolution.
  const p3 = deferred();
  pauseGate = p3;
  let unmountClick;
  await act(async () => {
    unmountClick = toggleBtn().props.onClick();
    await Promise.resolve();
  });
  await act(async () => renderer.unmount());
  renderer = null;
  await act(async () => {
    p3.resolve(makeStatus(true));
    await unmountClick;
  });
});

test("FingerprintSettingsCard syncs remote worker count when clean and preserves dirty or empty local draft", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  let serverWorkers = 1;
  const savedPayloads = [];

  const { FingerprintSettingsCard } = loadTsModule(
    "../components/fingerprint-settings-card.tsx",
    {
      "@/lib/api/probe": {
        getFingerprintSettings: async () => ({ workers: serverWorkers, paused: false }),
        patchFingerprintWorkers: async (workers) => {
          savedPayloads.push(workers);
          serverWorkers = workers;
          return { workers, paused: false };
        },
        getFingerprintQueueStatus: async () => ({
          paused: false,
          background_paused: false,
          remote_reads_paused: false,
          workers: serverWorkers,
          active_workers: 0,
          queued_fingerprint: 0,
          running_fingerprint: 0,
          queued_analysis: 0,
          running_analysis: 0,
        }),
        pauseFingerprintQueue: async () => ({}),
        resumeFingerprintQueue: async () => ({}),
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );

  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(React.createElement(FingerprintSettingsCard));
  });

  const input = () => renderer.root.findByProps({ "aria-label": "声纹检测并发" });
  const saveBtn = () =>
    renderer.root.findAllByType("button").find((b) => collectText(b) === "保存声纹设置");

  // 1) Clean form adopts remote worker update (1 -> 3), save stays disabled, typing 1 enables save.
  assert.equal(input().props.value, 1);
  assert.equal(saveBtn().props.disabled, true);
  serverWorkers = 3;
  await act(async () => {
    t.mock.timers.tick(10_000);
    await Promise.resolve();
  });
  assert.equal(input().props.value, 3, "clean form must sync remote workers");
  assert.equal(saveBtn().props.disabled, true, "synced clean form must keep save disabled");

  await act(async () => {
    input().props.onChange({ target: { value: "1" } });
  });
  assert.equal(input().props.value, 1);
  assert.equal(saveBtn().props.disabled, false, "changing synced input back to 1 must enable save");
  await act(async () => {
    await saveBtn().props.onClick();
  });
  assert.deepEqual(savedPayloads, [1]);
  assert.equal(saveBtn().props.disabled, true);

  // 2) Dirty draft (saved 1, local draft 2): remote updates to 3 -> keep 2 & keep save enabled.
  await act(async () => {
    input().props.onChange({ target: { value: "2" } });
  });
  assert.equal(saveBtn().props.disabled, false);
  serverWorkers = 3;
  await act(async () => {
    t.mock.timers.tick(10_000);
    await Promise.resolve();
  });
  assert.equal(input().props.value, 2, "dirty draft must not be clobbered by remote update");
  assert.equal(saveBtn().props.disabled, false, "dirty draft vs remote 3 must keep save enabled");

  // 3) Remote updates to 2 matching local draft -> draft stays 2 and dirty clears (save disabled).
  serverWorkers = 2;
  await act(async () => {
    t.mock.timers.tick(10_000);
    await Promise.resolve();
  });
  assert.equal(input().props.value, 2);
  assert.equal(saveBtn().props.disabled, true, "matching remote workers must clear dirty state");

  // 4) User clears input ("") -> stays empty & invalid even if remote updates workers.
  await act(async () => {
    input().props.onChange({ target: { value: "" } });
  });
  assert.equal(input().props.value, "");
  assert.equal(saveBtn().props.disabled, true);
  serverWorkers = 4;
  await act(async () => {
    t.mock.timers.tick(10_000);
    await Promise.resolve();
  });
  assert.equal(input().props.value, "", "cleared empty draft must not be overwritten by poll");
  assert.equal(saveBtn().props.disabled, true, "cleared empty draft must stay invalid/disabled");
});

test("FingerprintSettingsCard reports stats refresh failure separately after cancel succeeds and retries GET only", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  let cancelCalls = 0;
  let failPost = false;
  let failStatusGet = false;
  let queuedCount = 2;

  const { FingerprintSettingsCard } = loadTsModule(
    "../components/fingerprint-settings-card.tsx",
    {
      "@/lib/api/probe": {
        getFingerprintSettings: async () => ({ workers: 1, paused: false }),
        patchFingerprintWorkers: async (workers) => ({ workers, paused: false }),
        getFingerprintQueueStatus: async () => {
          if (failStatusGet) throw new Error("HTTP 503 stats unavailable");
          return {
            paused: false,
            background_paused: false,
            remote_reads_paused: false,
            workers: 1,
            active_workers: 0,
            queued_fingerprint: queuedCount,
            running_fingerprint: 0,
            queued_analysis: 0,
            running_analysis: 0,
          };
        },
        pauseFingerprintQueue: async () => ({}),
        resumeFingerprintQueue: async () => ({}),
        cancelFingerprintQueue: async () => {
          cancelCalls += 1;
          if (failPost) throw new Error("HTTP 500 cancel failed");
          queuedCount = 0;
          return { cancelled_units: 2, aborted_running: 1 };
        },
      },
    },
  );

  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(React.createElement(FingerprintSettingsCard));
  });

  const cancelBtn = () =>
    renderer.root.findAllByType("button").find((b) => collectText(b) === "终止声纹任务");

  // 1) POST succeeds ({cancelled_units:2, aborted_running:1}), follow-up GET fails with 503.
  failStatusGet = true;
  await act(async () => {
    await cancelBtn().props.onClick();
  });
  assert.equal(cancelCalls, 1);
  const statusEl = renderer.root.findByProps({ role: "status" });
  const alertEl = renderer.root.findByProps({ role: "alert" });
  assert.match(collectText(statusEl), /已取消 2 项.*终止 1 项/);
  assert.doesNotMatch(
    collectText(alertEl),
    /终止声纹任务失败/,
    "alert must NOT claim cancel failed when POST succeeded",
  );
  assert.match(collectText(alertEl), /统计|刷新/);

  // 2) Clicking Retry performs GET-only refresh (NO second cancel POST) and clears the stats error.
  failStatusGet = false;
  const retryBtn = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b).includes("重试"));
  assert.ok(retryBtn, "must offer retry button to refresh stats after cancel GET failure");
  await act(async () => {
    await retryBtn.props.onClick();
  });
  assert.equal(cancelCalls, 1, "retry refresh must NOT send a second cancel POST");
  assert.equal(renderer.root.findAllByProps({ role: "alert" }).length, 0);
  assert.match(collectText(renderer.toJSON()), /排队采集 0/);

  // 3) Poll recovery also clears stats error after another cancel + failed GET.
  failStatusGet = true;
  await act(async () => {
    await cancelBtn().props.onClick();
  });
  assert.equal(cancelCalls, 2);
  assert.equal(renderer.root.findAllByProps({ role: "alert" }).length, 1);
  failStatusGet = false;
  await act(async () => {
    t.mock.timers.tick(10_000);
    await Promise.resolve();
  });
  assert.equal(renderer.root.findAllByProps({ role: "alert" }).length, 0);

  // 4) When POST itself fails, preserve the cancel-failure error and emit no success status.
  failPost = true;
  await act(async () => {
    await cancelBtn().props.onClick();
  });
  assert.equal(renderer.root.findAllByProps({ role: "status" }).length, 0);
  assert.match(collectText(renderer.root.findByProps({ role: "alert" })), /终止声纹任务失败/);
});

test("FingerprintSettingsCard retry reload preserves dirty or empty worker draft and syncs when clean", async (t) => {
  let serverWorkers = 1;
  let serverPaused = false;
  let failSettings = false;
  let settingsGate = null;

  const { FingerprintSettingsCard } = loadTsModule(
    "../components/fingerprint-settings-card.tsx",
    {
      "@/lib/api/probe": {
        getFingerprintSettings: async () => {
          if (settingsGate) {
            const g = settingsGate;
            settingsGate = null;
            return g.promise;
          }
          if (failSettings) throw new Error("settings 503");
          return { workers: serverWorkers, paused: serverPaused };
        },
        patchFingerprintWorkers: async (workers) => {
          serverWorkers = workers;
          return { workers, paused: serverPaused };
        },
        getFingerprintQueueStatus: async () => ({
          paused: serverPaused,
          background_paused: false,
          remote_reads_paused: false,
          workers: serverWorkers,
          active_workers: 0,
          queued_fingerprint: 0,
          running_fingerprint: 0,
          queued_analysis: 0,
          running_analysis: 0,
        }),
        pauseFingerprintQueue: async () => {
          throw new Error("toggle 503");
        },
        resumeFingerprintQueue: async () => {
          throw new Error("toggle 503");
        },
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );

  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(React.createElement(FingerprintSettingsCard));
  });

  const input = () => renderer.root.findByProps({ "aria-label": "声纹检测并发" });
  const saveBtn = () =>
    renderer.root.findAllByType("button").find((b) => collectText(b) === "保存声纹设置");
  const toggleBtn = () =>
    renderer.root
      .findAllByType("button")
      .find((b) => ["暂停声纹队列", "恢复声纹队列"].includes(collectText(b)));
  const retryBtn = () =>
    renderer.root.findAllByType("button").find((b) => collectText(b).includes("重试"));

  // 1) Edit saved 1 -> 4; fail pause POST + confirm settings GET; click Retry -> draft 4 preserved!
  await act(async () => {
    input().props.onChange({ target: { value: "4" } });
  });
  assert.equal(input().props.value, 4);
  assert.equal(saveBtn().props.disabled, false);

  failSettings = true;
  await act(async () => {
    await toggleBtn().props.onClick();
  });
  assert.ok(retryBtn(), "must show retry button when both toggle and confirm GET fail");

  failSettings = false;
  serverPaused = true;
  await act(async () => {
    await retryBtn().props.onClick();
  });
  assert.equal(input().props.value, 4, "retry reload must preserve unsaved draft 4");
  assert.equal(saveBtn().props.disabled, false, "save must stay enabled for unsaved draft 4");
  assert.equal(collectText(toggleBtn()), "恢复声纹队列");

  // 2) Remote updates to 4 matching local draft -> retry reload clears dirty (save disabled).
  failSettings = true;
  await act(async () => {
    await toggleBtn().props.onClick();
  });
  failSettings = false;
  serverWorkers = 4;
  await act(async () => {
    await retryBtn().props.onClick();
  });
  assert.equal(input().props.value, 4);
  assert.equal(saveBtn().props.disabled, true, "matching remote value must clear dirty");

  // 3) Clean form (saved 4, draft 4): remote changes to 2 -> retry reload adopts 2 cleanly.
  failSettings = true;
  await act(async () => {
    await toggleBtn().props.onClick();
  });
  failSettings = false;
  serverWorkers = 2;
  await act(async () => {
    await retryBtn().props.onClick();
  });
  assert.equal(input().props.value, 2, "clean form must adopt remote workers on retry reload");
  assert.equal(saveBtn().props.disabled, true);

  // 4) Cleared empty input ("") stays empty & invalid across retry reload.
  await act(async () => {
    input().props.onChange({ target: { value: "" } });
  });
  failSettings = true;
  await act(async () => {
    await toggleBtn().props.onClick();
  });
  failSettings = false;
  serverWorkers = 5;
  await act(async () => {
    await retryBtn().props.onClick();
  });
  assert.equal(input().props.value, "");
  assert.equal(saveBtn().props.disabled, true);

  // 5) Unmount while retry reload is pending must ignore late resolution safely.
  failSettings = true;
  await act(async () => {
    await toggleBtn().props.onClick();
  });
  failSettings = false;
  const pendingRetry = deferred();
  settingsGate = pendingRetry;
  let retryPromise;
  await act(async () => {
    retryPromise = retryBtn().props.onClick();
    await Promise.resolve();
  });
  await act(async () => renderer.unmount());
  renderer = null;
  await act(async () => {
    pendingRetry.resolve({ workers: 6, paused: false });
    await retryPromise;
  });
});

test("MarkerControlPanel binds file_version across polling, preserves draft on 409 conflict, and passes row file_version on save/unlock/delete", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  let currentFileVersion = "1:vA";
  let currentActive = true;
  const savedPayloads = [];
  const deletedTargets = [];

  const { MarkerControlPanel } = loadTsModule(
    "../components/library-item/marker-control-panel.tsx",
    {
      "@/lib/api/libraries": {
        fetchSeasonMarkers: async () => ({
          media_id: "tv-ver",
          season: 1,
          active: currentActive,
          paused: false,
          job: null,
          episodes: [
            {
              file_id: "f-1",
              file_version: currentFileVersion,
              file_name: "Show.S01E01.mkv",
              season: 1,
              episode: 1,
              duration_ms: 1_500_000,
              multi_unit: false,
              marker: {
                intro_start_ms: 10_000,
                intro_end_ms: 40_000,
                outro_start_ms: null,
                outro_end_ms: null,
                source: "manual",
                locked: true,
                updated_at: 100,
              },
              detection: null,
            },
          ],
        }),
        detectItemMarkers: async () => ({
          queued: false,
          already_running: false,
          skipped_multi_unit: 0,
          job: null,
        }),
        saveManualMarker: async (_lib, _media, body) => {
          savedPayloads.push(body);
          if (body.file_version !== currentFileVersion) {
            const err = new Error("源文件版本已变更");
            err.status = 409;
            err.details = { error: { code: "chapters.source_changed" } };
            throw err;
          }
          return {
            intro_start_ms: body.intro_start_ms ?? null,
            intro_end_ms: body.intro_end_ms ?? null,
            outro_start_ms: body.outro_start_ms ?? null,
            outro_end_ms: body.outro_end_ms ?? null,
            source: "manual",
            locked: body.locked,
            updated_at: 200,
          };
        },
        deleteManualMarker: async (_lib, _media, target) => {
          deletedTargets.push(target);
          return { deleted: true };
        },
      },
      "@/lib/api/probe": {
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );

  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(
      React.createElement(MarkerControlPanel, {
        libraryId: "lib-1",
        mediaItemId: "tv-ver",
        seasons: [1],
        isTv: true,
        selectedSeason: 1,
      }),
    );
  });

  // 1. Open edit form on version 1:vA and enter custom time draft.
  const editBtn = () =>
    renderer.root.findAllByType("button").find((b) => collectText(b) === "编辑/锁定");
  await act(async () => {
    editBtn().props.onClick();
  });
  const introStartInput = () => renderer.root.findByProps({ "aria-label": "片头起点" });
  await act(async () => {
    introStartInput().props.onChange({ target: { value: "15" } });
  });

  // 2. Background poll refreshes row to version 2:vB -> draft MUST keep original 1:vA!
  currentFileVersion = "2:vB";
  currentActive = false;
  await act(async () => {
    t.mock.timers.tick(2000);
    await Promise.resolve();
  });

  // 3. Submitting draft sends original 1:vA -> 409 conflict keeps draft open with "15" & prompts re-verify!
  const saveBtn = () =>
    renderer.root.findAllByType("button").find((b) => collectText(b).includes("保存"));
  await act(async () => {
    await saveBtn().props.onClick();
  });
  assert.equal(savedPayloads.length, 1);
  assert.equal(savedPayloads[0].file_version, "1:vA");
  assert.equal(
    introStartInput().props.value,
    "15",
    "409 conflict must preserve the user's time draft without auto-applying to v2",
  );
  assert.match(collectText(renderer.toJSON()), /新版本/);

  // 4. Re-open edit form on refreshed row 2:vB -> save unlocked & delete both carry 2:vB!
  await act(async () => {
    editBtn().props.onClick();
  });
  const lockCheckbox = renderer.root.findByProps({ "aria-label": "锁定人工标记" });
  await act(async () => {
    lockCheckbox.props.onChange({ target: { checked: false } });
  });
  await act(async () => {
    await saveBtn().props.onClick();
  });
  assert.equal(savedPayloads.length, 2);
  assert.equal(savedPayloads[1].file_version, "2:vB");
  assert.equal(savedPayloads[1].locked, false);

  const delBtn = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "清除");
  await act(async () => {
    await delBtn.props.onClick();
  });
  assert.deepEqual(deletedTargets, [
    { file_id: "f-1", file_version: "2:vB", season: 1, episode: 1 },
  ]);
});

test("MarkerControlPanel shows actual server reason for non-version 409 on save and delete while preserving draft", async (t) => {
  const { isSourceVersionConflict } = loadTsModule(
    "../components/library-item/marker-control-helpers.ts",
    {},
  );
  assert.equal(isSourceVersionConflict({ status: 409 }), false);
  assert.equal(
    isSourceVersionConflict({ status: 409, details: { error: { code: "instance.read_only" } } }),
    false,
  );
  assert.equal(
    isSourceVersionConflict({ status: 400, details: { error: { code: "chapters.source_changed" } } }),
    false,
  );
  assert.equal(
    isSourceVersionConflict({ status: 400, code: "chapters.source_changed" }),
    false,
  );
  assert.equal(
    isSourceVersionConflict({ status: 409, code: "chapters.source_changed" }),
    true,
  );
  assert.equal(
    isSourceVersionConflict({ status: 409, details: { error: { code: "chapters.source_changed" } } }),
    true,
  );

  for (const [code, message] of [
    ["instance.read_only", "数据目录由另一个实例占用，本实例为只读模式"],
    ["library.protected", "媒体库正在调整配置，请稍后重试"],
  ]) {
    const make409 = () => {
      const err = new Error(message);
      err.status = 409;
      err.details = { ok: false, error: { code, message } };
      return err;
    };
    const { MarkerControlPanel } = loadTsModule(
      "../components/library-item/marker-control-panel.tsx",
      {
        "@/lib/api/libraries": {
          fetchSeasonMarkers: async () => ({
            media_id: "tv-409",
            season: 1,
            active: false,
            paused: false,
            job: null,
            episodes: [
              {
                file_id: "f-1",
                file_version: "1:vConst",
                file_name: "Show.S01E01.mkv",
                season: 1,
                episode: 1,
                duration_ms: 1_500_000,
                multi_unit: false,
                marker: {
                  intro_start_ms: 10_000,
                  intro_end_ms: 40_000,
                  outro_start_ms: null,
                  outro_end_ms: null,
                  source: "manual",
                  locked: true,
                  updated_at: 100,
                },
                detection: null,
              },
            ],
          }),
          detectItemMarkers: async () => ({
            queued: false,
            already_running: false,
            skipped_multi_unit: 0,
            job: null,
          }),
          saveManualMarker: async () => {
            throw make409();
          },
          deleteManualMarker: async () => {
            throw make409();
          },
        },
        "@/lib/api/probe": {
          cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
        },
      },
    );

    let renderer;
    t.after(async () => {
      if (renderer) await act(async () => renderer.unmount());
    });
    await act(async () => {
      renderer = create(
        React.createElement(MarkerControlPanel, {
          libraryId: "lib-1",
          mediaItemId: "tv-409",
          seasons: [1],
          isTv: true,
          selectedSeason: 1,
        }),
      );
    });

    // 1. Save with constant file_version throws 409 {code} -> alert shows real server reason & draft stays intact.
    const editBtn = renderer.root
      .findAllByType("button")
      .find((b) => collectText(b) === "编辑/锁定");
    await act(async () => {
      editBtn.props.onClick();
    });
    const introStartInput = () => renderer.root.findByProps({ "aria-label": "片头起点" });
    await act(async () => {
      introStartInput().props.onChange({ target: { value: "22" } });
    });
    const saveBtn = renderer.root
      .findAllByType("button")
      .find((b) => collectText(b).includes("保存"));
    await act(async () => {
      await saveBtn.props.onClick();
    });
    const saveAlert = collectText(renderer.root.findByProps({ role: "alert" }));
    assert.match(saveAlert, new RegExp(message));
    assert.doesNotMatch(saveAlert, /新版本/);
    assert.equal(introStartInput().props.value, "22", "time draft must remain intact on 409");

    // 2. Delete with constant file_version throws 409 {code} -> alert shows real server reason.
    const delBtn = renderer.root
      .findAllByType("button")
      .find((b) => collectText(b) === "清除");
    await act(async () => {
      await delBtn.props.onClick();
    });
    const delAlert = collectText(renderer.root.findByProps({ role: "alert" }));
    assert.match(delAlert, new RegExp(message));
    assert.doesNotMatch(delAlert, /新版本/);

    await act(async () => renderer.unmount());
    renderer = null;
  }
});

test("MarkerControlPanel renders partial job status and count distinctly from succeeded, failed, and cancelled", async (t) => {
  const cases = [
    {
      job: {
        id: "job-partial",
        kind: "media_probe",
        season: 1,
        status: "partial",
        total: 1,
        completed: 1,
        succeeded: 0,
        partial: 1,
        failed: 0,
        error: null,
        elapsed_ms: 120,
      },
      expectedStatus: /最近任务：部分完成/,
      forbidden: /最近任务：失败/,
      expectedProgress: /进度：1\/1（成功 0，部分完成 1）/,
    },
    {
      job: {
        id: "job-ok",
        kind: "marker_refresh",
        season: 1,
        status: "succeeded",
        total: 2,
        completed: 2,
        succeeded: 2,
        partial: 0,
        failed: 0,
        error: null,
        elapsed_ms: 120,
      },
      expectedStatus: /最近任务：已完成/,
      forbidden: /部分完成/,
      expectedProgress: /进度：2\/2（成功 2）/,
    },
    {
      job: {
        id: "job-failed",
        kind: "marker_refresh",
        season: 1,
        status: "failed",
        total: 2,
        completed: 2,
        succeeded: 0,
        partial: 1,
        failed: 1,
        error: "decode failed",
        elapsed_ms: 120,
      },
      expectedStatus: /最近任务：失败/,
      forbidden: null,
      expectedProgress: /进度：2\/2（成功 0，部分完成 1，失败 1）/,
    },
    {
      job: {
        id: "job-cancelled",
        kind: "marker_refresh",
        season: 1,
        status: "cancelled",
        total: 2,
        completed: 1,
        succeeded: 0,
        partial: 0,
        failed: 0,
        error: "manual_cancel",
        elapsed_ms: 120,
      },
      expectedStatus: /最近任务：已取消/,
      forbidden: /部分完成/,
      expectedProgress: /进度：1\/2（成功 0）/,
    },
  ];

  for (const tc of cases) {
    const { MarkerControlPanel } = loadTsModule(
      "../components/library-item/marker-control-panel.tsx",
      {
        "@/lib/api/libraries": {
          fetchSeasonMarkers: async () => ({
            media_id: "tv-job-status",
            season: 1,
            active: false,
            paused: false,
            job: tc.job,
            episodes: [],
          }),
          detectItemMarkers: async () => ({
            queued: false,
            already_running: false,
            skipped_multi_unit: 0,
            job: null,
          }),
          saveManualMarker: async () => {
            throw new Error("unexpected save");
          },
          deleteManualMarker: async () => {
            throw new Error("unexpected delete");
          },
        },
        "@/lib/api/probe": {
          cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
        },
      },
    );

    let renderer;
    t.after(async () => {
      if (renderer) await act(async () => renderer.unmount());
    });
    await act(async () => {
      renderer = create(
        React.createElement(MarkerControlPanel, {
          libraryId: "lib-1",
          mediaItemId: "tv-job-status",
          seasons: [1],
          isTv: true,
          selectedSeason: 1,
        }),
      );
    });
    const text = collectText(renderer.toJSON());
    assert.match(text, tc.expectedStatus, `job ${tc.job.id} text: ${text}`);
    assert.match(text, tc.expectedProgress, `job ${tc.job.id} text: ${text}`);
    if (tc.forbidden) {
      assert.doesNotMatch(text, tc.forbidden, `job ${tc.job.id} text: ${text}`);
    }
    await act(async () => renderer.unmount());
    renderer = null;
  }
});

test("MarkerEpisodesTable displays per-file detection failure, cancel, and partial error while keeping existing marker ranges and multi-file isolation", async (t) => {
  const { MarkerControlPanel } = loadTsModule(
    "../components/library-item/marker-control-panel.tsx",
    {
      "@/lib/api/libraries": {
        fetchSeasonMarkers: async () => ({
          media_id: "tv-row-err",
          season: 1,
          active: false,
          paused: false,
          job: null,
          episodes: [
            {
              file_id: "f-e1-a",
              file_version: "1:v1",
              file_name: "Show.S01E01.1080p.mkv",
              season: 1,
              episode: 1,
              duration_ms: 1_500_000,
              multi_unit: false,
              marker: {
                intro_start_ms: 15_000,
                intro_end_ms: 75_000,
                outro_start_ms: null,
                outro_end_ms: null,
                source: "chapter",
                locked: false,
                updated_at: 100,
              },
              detection: {
                job_id: "job-fail-1",
                stage: "metadata",
                status: "failed",
                error: "decode failed",
                intro: null,
                outro: null,
              },
            },
            {
              file_id: "f-e1-b",
              file_version: "1:v2",
              file_name: "Show.S01E01.2160p.mkv",
              season: 1,
              episode: 1,
              duration_ms: 1_500_000,
              multi_unit: false,
              marker: null,
              detection: {
                job_id: "job-ok-1",
                stage: "analysis",
                status: "succeeded",
                error: null,
                intro: {
                  status: "no_match",
                  decision: "no_match",
                  reason: null,
                  reason_label: "无匹配片段",
                },
                outro: null,
              },
            },
            {
              file_id: "f-e2",
              file_version: "1:v3",
              file_name: "Show.S01E02.1080p.mkv",
              season: 1,
              episode: 2,
              duration_ms: 1_500_000,
              multi_unit: false,
              marker: null,
              detection: null,
            },
            {
              file_id: "f-e3",
              file_version: "1:v4",
              file_name: "Show.S01E03.1080p.mkv",
              season: 1,
              episode: 3,
              duration_ms: 1_500_000,
              multi_unit: false,
              marker: null,
              detection: {
                job_id: "job-cancel-3",
                stage: "metadata",
                status: "cancelled",
                error: "manual_cancel",
                intro: null,
                outro: null,
              },
            },
            {
              file_id: "f-e4",
              file_version: "1:v5",
              file_name: "Show.S01E04.1080p.mkv",
              season: 1,
              episode: 4,
              duration_ms: 1_500_000,
              multi_unit: false,
              marker: null,
              detection: {
                job_id: "job-partial-4",
                stage: "fingerprint",
                status: "partial",
                error: "outro capture timeout",
                intro: null,
                outro: null,
              },
            },
          ],
        }),
        detectItemMarkers: async () => ({
          queued: false,
          already_running: false,
          skipped_multi_unit: 0,
          job: null,
        }),
        saveManualMarker: async () => {
          throw new Error("unexpected save");
        },
        deleteManualMarker: async () => {
          throw new Error("unexpected delete");
        },
      },
      "@/lib/api/probe": {
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );

  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(
      React.createElement(MarkerControlPanel, {
        libraryId: "lib-1",
        mediaItemId: "tv-row-err",
        seasons: [1],
        isTv: true,
        selectedSeason: 1,
      }),
    );
  });

  const rows = renderer.root.findAllByType("tbody")[0].findAllByType("tr");
  assert.equal(rows.length, 5);

  // Row 0 (E01 1080p): shows failure status + `decode failed` ONCE AND preserves existing intro range 00:15–01:15.
  const e1aText = collectText(rows[0]);
  assert.match(e1aText, /检测失败/);
  assert.match(e1aText, /decode failed/);
  assert.equal(e1aText.split("decode failed").length - 1, 1, "error should appear once per row");
  assert.match(e1aText, /00:15–01:15/);

  // Row 1 (E01 2160p): multi-file sibling of E01 must NOT inherit E01 1080p's failure!
  const e1bText = collectText(rows[1]);
  assert.doesNotMatch(e1bText, /检测失败/);
  assert.doesNotMatch(e1bText, /decode failed/);
  assert.match(e1bText, /无匹配片段/);

  // Row 2 (E02 never detected): keeps empty 未识别 state without failure badges.
  const e2Text = collectText(rows[2]);
  assert.doesNotMatch(e2Text, /检测失败|已取消|部分完成/);
  assert.match(e2Text, /未识别/);

  // Row 3 (E03 cancelled): shows 已取消 + manual_cancel.
  const e3Text = collectText(rows[3]);
  assert.match(e3Text, /已取消/);
  assert.match(e3Text, /manual_cancel/);

  // Row 4 (E04 partial with error): shows 部分完成 + outro capture timeout.
  const e4Text = collectText(rows[4]);
  assert.match(e4Text, /部分完成/);
  assert.match(e4Text, /outro capture timeout/);
});

test("MarkerEpisodesTable displays both preserved interval and uncertain reason per kind", async (t) => {
  const { MarkerControlPanel } = loadTsModule(
    "../components/library-item/marker-control-panel.tsx",
    {
      "@/lib/api/libraries": {
        fetchSeasonMarkers: async () => ({
          media_id: "tv-uncertain-preserve",
          season: 1,
          active: false,
          paused: false,
          job: null,
          episodes: [
            {
              file_id: "f-u1",
              file_version: "1:u1",
              file_name: "Show.S01E01.1080p.mkv",
              season: 1,
              episode: 1,
              duration_ms: 2_200_000,
              multi_unit: false,
              marker: {
                intro_start_ms: 15_000,
                intro_end_ms: 75_000,
                outro_start_ms: 2_100_000,
                outro_end_ms: 2_150_000,
                source: "fingerprint",
                locked: false,
                updated_at: 1_700_000_000,
              },
              detection: {
                job_id: "job-u1",
                stage: "analysis",
                status: "succeeded",
                error: null,
                intro: {
                  status: "verified",
                  decision: "matched",
                  reason: null,
                  reason_label: "已验证",
                },
                outro: {
                  status: "uncertain",
                  decision: "no_match",
                  reason: "previous_interval_outside_complete_capture",
                  reason_label: "采样未完整覆盖原标记，保留原标记",
                },
              },
            },
            {
              file_id: "f-u2",
              file_version: "1:u2",
              file_name: "Show.S01E02.1080p.mkv",
              season: 1,
              episode: 2,
              duration_ms: 2_200_000,
              multi_unit: false,
              marker: {
                intro_start_ms: 20_000,
                intro_end_ms: 80_000,
                outro_start_ms: 2_040_000,
                outro_end_ms: 2_100_000,
                source: "fingerprint",
                locked: false,
                updated_at: 1_700_000_001,
              },
              detection: {
                job_id: "job-u2",
                stage: "analysis",
                status: "succeeded",
                error: null,
                intro: {
                  status: "verified",
                  decision: "matched",
                  reason: null,
                  reason_label: "已验证",
                },
                outro: {
                  status: "verified",
                  decision: "matched",
                  reason: null,
                  reason_label: "已验证",
                },
              },
            },
            {
              file_id: "f-u3",
              file_version: "1:u3",
              file_name: "Show.S01E03.1080p.mkv",
              season: 1,
              episode: 3,
              duration_ms: 2_200_000,
              multi_unit: false,
              marker: {
                intro_start_ms: 10_000,
                intro_end_ms: 70_000,
                outro_start_ms: 2_000_000,
                outro_end_ms: 2_060_000,
                source: "fingerprint",
                locked: false,
                updated_at: 1_700_000_002,
              },
              detection: {
                job_id: "job-u3",
                stage: "analysis",
                status: "succeeded",
                error: null,
                intro: {
                  status: "uncertain",
                  decision: "no_match",
                  reason: "previous_interval_outside_complete_capture",
                  reason_label: "片头采样截断，保留原标记",
                },
                outro: {
                  status: "verified",
                  decision: "matched",
                  reason: null,
                  reason_label: "已验证",
                },
              },
            },
            {
              file_id: "f-u4",
              file_version: "1:u4",
              file_name: "Show.S01E04.1080p.mkv",
              season: 1,
              episode: 4,
              duration_ms: 2_200_000,
              multi_unit: false,
              marker: null,
              detection: {
                job_id: "job-u4",
                stage: "analysis",
                status: "succeeded",
                error: null,
                intro: {
                  status: "no_match",
                  decision: "no_match",
                  reason: null,
                  reason_label: "无匹配片段",
                },
                outro: {
                  status: "no_match",
                  decision: "no_match",
                  reason: null,
                  reason_label: "无匹配片段",
                },
              },
            },
          ],
        }),
        detectItemMarkers: async () => ({
          queued: false,
          already_running: false,
          skipped_multi_unit: 0,
          job: null,
        }),
        saveManualMarker: async () => {
          throw new Error("unexpected save");
        },
        deleteManualMarker: async () => {
          throw new Error("unexpected delete");
        },
      },
      "@/lib/api/probe": {
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );

  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(
      React.createElement(MarkerControlPanel, {
        libraryId: "lib-1",
        mediaItemId: "tv-uncertain-preserve",
        seasons: [1],
        isTv: true,
        selectedSeason: 1,
      }),
    );
  });

  const rows = renderer.root.findAllByType("tbody")[0].findAllByType("tr");
  assert.equal(rows.length, 4);

  // Row 0 (E01): intro verified, outro uncertain with preserved range 35:00–35:50 + reason.
  const e1Cells = rows[0].findAllByType("td");
  assert.match(collectText(e1Cells[0]), /E01/);
  const e1Intro = collectText(e1Cells[1]);
  assert.match(e1Intro, /00:15–01:15/);
  assert.doesNotMatch(e1Intro, /采样未完整覆盖原标记，保留原标记/);
  assert.doesNotMatch(e1Intro, /已验证/);
  const e1Outro = collectText(e1Cells[2]);
  assert.match(e1Outro, /35:00–35:50/);
  assert.match(e1Outro, /采样未完整覆盖原标记，保留原标记/);
  assert.match(collectText(e1Cells[4]), /编辑\/锁定/);
  assert.match(collectText(e1Cells[4]), /清除/);

  // Row 1 (E02): both verified -> intervals shown without uncertain reason text.
  const e2Cells = rows[1].findAllByType("td");
  assert.match(collectText(e2Cells[0]), /E02/);
  assert.equal(collectText(e2Cells[1]).trim(), "00:20–01:20");
  assert.equal(collectText(e2Cells[2]).trim(), "34:00–35:00");
  assert.match(collectText(e2Cells[4]), /编辑\/锁定/);
  assert.match(collectText(e2Cells[4]), /清除/);

  // Row 2 (E03): intro uncertain + preserved range, outro verified -> intro shows reason, outro does not.
  const e3Cells = rows[2].findAllByType("td");
  assert.match(collectText(e3Cells[0]), /E03/);
  const e3Intro = collectText(e3Cells[1]);
  assert.match(e3Intro, /00:10–01:10/);
  assert.match(e3Intro, /片头采样截断，保留原标记/);
  const e3Outro = collectText(e3Cells[2]);
  assert.match(e3Outro, /33:20–34:20/);
  assert.doesNotMatch(e3Outro, /片头采样截断，保留原标记/);
  assert.doesNotMatch(e3Outro, /已验证/);
  assert.match(collectText(e3Cells[4]), /编辑\/锁定/);
  assert.match(collectText(e3Cells[4]), /清除/);

  // Row 3 (E04): no saved interval + no_match -> shows 无匹配片段, edit available, no delete.
  const e4Cells = rows[3].findAllByType("td");
  assert.match(collectText(e4Cells[0]), /E04/);
  assert.match(collectText(e4Cells[1]), /无匹配片段/);
  assert.match(collectText(e4Cells[2]), /无匹配片段/);
  assert.match(collectText(e4Cells[4]), /编辑\/锁定/);
  assert.doesNotMatch(collectText(e4Cells[4]), /清除/);
});

test("MarkerEditForm disables all draft inputs while manual save is in flight and re-enables with preserved draft on failure", async (t) => {
  const savedPayloads = [];
  let saveGate = null;
  let changedCount = 0;

  const sampleDiagnostics = {
    media_id: "media-draft",
    season: 1,
    active: false,
    paused: false,
    job: null,
    episodes: [
      {
        file_id: "file-draft-1",
        file_version: "1:v1",
        season: 1,
        episode: 1,
        duration_ms: 1_440_000,
        multi_unit: false,
        marker: {
          intro_start_ms: 10_000,
          intro_end_ms: 90_000,
          outro_start_ms: 1_300_000,
          outro_end_ms: 1_380_000,
          source: "fingerprint",
          locked: false,
          updated_at: 1000,
        },
        detection: null,
      },
    ],
  };

  const { MarkerControlPanel } = loadTsModule(
    "../components/library-item/marker-control-panel.tsx",
    {
      "@/lib/api/libraries": {
        fetchSeasonMarkers: async () => sampleDiagnostics,
        detectItemMarkers: async () => ({
          queued: false,
          already_running: false,
          skipped_multi_unit: 0,
          job: null,
        }),
        saveManualMarker: async (_lib, _media, body) => {
          savedPayloads.push(body);
          if (saveGate) {
            const gate = saveGate;
            saveGate = null;
            await gate.promise;
          }
          return { ...body, source: "manual", updated_at: 2000 };
        },
        deleteManualMarker: async () => ({ deleted: true }),
      },
      "@/lib/api/probe": {
        cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
      },
    },
  );

  let renderer;
  t.after(async () => {
    saveGate?.resolve();
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(
      React.createElement(MarkerControlPanel, {
        libraryId: "lib-1",
        mediaItemId: "media-draft",
        seasons: [1],
        selectedSeason: 1,
        selectedEpisode: 1,
        selectedFileId: "file-draft-1",
        onChanged: () => {
          changedCount += 1;
        },
      }),
    );
  });

  const editBtn = () =>
    renderer.root.findAllByType("button").find((b) => collectText(b) === "编辑/锁定");
  await act(async () => {
    editBtn().props.onClick();
  });

  const draftInputs = () => [
    renderer.root.findByProps({ "aria-label": "片头起点" }),
    renderer.root.findByProps({ "aria-label": "片头终点" }),
    renderer.root.findByProps({ "aria-label": "片尾起点" }),
    renderer.root.findByProps({ "aria-label": "片尾终点" }),
    renderer.root.findByProps({ "aria-label": "锁定人工标记" }),
  ];

  // Initially editable.
  for (const input of draftInputs()) {
    assert.equal(Boolean(input.props.disabled), false);
  }

  // Edit intro start to 15s and trigger a delayed save.
  await act(async () => {
    renderer.root.findByProps({ "aria-label": "片头起点" }).props.onChange({
      target: { value: "15" },
    });
  });
  const firstGate = deferred();
  saveGate = firstGate;
  const saveBtn = () =>
    renderer.root
      .findAllByType("button")
      .find((b) => collectText(b) === "保存锁定" || collectText(b) === "保存并解锁");
  let firstSavePromise;
  await act(async () => {
    firstSavePromise = saveBtn().props.onClick();
    await Promise.resolve();
  });

  // While saving: fieldset and all 4 time inputs + lock checkbox must be disabled.
  const fieldsets = renderer.root.findAllByType("fieldset");
  assert.equal(fieldsets.length, 1, "MarkerEditForm should wrap draft controls in a fieldset");
  assert.equal(fieldsets[0].props.disabled, true);
  for (const input of draftInputs()) {
    assert.equal(
      input.props.disabled,
      true,
      `draft control ${input.props["aria-label"]} must be disabled while save is in flight`,
    );
  }
  assert.equal(savedPayloads.length, 1);
  assert.equal(savedPayloads[0].intro_start_ms, 15_000);
  assert.equal(renderer.root.findByProps({ "aria-label": "片头起点" }).props.value, "15");

  // Reject first save -> draft stays open & preserved, controls re-enabled.
  await act(async () => {
    firstGate.reject(new Error("HTTP 500 temporary error"));
    await firstSavePromise;
  });
  assert.match(collectText(renderer.toJSON()), /保存人工标记失败/);
  assert.equal(renderer.root.findAllByType("fieldset")[0].props.disabled, false);
  for (const input of draftInputs()) {
    assert.equal(input.props.disabled, false);
  }
  assert.equal(renderer.root.findByProps({ "aria-label": "片头起点" }).props.value, "15");

  // Modify draft to 20s + unlocked, submit again -> disabled while in flight, closes on success.
  await act(async () => {
    renderer.root.findByProps({ "aria-label": "片头起点" }).props.onChange({
      target: { value: "20" },
    });
    renderer.root.findByProps({ "aria-label": "锁定人工标记" }).props.onChange({
      target: { checked: false },
    });
  });
  const secondGate = deferred();
  saveGate = secondGate;
  let secondSavePromise;
  await act(async () => {
    secondSavePromise = saveBtn().props.onClick();
    await Promise.resolve();
  });
  assert.equal(renderer.root.findAllByType("fieldset")[0].props.disabled, true);
  for (const input of draftInputs()) {
    assert.equal(input.props.disabled, true);
  }
  assert.equal(savedPayloads.length, 2);
  assert.equal(savedPayloads[1].intro_start_ms, 20_000);
  assert.equal(savedPayloads[1].locked, false);

  await act(async () => {
    secondGate.resolve();
    await secondSavePromise;
  });
  assert.equal(
    renderer.root.findAllByProps({ "aria-label": "片头起点" }).length,
    0,
    "form must close after successful save",
  );
  assert.match(collectText(renderer.toJSON()), /已保存并解锁第 1 集片头片尾时间。/);
  assert.equal(changedCount, 1);
});

test("MarkerControlPanel polls active mixed-library job with job=null until terminal, allows file-scoped cancel, and fires onChanged once", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout", "setInterval"] });
  const cancelCalls = [];
  let fetchCount = 0;
  let changedCount = 0;

  const makeDiag = (active, status) => ({
    media_id: "media-mixed",
    season: 1,
    active,
    paused: false,
    job: null,
    episodes: [
      {
        file_id: "file-lib-a-1",
        file_version: "1:sv-a-1",
        file_name: "Shared.S01E01.A.mkv",
        season: 1,
        episode: 1,
        duration_ms: 1_500_000,
        multi_unit: false,
        marker:
          status === "succeeded"
            ? {
                intro_start_ms: 15_000,
                intro_end_ms: 45_000,
                outro_start_ms: null,
                outro_end_ms: null,
                source: "fingerprint",
                locked: false,
                updated_at: 1000,
              }
            : null,
        detection: {
          job_id: "mixed-job-1",
          stage: "fingerprint",
          status,
          error: null,
          intro: null,
          outro: null,
        },
      },
    ],
  });

  const sequence = [
    makeDiag(true, "queued"),
    makeDiag(true, "running"),
    makeDiag(false, "succeeded"),
  ];

  const { MarkerControlPanel } = loadTsModule(
    "../components/library-item/marker-control-panel.tsx",
    {
      "@/lib/api/libraries": {
        fetchSeasonMarkers: async () => {
          const idx = Math.min(fetchCount, sequence.length - 1);
          fetchCount += 1;
          return sequence[idx];
        },
        detectItemMarkers: async () => ({
          queued: false,
          already_running: false,
          skipped_multi_unit: 0,
          job: null,
        }),
        saveManualMarker: async () => ({}),
        deleteManualMarker: async () => ({ deleted: true }),
      },
      "@/lib/api/probe": {
        cancelFingerprintQueue: async (payload) => {
          cancelCalls.push(payload);
          return { cancelled_units: 1, aborted_running: 1 };
        },
      },
    },
  );

  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(
      React.createElement(MarkerControlPanel, {
        libraryId: "lib-a",
        mediaItemId: "media-mixed",
        seasons: [1],
        selectedSeason: 1,
        selectedEpisode: 1,
        selectedFileId: "file-lib-a-1",
        onChanged: () => {
          changedCount += 1;
        },
      }),
    );
  });

  // Initial load: active=true, job=null, status=queued -> per-row stop button is visible.
  assert.equal(fetchCount, 1);
  assert.equal(changedCount, 0);
  const stopBtn1 = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "停止");
  assert.ok(stopBtn1, "per-file stop button must render while active=true and job=null");

  // First 2s poll tick -> active=true, status=running (still polling, onChanged not fired yet).
  await act(async () => {
    t.mock.timers.tick(2000);
    await Promise.resolve();
    await Promise.resolve();
  });
  assert.equal(fetchCount, 2);
  assert.equal(changedCount, 0);
  const stopBtn2 = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "停止");
  assert.ok(stopBtn2, "per-file stop button must remain visible while running");

  // Clicking per-file stop sends library_id + file_id scoped cancel and refreshes into terminal state.
  await act(async () => {
    await stopBtn2.props.onClick();
  });
  assert.equal(cancelCalls.length, 1);
  assert.deepEqual(cancelCalls[0], {
    library_id: "lib-a",
    media_id: "media-mixed",
    season: 1,
    file_id: "file-lib-a-1",
    include_running: true,
  });
  assert.equal(fetchCount, 3);
  assert.equal(changedCount, 1, "onChanged must fire exactly once on transition to terminal");
  assert.equal(
    renderer.root.findAllByType("button").filter((b) => collectText(b) === "停止").length,
    0,
    "per-file stop button must hide after reaching terminal state",
  );

  // Additional timer ticks must not keep polling after terminal.
  await act(async () => {
    t.mock.timers.tick(6000);
    await Promise.resolve();
  });
  assert.equal(fetchCount, 3);
  assert.equal(changedCount, 1);
});

test("MarkerControlPanel omits null sampling_mode on cancelled job and renders persisted plan mode", async (t) => {
  const mkDiag = (samplingMode, status) => ({
    media_id: "media-sampling",
    season: 1,
    active: false,
    paused: false,
    job: {
      id: `job-${status}`,
      kind: "marker_refresh",
      season: 1,
      status,
      total: 2,
      completed: 2,
      succeeded: status === "succeeded" ? 2 : 0,
      failed: 0,
      error: status === "cancelled" ? "manual_cancel" : null,
      elapsed_ms: 150,
      phase: status,
      sampling_mode: samplingMode,
      metrics: { input_bytes: null, measurement_complete: false },
    },
    episodes: [],
  });

  const renderModeText = async (diag) => {
    const { MarkerControlPanel } = loadTsModule(
      "../components/library-item/marker-control-panel.tsx",
      {
        "@/lib/api/libraries": {
          fetchSeasonMarkers: async () => diag,
          detectItemMarkers: async () => ({
            queued: false,
            already_running: false,
            skipped_multi_unit: 0,
            job: null,
          }),
          saveManualMarker: async () => ({}),
          deleteManualMarker: async () => ({ deleted: true }),
        },
        "@/lib/api/probe": {
          cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
        },
      },
    );
    let renderer;
    t.after(async () => {
      if (renderer) await act(async () => renderer.unmount());
    });
    await act(async () => {
      renderer = create(
        React.createElement(MarkerControlPanel, {
          libraryId: "lib-1",
          mediaItemId: "media-sampling",
          seasons: [1],
          selectedSeason: 1,
          selectedEpisode: 1,
        }),
      );
    });
    return collectText(renderer.root);
  };

  const nullModeText = await renderModeText(mkDiag(null, "cancelled"));
  assert.ok(
    !nullModeText.includes("模式："),
    `null sampling_mode must omit mode badge, got: ${nullModeText}`,
  );

  const adaptiveModeText = await renderModeText(mkDiag("adaptive", "succeeded"));
  assert.ok(
    adaptiveModeText.includes("模式：自适应采样"),
    `persisted adaptive plan must render mode badge, got: ${adaptiveModeText}`,
  );
});

test("Round 27: clearing marker refreshes stored-only chapters without republishing cloud marker", async (t) => {
  let storedMarker = {
    intro_start_ms: 5000,
    intro_end_ms: 65000,
    outro_start_ms: null,
    outro_end_ms: null,
    source: "manual",
    locked: true,
    updated_at: 1000,
  };
  let ep2Marker = {
    intro_start_ms: 4000,
    intro_end_ms: 44000,
    outro_start_ms: null,
    outro_end_ms: null,
    source: "manual",
    locked: true,
    updated_at: 1000,
  };
  const chapterRequests = [];
  let probeStatusCalls = 0;

  const sharedLibraries = loadTsModule("../lib/api/libraries/chapters.ts", {
    "@/lib/http": {
      request: async (path, options = {}) => {
        const method = options.method ?? "GET";
        if (path.includes("/markers/detect") && method === "POST") {
          storedMarker = {
            intro_start_ms: 0,
            intro_end_ms: 70500,
            outro_start_ms: null,
            outro_end_ms: null,
            source: "theintrodb",
            locked: false,
            updated_at: 3000,
          };
          return {
            ok: true,
            data: {
              queued: false,
              already_running: false,
              skipped_multi_unit: 0,
              updated_episodes: 1,
              job: null,
            },
          };
        }
        if (path.includes("/markers") && method === "DELETE") {
          if (path.includes("file_id=file-ep2")) ep2Marker = null;
          else storedMarker = null;
          return { ok: true, data: { deleted: true } };
        }
        if (path.includes("/markers?") && method === "GET") {
          return {
            ok: true,
            data: {
              media_id: "media-r27",
              season: 1,
              active: false,
              paused: false,
              job: null,
              episodes: [
                {
                  file_id: "file-ep1",
                  file_version: "fv-1",
                  file_name: "S01E01.strm",
                  season: 1,
                  episode: 1,
                  duration_ms: 2_700_000,
                  multi_unit: false,
                  marker: storedMarker,
                  detection: null,
                },
                {
                  file_id: "file-ep2",
                  file_version: "fv-2",
                  file_name: "S01E02.strm",
                  season: 1,
                  episode: 2,
                  duration_ms: 2_700_000,
                  multi_unit: false,
                  marker: ep2Marker,
                  detection: null,
                },
              ],
            },
          };
        }
        if (path.includes("/chapters/frame-status")) {
          return { ok: true, data: { task: null, empty: storedMarker == null } };
        }
        if (path.includes("/probe-status")) {
          probeStatusCalls += 1;
          return {
            ok: true,
            data: {
              active: false,
              job: {
                id: "prev-job",
                kind: "marker_refresh",
                season: 1,
                status: "succeeded",
                total: 1,
                completed: 1,
                succeeded: 1,
                partial: 0,
                failed: 0,
                error: null,
                elapsed_ms: 100,
              },
            },
          };
        }
        if (path.includes("/chapters?")) {
          const storedOnly = path.includes("stored_only=true");
          chapterRequests.push({ path, storedOnly });
          if (!storedOnly && storedMarker == null && path.includes("file_id=file-ep1")) {
            storedMarker = {
              intro_start_ms: 0,
              intro_end_ms: 70500,
              outro_start_ms: null,
              outro_end_ms: null,
              source: "theintrodb",
              locked: false,
              updated_at: 2000,
            };
          }
          const activeMarker = path.includes("file_id=file-ep2") ? ep2Marker : storedMarker;
          return {
            ok: true,
            data: activeMarker
              ? [
                  {
                    start_ms: activeMarker.intro_start_ms ?? 0,
                    end_ms: activeMarker.intro_end_ms ?? 60000,
                    title: "片头",
                    image_url: "/api/v1/chapters/file-ep1/0?generation=g1&artifact=a1",
                  },
                ]
              : [],
          };
        }
        throw new Error(`unexpected request: ${method} ${path}`);
      },
    },
  });

  const apiMocks = {
    "@/lib/api/libraries": {
      ...sharedLibraries,
      probeItem: async () => ({ queued: 0, already_running: false }),
    },
    "@/lib/api/probe": {
      cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
    },
  };
  const { MarkerControlPanel } = loadTsModule(
    "../components/library-item/marker-control-panel.tsx",
    apiMocks,
  );
  const { useItemChaptersAndProbe } = loadTsModule(
    "../components/library-item/use-item-chapters-and-probe.ts",
    apiMocks,
  );

  let latestHook = null;
  function Harness({ selectedEpisodeNum, selectedFileId }) {
    const pageKeyRef = React.useRef("lib-1:media-r27");
    const detail = React.useMemo(
      () => ({
        kind: "tv",
        media_item_id: "media-r27",
        seasons: [1],
        files: [],
      }),
      [],
    );
    const selectedSeriesEpisode = React.useMemo(
      () => ({ seasonNumber: 1, episode: { episode_number: selectedEpisodeNum } }),
      [selectedEpisodeNum],
    );
    const selectedTrackFile = React.useMemo(
      () => ({ file_id: selectedFileId }),
      [selectedFileId],
    );
    const toast = React.useMemo(() => ({ info: () => {}, success: () => {} }), []);
    const hook = useItemChaptersAndProbe({
      libraryId: "lib-1",
      mediaItemId: "media-r27",
      pageKey: "lib-1:media-r27",
      currentPageKey: pageKeyRef,
      detail,
      selectedSeriesEpisode,
      selectedTrackFile,
      canManageLibraries: true,
      fetchDetail: async () => detail,
      toast,
      onError: () => {},
    });
    latestHook = hook;
    return React.createElement(MarkerControlPanel, {
      libraryId: "lib-1",
      mediaItemId: "media-r27",
      seasons: [1],
      isTv: true,
      selectedSeason: 1,
      selectedEpisode: selectedEpisodeNum,
      selectedFileId,
      onChanged: hook.reloadChaptersAndFrames,
    });
  }

  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(
      React.createElement(Harness, { selectedEpisodeNum: 1, selectedFileId: "file-ep1" }),
    );
  });
  await act(async () => {
    await new Promise((r) => setTimeout(r, 20));
  });
  assert.equal(latestHook.chapters.some((c) => c.title === "片头"), true);

  const reqBeforeClear = chapterRequests.length;
  const probeCallsBeforeClear = probeStatusCalls;

  // Click 清除 on currently selected episode 1 (first clear button).
  const clearButtons = renderer.root
    .findAllByType("button")
    .filter((b) => collectText(b) === "清除");
  assert.equal(clearButtons.length, 2);
  await act(async () => {
    await clearButtons[0].props.onClick();
  });
  await act(async () => {
    await new Promise((r) => setTimeout(r, 20));
  });

  assert.equal(storedMarker, null, "storedMarker must stay null after clearing");
  assert.equal(
    latestHook.chapters.some((c) => c.title === "片头"),
    false,
    "synthetic 片头 chapter must disappear after clearing",
  );
  const postClearReqs = chapterRequests.slice(reqBeforeClear);
  assert.ok(postClearReqs.length >= 1, "clear must refresh current target chapters");
  assert.ok(
    postClearReqs.every((r) => r.storedOnly),
    `clear refresh must use stored_only=true exclusively, got: ${JSON.stringify(postClearReqs)}`,
  );
  assert.equal(
    probeStatusCalls,
    probeCallsBeforeClear,
    "clearing must not trigger a second probe-status normal discover()",
  );

  // Control 1: clearing non-current episode 2 must NOT reload currently selected episode 1 chapters.
  const reqBeforeEp2Clear = chapterRequests.length;
  const ep2ClearBtn = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "清除");
  assert.ok(ep2ClearBtn);
  await act(async () => {
    await ep2ClearBtn.props.onClick();
  });
  await act(async () => {
    await new Promise((r) => setTimeout(r, 20));
  });
  assert.equal(ep2Marker, null);
  assert.equal(
    chapterRequests.length,
    reqBeforeEp2Clear,
    "clearing non-current episode must not reload currently selected episode chapters",
  );

  // Control 2: explicit theintrodb_only sync still restores marker and chapters.
  const modeSelect = renderer.root.findByProps({ "aria-label": "片头片尾检测策略" });
  await act(async () => {
    modeSelect.props.onChange({ target: { value: "theintrodb_only" } });
  });
  const syncBtn = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "检测第 1 集");
  assert.ok(syncBtn);
  await act(async () => {
    await syncBtn.props.onClick();
  });
  await act(async () => {
    await new Promise((r) => setTimeout(r, 20));
  });
  assert.equal(storedMarker?.source, "theintrodb");
  assert.equal(latestHook.chapters.some((c) => c.title === "片头"), true);
});

test("Round 28: clear during season completion stays stored-only", async (t) => {
  let storedMarker = {
    intro_start_ms: 5000,
    intro_end_ms: 65000,
    outro_start_ms: null,
    outro_end_ms: null,
    source: "manual",
    locked: true,
    updated_at: 1000,
  };
  let seasonActive = true;
  const chapterRequests = [];

  const sharedLibraries = loadTsModule("../lib/api/libraries/chapters.ts", {
    "@/lib/http": {
      request: async (path, options = {}) => {
        const method = options.method ?? "GET";
        if (path.includes("/markers") && method === "DELETE") {
          // Simulate S01E02 completing right before S01E01 DELETE returns.
          seasonActive = false;
          storedMarker = null;
          return { ok: true, data: { deleted: true } };
        }
        if (path.includes("/markers?") && method === "GET") {
          return {
            ok: true,
            data: {
              media_id: "media-r28",
              season: 1,
              active: seasonActive,
              paused: false,
              job: seasonActive
                ? {
                    id: "job-ep2",
                    kind: "marker_refresh",
                    season: 1,
                    status: "running",
                    phase: "audio_fingerprint",
                    sampling_mode: "adaptive",
                    total: 1,
                    completed: 0,
                    succeeded: 0,
                    partial: 0,
                    failed: 0,
                    error: null,
                    elapsed_ms: 100,
                  }
                : null,
              episodes: [
                {
                  file_id: "file-ep1",
                  file_version: "fv-1",
                  file_name: "S01E01.strm",
                  season: 1,
                  episode: 1,
                  duration_ms: 2_700_000,
                  multi_unit: false,
                  marker: storedMarker,
                  detection: null,
                },
                {
                  file_id: "file-ep2",
                  file_version: "fv-2",
                  file_name: "S01E02.strm",
                  season: 1,
                  episode: 2,
                  duration_ms: 2_700_000,
                  multi_unit: false,
                  marker: null,
                  detection: null,
                },
              ],
            },
          };
        }
        if (path.includes("/chapters/frame-status")) {
          return { ok: true, data: { task: null, empty: false } };
        }
        if (path.includes("/probe-status")) {
          return { ok: true, data: { active: false, job: null } };
        }
        if (path.includes("/chapters?")) {
          const storedOnly = path.includes("stored_only=true");
          chapterRequests.push({ path, storedOnly });
          if (!storedOnly && storedMarker == null && path.includes("file_id=file-ep1")) {
            storedMarker = {
              intro_start_ms: 0,
              intro_end_ms: 70500,
              outro_start_ms: null,
              outro_end_ms: null,
              source: "theintrodb",
              locked: false,
              updated_at: 2000,
            };
          }
          const chapters = [
            {
              start_ms: 120000,
              end_ms: 2400000,
              title: "正片",
              image_url: null,
            },
          ];
          if (storedMarker) {
            chapters.unshift({
              start_ms: storedMarker.intro_start_ms ?? 0,
              end_ms: storedMarker.intro_end_ms ?? 60000,
              title: "片头",
              image_url: "/api/v1/chapters/file-ep1/0?generation=g1&artifact=a1",
            });
          }
          return { ok: true, data: chapters };
        }
        throw new Error(`unexpected request: ${method} ${path}`);
      },
    },
  });

  const apiMocks = {
    "@/lib/api/libraries": {
      ...sharedLibraries,
      probeItem: async () => ({ queued: 0, already_running: false }),
    },
    "@/lib/api/probe": {
      cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
    },
  };
  const { MarkerControlPanel } = loadTsModule(
    "../components/library-item/marker-control-panel.tsx",
    apiMocks,
  );
  const { useItemChaptersAndProbe } = loadTsModule(
    "../components/library-item/use-item-chapters-and-probe.ts",
    apiMocks,
  );

  let latestHook = null;
  function Harness() {
    const pageKeyRef = React.useRef("lib-1:media-r28");
    const detail = React.useMemo(
      () => ({ kind: "tv", media_item_id: "media-r28", seasons: [1], files: [] }),
      [],
    );
    const selectedSeriesEpisode = React.useMemo(
      () => ({ seasonNumber: 1, episode: { episode_number: 1 } }),
      [],
    );
    const selectedTrackFile = React.useMemo(() => ({ file_id: "file-ep1" }), []);
    const toast = React.useMemo(() => ({ info: () => {}, success: () => {} }), []);
    const hook = useItemChaptersAndProbe({
      libraryId: "lib-1",
      mediaItemId: "media-r28",
      pageKey: "lib-1:media-r28",
      currentPageKey: pageKeyRef,
      detail,
      selectedSeriesEpisode,
      selectedTrackFile,
      canManageLibraries: true,
      fetchDetail: async () => detail,
      toast,
      onError: () => {},
    });
    latestHook = hook;
    return React.createElement(MarkerControlPanel, {
      libraryId: "lib-1",
      mediaItemId: "media-r28",
      seasons: [1],
      isTv: true,
      selectedSeason: 1,
      selectedEpisode: 1,
      selectedFileId: "file-ep1",
      onChanged: hook.reloadChaptersAndFrames,
    });
  }

  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(React.createElement(Harness));
  });
  await act(async () => {
    await new Promise((r) => setTimeout(r, 20));
  });
  assert.equal(latestHook.chapters.some((c) => c.title === "片头"), true);
  assert.equal(latestHook.chapters.some((c) => c.title === "正片"), true);

  const reqBeforeClear = chapterRequests.length;
  const clearBtn = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "清除");
  assert.ok(clearBtn);
  await act(async () => {
    await clearBtn.props.onClick();
  });
  await act(async () => {
    await new Promise((r) => setTimeout(r, 25));
  });

  const postClearReqs = chapterRequests.slice(reqBeforeClear);
  assert.ok(
    postClearReqs.length > 0 && postClearReqs.every((r) => r.storedOnly),
    `every post-clear chapter request must be stored_only=true, got: ${JSON.stringify(postClearReqs)}`,
  );
  assert.equal(storedMarker, null);
  assert.equal(latestHook.chapters.some((c) => c.title === "片头"), false);
  assert.equal(latestHook.chapters.some((c) => c.title === "正片"), true);
});

test("Round 28: late poll and frame completion after clear", async (t) => {
  // Controlled timer queue for startSingleFlightPoll across panel, probe-status, and frame task.
  const scheduled = [];
  let nextTimerId = 1;
  const fakeClock = {
    setTimeout(fn, delay) {
      const id = nextTimerId++;
      scheduled.push({ id, fn, delay, cancelled: false });
      return id;
    },
    clearTimeout(id) {
      const entry = scheduled.find((item) => item.id === id);
      if (entry) entry.cancelled = true;
    },
  };
  const flushTimers = async () => {
    const batch = scheduled.splice(0, scheduled.length);
    for (const item of batch) {
      if (!item.cancelled) {
        await act(async () => {
          item.fn();
          await Promise.resolve();
          await Promise.resolve();
        });
      }
    }
  };

  let ep1Marker = {
    intro_start_ms: 5000,
    intro_end_ms: 65000,
    outro_start_ms: null,
    outro_end_ms: null,
    source: "manual",
    locked: true,
    updated_at: 1000,
  };
  let ep2Marker = null;
  let seasonActive = true;
  let probeActive = true;
  let frameState = "running";
  let failDelete = true;
  const chapterRequests = [];
  let pendingDiagResolve = null;
  let diagCallCount = 0;

  const mkDiag = () => ({
    media_id: "media-r28b",
    season: 1,
    active: seasonActive,
    paused: false,
    job: seasonActive
      ? {
          id: "job-s1",
          kind: "marker_refresh",
          season: 1,
          status: "running",
          phase: "audio_fingerprint",
          sampling_mode: "adaptive",
          total: 2,
          completed: 0,
          succeeded: 0,
          partial: 0,
          failed: 0,
          error: null,
          elapsed_ms: 100,
        }
      : null,
    episodes: [
      {
        file_id: "file-ep1",
        file_version: "fv-1",
        file_name: "S01E01.strm",
        season: 1,
        episode: 1,
        duration_ms: 2_700_000,
        multi_unit: false,
        marker: ep1Marker,
        detection: null,
      },
      {
        file_id: "file-ep2",
        file_version: "fv-2",
        file_name: "S01E02.strm",
        season: 1,
        episode: 2,
        duration_ms: 2_700_000,
        multi_unit: false,
        marker: ep2Marker,
        detection: null,
      },
    ],
  });

  const sharedLibraries = loadTsModule("../lib/api/libraries/chapters.ts", {
    "@/lib/http": {
      request: async (path, options = {}) => {
        const method = options.method ?? "GET";
        if (path.includes("/markers/detect") && method === "POST") {
          ep1Marker = {
            intro_start_ms: 0,
            intro_end_ms: 70500,
            outro_start_ms: null,
            outro_end_ms: null,
            source: "theintrodb",
            locked: false,
            updated_at: 4000,
          };
          return {
            ok: true,
            data: {
              queued: false,
              already_running: false,
              skipped_multi_unit: 0,
              updated_episodes: 1,
              job: null,
            },
          };
        }
        if (path.includes("/markers") && method === "DELETE") {
          if (failDelete) {
            throw new Error("delete temporarily unavailable");
          }
          ep1Marker = null;
          return { ok: true, data: { deleted: true } };
        }
        if (path.includes("/markers?") && method === "GET") {
          diagCallCount += 1;
          if (diagCallCount === 2) {
            // Delay the diagnostic poll so it resolves after DELETE starts.
            return await new Promise((resolve) => {
              pendingDiagResolve = () => resolve({ ok: true, data: mkDiag() });
            });
          }
          return { ok: true, data: mkDiag() };
        }
        if (path.includes("/chapters/frame-status")) {
          return {
            ok: true,
            data: {
              task: {
                task_id: "ft-1",
                generation: "g-1",
                attempt: frameState === "completed" ? 2 : 1,
                state: frameState,
                total: 1,
                ready: frameState === "completed" ? 1 : 0,
                failed: 0,
                targets: [{ index: 0, ready: frameState === "completed", error: null }],
              },
              empty: false,
            },
          };
        }
        if (path.includes("/probe-status")) {
          return { ok: true, data: { active: probeActive, job: null } };
        }
        if (path.includes("/chapters?")) {
          const storedOnly = path.includes("stored_only=true");
          const isEp2 = path.includes("file_id=file-ep2");
          chapterRequests.push({ path, storedOnly, isEp2 });
          if (!storedOnly && !isEp2 && ep1Marker == null) {
            ep1Marker = {
              intro_start_ms: 0,
              intro_end_ms: 70500,
              outro_start_ms: null,
              outro_end_ms: null,
              source: "theintrodb",
              locked: false,
              updated_at: 2000,
            };
          }
          const marker = isEp2 ? ep2Marker : ep1Marker;
          const chapters = [{ start_ms: 120000, end_ms: 2400000, title: "正片", image_url: null }];
          if (marker) {
            chapters.unshift({
              start_ms: marker.intro_start_ms ?? 0,
              end_ms: marker.intro_end_ms ?? 60000,
              title: "片头",
              image_url: null,
            });
          }
          return { ok: true, data: chapters };
        }
        throw new Error(`unexpected request: ${method} ${path}`);
      },
    },
  });

  const pollMock = loadTsModule("../lib/single-flight-poll.ts", {});
  const wrappedPoll = {
    startSingleFlightPoll: (step, delayMs) => pollMock.startSingleFlightPoll(step, delayMs, fakeClock),
  };
  const frameTaskMod = loadTsModule("../lib/chapter-frame-task.ts", {
    "./single-flight-poll.ts": wrappedPoll,
  });
  const apiMocks = {
    "@/lib/single-flight-poll": wrappedPoll,
    "@/lib/chapter-frame-task": frameTaskMod,
    "@/lib/api/libraries": {
      ...sharedLibraries,
      probeItem: async () => ({ queued: 0, already_running: false }),
    },
    "@/lib/api/probe": {
      cancelFingerprintQueue: async () => ({ cancelled_units: 0, aborted_running: 0 }),
    },
  };
  const { MarkerControlPanel } = loadTsModule(
    "../components/library-item/marker-control-panel.tsx",
    apiMocks,
  );
  const { useItemChaptersAndProbe } = loadTsModule(
    "../components/library-item/use-item-chapters-and-probe.ts",
    apiMocks,
  );

  let latestHook = null;
  function Harness({ epNum, fileId }) {
    const pageKeyRef = React.useRef("lib-1:media-r28b");
    const detail = React.useMemo(
      () => ({ kind: "tv", media_item_id: "media-r28b", seasons: [1], files: [] }),
      [],
    );
    const selectedSeriesEpisode = React.useMemo(
      () => ({ seasonNumber: 1, episode: { episode_number: epNum } }),
      [epNum],
    );
    const selectedTrackFile = React.useMemo(() => ({ file_id: fileId }), [fileId]);
    const toast = React.useMemo(() => ({ info: () => {}, success: () => {} }), []);
    const hook = useItemChaptersAndProbe({
      libraryId: "lib-1",
      mediaItemId: "media-r28b",
      pageKey: "lib-1:media-r28b",
      currentPageKey: pageKeyRef,
      detail,
      selectedSeriesEpisode,
      selectedTrackFile,
      canManageLibraries: true,
      fetchDetail: async () => detail,
      toast,
      onError: () => {},
    });
    latestHook = hook;
    return React.createElement(MarkerControlPanel, {
      libraryId: "lib-1",
      mediaItemId: "media-r28b",
      seasons: [1],
      isTv: true,
      selectedSeason: 1,
      selectedEpisode: epNum,
      selectedFileId: fileId,
      onChanged: hook.reloadChaptersAndFrames,
    });
  }

  let renderer;
  t.after(async () => {
    if (renderer) await act(async () => renderer.unmount());
  });
  await act(async () => {
    renderer = create(React.createElement(Harness, { epNum: 1, fileId: "file-ep1" }));
  });
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });

  // 1. Failed DELETE preserves original marker.
  const clearBtnFail = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "清除");
  await act(async () => {
    await clearBtnFail.props.onClick();
  });
  assert.equal(ep1Marker?.source, "manual", "failed delete must keep original marker");

  // 2. Start a delayed diagnostic poll, then succeed DELETE while poll is still in flight.
  failDelete = false;
  await flushTimers();
  assert.ok(pendingDiagResolve, "expected delayed diagnostic poll in flight");
  const reqBeforeClear = chapterRequests.length;
  const clearBtn = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "清除");
  const deletePromise = act(async () => {
    await clearBtn.props.onClick();
  });
  // Resolve the stale diagnostic poll as seasonActive=false while DELETE is in flight.
  seasonActive = false;
  await act(async () => {
    pendingDiagResolve();
    await Promise.resolve();
  });
  await deletePromise;

  // 3. Advance probe-status to idle and frame task to completed -> all passive reads stay storedOnly.
  probeActive = false;
  frameState = "completed";
  await flushTimers();
  await flushTimers();

  const ep1PostClear = chapterRequests.slice(reqBeforeClear).filter((r) => !r.isEp2);
  assert.ok(ep1PostClear.length >= 2 && ep1PostClear.every((r) => r.storedOnly));
  assert.equal(ep1Marker, null);
  assert.equal(latestHook.chapters.some((c) => c.title === "片头"), false);
  assert.equal(latestHook.chapters.some((c) => c.title === "正片"), true);

  // 4. Independent backend job writes a real new marker -> passive stored_only GET displays it.
  ep1Marker = {
    intro_start_ms: 10000,
    intro_end_ms: 55000,
    outro_start_ms: null,
    outro_end_ms: null,
    source: "audio_fingerprint",
    locked: false,
    updated_at: 3000,
  };
  await act(async () => {
    latestHook.reloadChaptersAndFrames();
    await Promise.resolve();
    await Promise.resolve();
  });
  assert.equal(ep1Marker?.source, "audio_fingerprint");
  assert.equal(latestHook.chapters.some((c) => c.title === "片头"), true);

  // 5. Explicit theintrodb_only sync still publishes cloud marker.
  const modeSelect = renderer.root.findByProps({ "aria-label": "片头片尾检测策略" });
  await act(async () => {
    modeSelect.props.onChange({ target: { value: "theintrodb_only" } });
  });
  const syncBtn = renderer.root
    .findAllByType("button")
    .find((b) => collectText(b) === "检测第 1 集");
  await act(async () => {
    await syncBtn.props.onClick();
  });
  assert.equal(ep1Marker?.source, "theintrodb");

  // 6. Switching to ep2 creates a fresh session that does NOT inherit storedOnly=true.
  const reqBeforeSwitch = chapterRequests.length;
  await act(async () => {
    renderer.update(React.createElement(Harness, { epNum: 2, fileId: "file-ep2" }));
  });
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
  const ep2Reqs = chapterRequests.slice(reqBeforeSwitch).filter((r) => r.isEp2);
  assert.ok(ep2Reqs.length >= 1 && ep2Reqs.every((r) => !r.storedOnly));
});

async function renderRound29Chapters(t, { isTv = true, scenario } = {}) {
  const marker = {
    intro_start_ms: 5000,
    intro_end_ms: 65000,
    outro_start_ms: null,
    outro_end_ms: null,
    source: isTv && !scenario ? "manual" : "theintrodb",
    locked: isTv && !scenario,
    updated_at: 1000,
  };
  const makeRow = (ep, suffix = "") => ({
    file_id: `file-ep${ep}${suffix}`,
    file_version: `fv-${ep}`,
    file_name: `S01E0${ep}.strm`,
    season: isTv ? 1 : null,
    episode: isTv ? ep : null,
    duration_ms: 2_700_000,
    multi_unit: false,
    marker,
    detection: null,
  });
  // Equal file and episode IDs on two item routes make target matching alone insufficient.
  const originRows = [makeRow(1), makeRow(2), makeRow(1, "-alt")];
  const rowsByPage = new Map([
    ["lib-1/media-a", originRows],
    ["lib-1/media-b", [makeRow(1), makeRow(2)]],
    ["lib-2/media-a", [makeRow(1), makeRow(2)]],
  ]);
  const deleteGate = deferred();
  const saveGate = deferred();
  const syncGate = deferred();
  const generationGate = deferred();
  const generationSignals = [];
  let frameTask = null;
  let settledJobId = "completed-first";
  const diagnosticRequests = [];
  let nextDiagnostics = null;
  const initialProbeJob = scenario === "local-active-shared" || scenario === "local-active-independent";
  const ownJobId = "local-season-job";
  let localActive = initialProbeJob;
  const finishLocal = ({ write = true } = {}) => {
    if (write) originRows[0].marker = { ...marker, intro_start_ms: 23_000, source: "fingerprint" };
    localActive = false;
  };
  const chapterRequests = [];
  const changes = [];
  const libraries = loadTsModule("../lib/api/libraries/chapters.ts", {
    "@/lib/http": {
      request: async (path, { method = "GET", body, signal } = {}) => {
        const url = new URL(path, "http://fixture.test");
        const [, , libraryId, , mediaId, endpoint] = url.pathname.split("/");
        const rows = rowsByPage.get(`${libraryId}/${mediaId}`);
        const fileId = url.searchParams.get("file_id");
        if (endpoint === "markers" && method === "DELETE") {
          await deleteGate.promise;
          const row = rows.find((item) => item.file_id === fileId);
          assert.equal(url.searchParams.get("file_version"), row.file_version);
          assert.equal(url.searchParams.get("episode"), String(row.episode));
          row.marker = null;
          return { ok: true, data: { deleted: true } };
        }
        if (endpoint === "markers" && method === "PUT") {
          const input = JSON.parse(body);
          const row = rows.find((item) => item.file_id === input.file_id);
          assert.equal(input.file_version, row.file_version);
          assert.equal(input.episode ?? null, row.episode);
          await saveGate.promise;
          row.marker = { ...marker, intro_start_ms: input.intro_start_ms, source: "manual" };
          return { ok: true, data: row.marker };
        }
        if (url.pathname.endsWith("/markers/detect") && method === "POST") {
          const input = JSON.parse(body);
          await syncGate.promise;
          if (scenario?.startsWith("local")) {
            assert.deepEqual(input, {
              season: 1, mode: scenario.startsWith("local-active") ? "recapture" : "reuse_valid",
              ...(input.episode != null ? { episode: 1, file_id: "file-ep1" } : {}),
            });
            if (scenario === "local-fails") throw new Error("检测提交失败");
            const reused = scenario.startsWith("local-active");
            const queued = scenario === "local-immediate";
            localActive = reused;
            if (queued) finishLocal();
            return { ok: true, data: {
              queued, already_running: reused, skipped_multi_unit: 0,
              job: initialProbeJob ? { id: ownJobId } : null,
            } };
          }
          assert.deepEqual(input, { mode: "theintrodb_only", ...(isTv ? { season: 1 } : {}) });
          if (scenario !== "cloud-no-write") rows[0].marker = { ...marker, intro_start_ms: 23_000 };
          if (scenario === "partial" || scenario === "cloud-no-write") throw new Error("E02 503");
          return { ok: true, data: { queued: false, already_running: false, skipped_multi_unit: 0, updated_episodes: 1, job: null } };
        }
        if (endpoint === "markers" && method === "GET") {
          const season = url.searchParams.get("season");
          diagnosticRequests.push({ libraryId, mediaId, season, signal });
          if (nextDiagnostics) {
            const pending = nextDiagnostics;
            nextDiagnostics = null;
            await pending.promise;
          }
          return { ok: true, data: {
            active: rows === originRows && season === "1" && localActive,
            paused: false, job: null, episodes: rows,
          } };
        }
        if (url.pathname.endsWith("/chapters/generate") && method === "POST") {
          generationSignals.push(signal);
          await generationGate.promise;
          if (signal.aborted) throw new Error("generation aborted");
          frameTask = { state: "completed", task_id: "new", generation: "g", attempt: 1, ready: 2, total: 2, failed: 0 };
          return { ok: true, data: { task: frameTask, empty: false } };
        }
        if (url.pathname.endsWith("/chapters/frame-status")) {
          return { ok: true, data: { task: frameTask, empty: false } };
        }
        if (endpoint === "probe-status") {
          if (scenario === "other-season-running") {
            const active = url.searchParams.get("season") === "2";
            return { ok: true, data: {
              active, job: { id: active ? "other" : settledJobId, status: active ? "running" : "succeeded" },
            } };
          }
          const hasJob = initialProbeJob && rows === originRows && url.searchParams.get("season") === "1";
          const id = scenario === "local-active-shared" ? ownJobId : "independent-job";
          return { ok: true, data: {
            active: hasJob && localActive,
            job: hasJob ? { id, status: localActive ? "running" : "succeeded" } : null,
          } };
        }
        if (endpoint !== "chapters") throw new Error(`unexpected request: ${method} ${path}`);
        const storedOnly = url.searchParams.get("stored_only") === "true";
        chapterRequests.push({ mediaId, fileId, storedOnly });
        const row = rows.find((item) => item.file_id === fileId);
        // Ordinary discovery can republish a cloud match after deletion.
        if (!row.marker && !storedOnly) row.marker = { ...marker, source: "theintrodb" };
        const chapters = [{ start_ms: 65000, end_ms: 2_700_000, title: "正片", image_url: null }];
        if (row.marker) {
          chapters.unshift({ start_ms: row.marker.intro_start_ms, end_ms: row.marker.intro_end_ms, title: "片头", image_url: null });
        }
        return { ok: true, data: chapters };
      },
    },
  });
  const mocks = {
    "@/lib/api/libraries": libraries,
    "@/lib/api/probe": {
      cancelFingerprintQueue: async (scope) => {
        assert.deepEqual(scope, { library_id: "lib-1", media_id: "media-a", season: 1, include_running: true });
        finishLocal({ write: false });
        return { cancelled_units: 1, aborted_running: 0 };
      },
    },
    "@/components/h-scroller": { HScroller: ({ children }) => children },
  };
  const { ItemChaptersSection } = loadTsModule("../components/library-item/item-chapters-section.tsx", mocks);
  const { useItemChaptersAndProbe } = loadTsModule("../components/library-item/use-item-chapters-and-probe.ts", mocks);
  const noop = () => {};
  const toast = { info: noop, success: noop };
  function Harness({
    episode = 1, season = 1, fileId = `file-ep${episode}`, libraryId = "lib-1", mediaId = "media-a", notify = "origin", canManageLibraries = true,
  }) {
    const pageKey = `${libraryId}/${mediaId}`;
    const pageRef = React.useRef(pageKey);
    pageRef.current = pageKey;
    const detail = React.useMemo(
      () => ({ media_item_id: mediaId, kind: isTv ? "tv" : "movie", seasons: isTv ? (scenario ? [1, 2] : [1]) : [], files: [] }),
      [mediaId],
    );
    const fetchDetail = React.useCallback(async () => detail, [detail]);
    const hook = useItemChaptersAndProbe({
      libraryId, mediaItemId: mediaId, pageKey, currentPageKey: pageRef,
      detail, selectedSeriesEpisode: isTv
        ? { seasonNumber: season, episode: { episode_number: episode } }
        : null,
      selectedTrackFile: { file_id: fileId }, canManageLibraries,
      fetchDetail, toast, onError: noop,
    });
    return React.createElement(ItemChaptersSection, {
      ...hook, libraryId, mediaItemId: mediaId, seasons: detail.seasons,
      isTv, canManageLibraries, resumeMs: null,
      onRefreshChapters: noop, onRegenerateChapters: hook.regenerateChapters, onProbeMedia: noop, onPlayChapter: noop,
      onMarkersChanged(change) {
        changes.push({ notify, change });
        hook.reloadChaptersAndFrames(change);
      },
    });
  }

  let renderer;
  const unmount = async () => {
    if (renderer) await act(async () => { renderer.unmount(); renderer = null; });
  };
  t.after(unmount);
  await act(async () => { renderer = create(React.createElement(Harness)); });
  const click = async (label, index = 0) => {
    const button = renderer.root.findAllByType("button").filter((b) => collectText(b) === label)[index];
    assert.ok(button, `missing button: ${label}`);
    assert.ok(!button.props.disabled);
    // Start the write without waiting on its gated response.
    await act(async () => { void button.props.onClick(); });
  };
  await click("片头片尾控制");
  return {
    chapterRequests, changes, deleteGate, saveGate, syncGate, rows: originRows, click, unmount,
    diagnosticRequests, finishLocal, generationGate, generationSignals,
    setSettledJob: (id) => { settledJobId = id; },
    gateNextDiagnostics: () => (nextDiagnostics = deferred()),
    setMode: async (value) => {
      await act(async () => {
        renderer.root.findByProps({ "aria-label": "片头片尾检测策略" }).props.onChange({ target: { value } });
      });
    },
    setIntroStart: async (value) => {
      await act(async () => {
        renderer.root.findByProps({ "aria-label": "片头起点" }).props.onChange({ target: { value } });
      });
    },
    introChapterButton: () => renderer.root.findAllByType("button")
      .map((button) => button.props["aria-label"]).find((label) => label?.endsWith("播放：片头")),
    update: async (props) => {
      await act(async () => { renderer.update(React.createElement(Harness, props)); });
    },
    titles: () => renderer.root
      .findAll((n) => n.props["data-chapter-index"] !== undefined)
      .map((n) => n.findAllByType("p").find((p) => p.props.title).props.title),
    text: () => collectText(renderer.root),
  };
}

test("another active season does not keep reloading the same completed chapter job", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const view = await renderRound29Chapters(t, { scenario: "other-season-running" });
  await view.click("收起片头片尾控制");
  const before = view.chapterRequests.length;
  await act(async () => { t.mock.timers.tick(5000); });
  assert.equal(view.chapterRequests.length, before);
  view.finishLocal();
  view.setSettledJob("completed-next");
  await act(async () => { t.mock.timers.tick(5000); });
  assert.equal(view.introChapterButton(), "从 0:23 播放：片头");
  const after = view.chapterRequests.length;
  await act(async () => { t.mock.timers.tick(5000); });
  assert.equal(view.chapterRequests.length, after);
});

test("a completed marker job does not cancel an in-flight scene generation", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const view = await renderRound29Chapters(t, { scenario: "local-active" });
  await view.setMode("recapture");
  await view.click("检测本季");
  await act(async () => { view.syncGate.resolve(); });
  await view.click("收起片头片尾控制");
  await view.click("生成场景图");
  assert.equal(view.generationSignals.length, 1);
  const before = view.chapterRequests.length;
  await act(async () => { view.finishLocal(); t.mock.timers.tick(2000); });
  assert.equal(view.generationSignals[0].aborted, false);
  await act(async () => { view.generationGate.resolve(); });
  assert.equal(view.generationSignals.length, 1);
  assert.match(view.text(), /已完成 2\/2/);
  assert.equal(view.introChapterButton(), "从 0:23 播放：片头");
  const reads = view.chapterRequests.slice(before);
  assert.ok(reads.length > 0 && reads.every((r) => r.storedOnly));
});

test("Round 29 collapse while clearing refreshes the visible chapters from storage", async (t) => {
  const view = await renderRound29Chapters(t);
  assert.deepEqual(view.titles(), ["片头", "正片"]);
  await view.click("清除");
  await view.click("收起片头片尾控制");
  const firstRead = view.chapterRequests.length;
  await act(async () => { view.deleteGate.resolve(); });

  assert.equal(view.rows[0].marker, null);
  const reads = view.chapterRequests.slice(firstRead);
  assert.ok(reads.length > 0 && reads.every((r) => r.storedOnly && r.fileId === "file-ep1"));
  assert.deepEqual(view.titles(), ["正片"]);
});

test("Round 29 clearing completion uses the callback captured before props changed", async (t) => {
  const view = await renderRound29Chapters(t);
  await view.click("清除");
  await view.update({ notify: "replacement" });
  await act(async () => { view.deleteGate.resolve(); });

  assert.deepEqual(view.changes, [{
    notify: "origin", change: { kind: "cleared", target: { file_id: "file-ep1", season: 1, episode: 1 } },
  }]);
  assert.deepEqual(view.titles(), ["正片"]);
});

for (const [description, selections, row] of [
  ["selected a different file for the same episode", [{ fileId: "file-ep1-alt" }], 0],
  ["selected A→B→A", [{ episode: 2 }, { episode: 1 }], 0],
  ["changed the Media with the same target props", [{ mediaId: "media-b" }], 0],
  ["changed the Library with the same target props", [{ libraryId: "lib-2" }], 0],
  ["cleared a different episode", [], 1],
]) {
  test(`Round 29 clearing does not refresh the current session when the user ${description}`, async (t) => {
    const view = await renderRound29Chapters(t);
    await view.click("清除", row);
    for (const props of selections) await view.update(props);
    assert.deepEqual(view.titles(), ["片头", "正片"]);
    const firstRead = view.chapterRequests.length;
    await act(async () => { view.deleteGate.resolve(); });

    assert.equal(view.rows[row].marker, null);
    assert.deepEqual(view.chapterRequests.slice(firstRead), []);
    assert.deepEqual(view.titles(), ["片头", "正片"]);
  });
}

test("Round 29 failed clearing keeps the marker and does not refresh chapters", async (t) => {
  const view = await renderRound29Chapters(t);
  await view.click("清除");
  const firstRead = view.chapterRequests.length;
  await act(async () => { view.deleteGate.reject(new Error("暂时无法删除")); });

  assert.match(view.text(), /清除标记失败.*暂时无法删除/);
  assert.equal(view.rows[0].marker.source, "manual");
  assert.deepEqual(view.changes, []);
  assert.deepEqual(view.chapterRequests.slice(firstRead), []);
  assert.deepEqual(view.titles(), ["片头", "正片"]);
});


test("Round 29 leaving the detail page invalidates the originating chapter session", async (t) => {
  const view = await renderRound29Chapters(t);
  await view.click("清除");
  await view.unmount();
  const firstRead = view.chapterRequests.length;
  await act(async () => { view.deleteGate.resolve(); });

  assert.equal(view.rows[0].marker, null);
  assert.deepEqual(view.chapterRequests.slice(firstRead), []);
});


test("closing the marker panel does not hide a committed manual marker update from the chapter strip", async (t) => {
  const view = await renderRound29Chapters(t);
  assert.equal(view.introChapterButton(), "从 0:05 播放：片头");
  await view.click("编辑/锁定");
  await view.setIntroStart("17");
  await view.click("保存锁定");
  await view.click("收起片头片尾控制");
  const firstRead = view.chapterRequests.length;
  await act(async () => { view.saveGate.resolve(); });

  assert.equal(view.rows[0].marker.intro_start_ms, 17_000);
  assert.equal(view.introChapterButton(), "从 0:17 播放：片头");
  const reads = view.chapterRequests.slice(firstRead);
  assert.ok(reads.length > 0 && reads.every((read) => read.storedOnly && read.fileId === "file-ep1"));
});

test("closing the movie marker panel does not hide synced cloud markers from the chapter strip", async (t) => {
  const view = await renderRound29Chapters(t, { isTv: false });
  assert.equal(view.introChapterButton(), "从 0:05 播放：片头");
  await view.click("同步云端标记");
  await view.click("收起片头片尾控制");
  const firstRead = view.chapterRequests.length;
  await act(async () => { view.syncGate.resolve(); });

  assert.equal(view.rows[0].marker.intro_start_ms, 23_000);
  assert.equal(view.introChapterButton(), "从 0:23 播放：片头");
  const reads = view.chapterRequests.slice(firstRead);
  assert.ok(reads.length > 0 && reads.every((read) => read.storedOnly && read.fileId === "file-ep1"));
});

for (const [description, row, select] of [
  ["A→B→A", 0, [{ episode: 2 }, { episode: 1 }]],
  ["saving a different episode", 1, []],
]) {
  test("manual marker save must not re-read the current chapter session after " + description, async (t) => {
    const view = await renderRound29Chapters(t);
    await view.click("编辑/锁定", row);
    await view.setIntroStart("17");
    await view.click("保存锁定");
    for (const props of select) await view.update(props);
    const firstRead = view.chapterRequests.length;
    await act(async () => { view.saveGate.resolve(); });

    assert.equal(view.rows[row].marker.intro_start_ms, 17_000);
    assert.deepEqual(view.chapterRequests.slice(firstRead), []);
    assert.equal(view.introChapterButton(), "从 0:05 播放：片头");
  });
}


test("leaving the detail page prevents a manual marker save from restarting chapter discovery", async (t) => {
  const view = await renderRound29Chapters(t);
  await view.click("编辑/锁定");
  await view.setIntroStart("17");
  await view.click("保存锁定");
  await view.unmount();
  const firstRead = view.chapterRequests.length;
  await act(async () => { view.saveGate.resolve(); });

  assert.equal(view.rows[0].marker.intro_start_ms, 17_000);
  assert.deepEqual(view.chapterRequests.slice(firstRead), []);
});


test("Round 30 collapsed panel shows partial cloud writes", async (t) => {
  const view = await renderRound29Chapters(t, { scenario: "partial" });
  await view.setMode("theintrodb_only");
  assert.equal(view.introChapterButton(), "从 0:05 播放：片头");
  await view.click("检测本季");
  await view.click("收起片头片尾控制");
  const before = view.chapterRequests.length;
  await act(async () => { view.syncGate.resolve(); });
  assert.equal(view.rows[0].marker.intro_start_ms, 23_000);
  assert.equal(view.introChapterButton(), "从 0:23 播放：片头");
  assert.equal(view.chapterRequests.slice(before).at(-1)?.storedOnly, true);
});

test("Round 30 partial cloud errors and slow diagnostics do not block chapter refresh", async (t) => {
  const view = await renderRound29Chapters(t, { scenario: "partial" });
  await view.setMode("theintrodb_only");
  await view.click("检测本季");
  const diagnostic = view.gateNextDiagnostics();
  await act(async () => { view.syncGate.resolve(); });
  assert.match(view.text(), /提交检测失败.*E02 503/);
  const chapterBeforeDiagnostics = view.introChapterButton();
  await view.click("收起片头片尾控制");
  await act(async () => { diagnostic.reject(new Error("诊断也失败")); });
  assert.equal(chapterBeforeDiagnostics, "从 0:23 播放：片头");
  assert.equal(view.introChapterButton(), "从 0:23 播放：片头");
});

test("Round 30 partial cloud writes remain visible if diagnosis fails while open", async (t) => {
  const view = await renderRound29Chapters(t, { scenario: "partial" });
  await view.setMode("theintrodb_only");
  await view.click("检测本季");
  const diagnostic = view.gateNextDiagnostics();
  await act(async () => { view.syncGate.resolve(); });
  await act(async () => { diagnostic.reject(new Error("诊断也失败")); });
  assert.match(view.text(), /提交检测失败.*E02 503/);
  assert.match(view.text(), /诊断也失败/);
  assert.equal(view.introChapterButton(), "从 0:23 播放：片头");
});

test("Round 30 cloud failure with no write cannot restore a cleared marker", async (t) => {
  const view = await renderRound29Chapters(t, { scenario: "cloud-no-write" });
  await view.click("清除");
  await act(async () => { view.deleteGate.resolve(); });
  assert.equal(view.introChapterButton(), undefined);
  await view.setMode("theintrodb_only");
  await view.click("检测本季");
  await view.click("收起片头片尾控制");
  const before = view.chapterRequests.length;
  await act(async () => { view.syncGate.resolve(); });
  assert.equal(view.rows[0].marker, null);
  assert.equal(view.introChapterButton(), undefined);
  const reads = view.chapterRequests.slice(before);
  assert.ok(reads.length > 0 && reads.every((r) => r.storedOnly));
});

for (const [description, selections] of [
  ["same-file Media switch", [{ mediaId: "media-b" }]],
  ["same-file Library switch", [{ libraryId: "lib-2" }]],
  ["season switch", [{ season: 2 }]],
  ["episode A→B→A", [{ episode: 2 }, { episode: 1 }]],
  ["same-episode file switch", [{ fileId: "file-ep1-alt" }]],
]) {
  test("Round 30 late partial cloud receipt leaves the new session untouched: " + description, async (t) => {
    const view = await renderRound29Chapters(t, { scenario: "partial" });
    await view.setMode("theintrodb_only");
    await view.click("检测本季");
    for (const props of selections) await view.update(props);
    const before = view.chapterRequests.length;
    await act(async () => { view.syncGate.resolve(); });
    assert.deepEqual(view.chapterRequests.slice(before), []);
    assert.equal(view.introChapterButton(), "从 0:05 播放：片头");
  });
}

test("Round 30 collapsed local detection refreshes when the first diagnostic is idle", async (t) => {
  const view = await renderRound29Chapters(t, { scenario: "local-immediate" });
  await view.click("检测第 1 集");
  await view.click("收起片头片尾控制");
  const before = view.chapterRequests.length;
  await act(async () => { view.syncGate.resolve(); });
  assert.equal(view.rows[0].marker.intro_start_ms, 23_000);
  assert.equal(view.introChapterButton(), "从 0:23 播放：片头");
  assert.equal(view.chapterRequests.slice(before).at(-1)?.storedOnly, true);
});

test("Round 30 collapsed local detection keeps following active job=null until completion", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const view = await renderRound29Chapters(t, { scenario: "local-active" });
  await view.setMode("recapture");
  await view.click("检测本季");
  await act(async () => { view.syncGate.resolve(); });
  assert.match(view.text(), /已有片头片尾任务正在运行/);
  await view.click("收起片头片尾控制");
  const before = view.chapterRequests.length;
  await act(async () => { view.finishLocal(); t.mock.timers.tick(2000); });
  assert.equal(view.introChapterButton(), "从 0:23 播放：片头");
  const reads = view.chapterRequests.slice(before);
  assert.ok(reads.length > 0 && reads.every((r) => r.storedOnly));
});

test("Round 30 reopening a followed local detection does not run ordinary chapter discovery", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const view = await renderRound29Chapters(t, { scenario: "local-active" });
  await view.setMode("recapture");
  await view.click("检测第 1 集");
  await act(async () => { view.syncGate.resolve(); });
  await view.click("收起片头片尾控制");
  await view.click("片头片尾控制");
  const before = view.chapterRequests.length;
  await act(async () => { view.finishLocal(); t.mock.timers.tick(2000); });
  assert.equal(view.introChapterButton(), "从 0:23 播放：片头");
  const reads = view.chapterRequests.slice(before);
  assert.ok(reads.length > 0 && reads.every((r) => r.storedOnly));
});

test("Round 30 explicit cloud sync can republish a marker after clear using only stored chapter reads", async (t) => {
  const view = await renderRound29Chapters(t, { scenario: "partial" });
  await view.click("清除");
  await act(async () => { view.deleteGate.resolve(); });
  await view.setMode("theintrodb_only");
  await view.click("检测本季");
  await view.click("收起片头片尾控制");
  const before = view.chapterRequests.length;
  await act(async () => { view.syncGate.resolve(); });
  assert.equal(view.introChapterButton(), "从 0:23 播放：片头");
  assert.ok(view.chapterRequests.slice(before).every((r) => r.storedOnly));
});

test("Round 30 collapsed local polling retries diagnostics without overlapping slow reads", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const view = await renderRound29Chapters(t, { scenario: "local-active" });
  await view.setMode("recapture");
  await view.click("检测本季");
  await view.click("收起片头片尾控制");
  const first = view.diagnosticRequests.length;
  const stuck = view.gateNextDiagnostics();
  await act(async () => { view.syncGate.resolve(); });
  await act(async () => { t.mock.timers.tick(6000); });
  assert.equal(view.diagnosticRequests.length, first + 1, "one unfinished read must not overlap later ticks");
  assert.equal(view.introChapterButton(), "从 0:05 播放：片头");
  await act(async () => { stuck.reject(new Error("诊断暂时 503")); });
  await act(async () => { view.finishLocal(); t.mock.timers.tick(2000); });
  assert.equal(view.introChapterButton(), "从 0:23 播放：片头");
});

for (const [description, selections] of [
  ["permission revoked", [{ canManageLibraries: false }]],
  ["a different file selected", [{ fileId: "file-ep1-alt" }]],
  ["chapter A→B→A", [{ episode: 2 }, { episode: 1 }]],
  ["page unmounted", null],
]) {
  test("Round 30 retired local polling aborts reads and ignores late diagnostics: " + description, async (t) => {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const view = await renderRound29Chapters(t, { scenario: "local-active" });
    await view.setMode("recapture");
    await view.click("检测第 1 集");
    await view.click("收起片头片尾控制");
    await act(async () => { view.syncGate.resolve(); });
    const pending = view.gateNextDiagnostics();
    await act(async () => { t.mock.timers.tick(2000); });
    const request = view.diagnosticRequests.at(-1);
    assert.ok(request.signal && !request.signal.aborted);
    if (selections === null) await view.unmount();
    else for (const props of selections) await view.update(props);
    assert.equal(request.signal.aborted, true);
    const before = view.chapterRequests.length;
    const diagnosticsBefore = view.diagnosticRequests.length;
    await act(async () => { view.finishLocal(); pending.resolve(); });
    await act(async () => { t.mock.timers.tick(8000); });
    assert.deepEqual(view.chapterRequests.slice(before), []);
    assert.equal(view.diagnosticRequests.length, diagnosticsBefore);
    if (selections !== null) assert.equal(view.introChapterButton(), "从 0:05 播放：片头");
  });
}

test("Round 30 late single-file detection receipt cannot restart after switching selected files", async (t) => {
  const view = await renderRound29Chapters(t, { scenario: "local-immediate" });
  await view.click("检测第 1 集");
  await view.update({ fileId: "file-ep1-alt" });
  const before = view.chapterRequests.length;
  await act(async () => { view.syncGate.resolve(); });
  assert.deepEqual(view.chapterRequests.slice(before), []);
  assert.equal(view.introChapterButton(), "从 0:05 播放：片头");
});

test("Round 30 canceling followed local detection does not republish a cleared marker", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const view = await renderRound29Chapters(t, { scenario: "local-active" });
  await view.click("清除");
  await act(async () => { view.deleteGate.resolve(); });
  await view.setMode("recapture");
  await view.click("检测本季");
  await act(async () => { view.syncGate.resolve(); });
  const before = view.chapterRequests.length;
  await view.click("取消当前检测");
  assert.match(view.text(), /已停止检测/);
  await view.click("收起片头片尾控制");
  await act(async () => { t.mock.timers.tick(2000); });
  assert.equal(view.rows[0].marker, null);
  assert.equal(view.introChapterButton(), undefined);
  const reads = view.chapterRequests.slice(before);
  assert.ok(reads.length > 0 && reads.every((r) => r.storedOnly));
});

for (const scenario of ["local-none", "local-fails"]) {
  test("Round 30 unsuccessful local submission never starts following: " + scenario, async (t) => {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const view = await renderRound29Chapters(t, { scenario });
    await view.click("检测本季");
    await view.click("收起片头片尾控制");
    const diagnosticsBefore = view.diagnosticRequests.length;
    const readsBefore = view.chapterRequests.length;
    await act(async () => { view.syncGate.resolve(); t.mock.timers.tick(8000); });
    assert.equal(view.diagnosticRequests.length, diagnosticsBefore);
    assert.deepEqual(view.chapterRequests.slice(readsBefore), []);
    assert.equal(view.introChapterButton(), "从 0:05 播放：片头");
  });
}

for (const sameJob of [true, false]) {
  test("Round 30 probe status avoids duplicate refresh only for the acknowledged job: " + sameJob, async (t) => {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const view = await renderRound29Chapters(t, {
      scenario: sameJob ? "local-active-shared" : "local-active-independent",
    });
    await view.setMode("recapture");
    await view.click("检测本季");
    await view.click("收起片头片尾控制");
    await act(async () => { view.syncGate.resolve(); });
    await act(async () => { view.finishLocal(); t.mock.timers.tick(2000); });
    assert.equal(view.introChapterButton(), "从 0:23 播放：片头");
    const before = view.chapterRequests.length;
    await act(async () => { t.mock.timers.tick(3000); });
    const laterReads = view.chapterRequests.slice(before);
    if (sameJob) assert.deepEqual(laterReads, []);
    else assert.ok(laterReads.length > 0, "the unrelated background job still refreshes chapters");
  });
}
