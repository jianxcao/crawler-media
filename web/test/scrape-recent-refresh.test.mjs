import assert from "node:assert/strict";
import { existsSync, readFileSync, statSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import test from "node:test";
import React, { act } from "react";
import { create } from "react-test-renderer";
import ts from "typescript";

const require = createRequire(import.meta.url);
globalThis.IS_REACT_ACT_ENVIRONMENT = true;

function loadTsModule(relativePath, overrides = {}) {
  const cache = new Map();
  const baseUrl = new URL(relativePath, import.meta.url);
  const resolveFile = (specifier, fromUrl) => {
    if (specifier.startsWith("@/")) {
      const base = new URL(`../${specifier.slice(2)}`, import.meta.url);
      for (const ext of ["", ".ts", ".tsx", "/index.ts", "/index.tsx"]) {
        const candidate = new URL(`${base.href}${ext}`);
        if (existsSync(candidate) && statSync(candidate).isFile()) return candidate;
      }
    }
    if (specifier.startsWith(".")) {
      const base = new URL(specifier, fromUrl);
      for (const ext of ["", ".ts", ".tsx", "/index.ts", "/index.tsx"]) {
        const candidate = new URL(`${base.href}${ext}`);
        if (existsSync(candidate) && statSync(candidate).isFile()) return candidate;
      }
    }
    return null;
  };

  const load = (fileUrl) => {
    const key = fileUrl.href;
    if (cache.has(key)) return cache.get(key).exports;
    const mod = { exports: {} };
    cache.set(key, mod);
    const source = readFileSync(fileUrl, "utf8");
    const { outputText } = ts.transpileModule(source, {
      compilerOptions: {
        module: ts.ModuleKind.CommonJS,
        target: ts.ScriptTarget.ES2022,
        jsx: ts.JsxEmit.ReactJSX,
        esModuleInterop: true,
      },
      fileName: fileUrl.pathname,
    });
    const localRequire = (specifier) => {
      if (Object.hasOwn(overrides, specifier)) return overrides[specifier];
      const resolved = resolveFile(specifier, fileUrl);
      if (resolved) return load(resolved);
      return require(specifier);
    };
    const fn = new Function("require", "module", "exports", "__dirname", "__filename", outputText);
    fn(localRequire, mod, mod.exports, path.dirname(fileUrl.pathname), fileUrl.pathname);
    return mod.exports;
  };

  return load(baseUrl);
}

test("scrape settings renders recent refresh defaults, validates bounds, and saves values", async () => {
  const initialSetting = {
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
    recent_refresh_enabled: null,
    recent_refresh_interval_hours: null,
    recent_refresh_days: null,
    recent_refresh_ongoing_tv: null,
  };
  let saved = null;
  const errors = [];
  const toast = { info: () => {}, success: () => {}, error: (m) => errors.push(m) };

  const { ScrapeSettingsSection } = loadTsModule("../components/scrape-settings-section.tsx", {
    "@/components/brand-loader": { BrandLoader: () => React.createElement("span", null, "loading") },
    "@/components/feedback": { useToast: () => toast },
    "@/components/fingerprint-settings-card": {
      FingerprintSettingsCard: () => React.createElement("div", null, "fp"),
    },
    "@/components/probe-settings-card": {
      ProbeSettingsCard: () => React.createElement("div", null, "probe"),
    },
    "@/lib/api/scrape": {
      SCRAPE_DEFAULTS: { ...initialSetting },
      getScrapeConfig: async () => ({
        setting: { ...initialSetting },
        effective: {
          language_priority: ["zh-CN", "en-US"],
          cert_country_priority: ["CN", "US"],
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
          fingerprint_duration_secs: 180,
          fingerprint_sampling_mode: "adaptive",
          recent_refresh_enabled: true,
          recent_refresh_interval_hours: 24,
          recent_refresh_days: 14,
          recent_refresh_ongoing_tv: true,
        },
      }),
      previewScrapeNaming: async () => ({ movie: "", tv: "", movie_media_title: "", tv_media_title: "" }),
      saveScrapeConfig: async (setting) => {
        saved = { ...setting };
        return {
          setting: { ...setting },
          effective: {
            language_priority: ["zh-CN", "en-US"],
            cert_country_priority: ["CN", "US"],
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
            fingerprint_duration_secs: 180,
            fingerprint_sampling_mode: "adaptive",
            recent_refresh_enabled: setting.recent_refresh_enabled ?? true,
            recent_refresh_interval_hours: setting.recent_refresh_interval_hours ?? 24,
            recent_refresh_days: setting.recent_refresh_days ?? 14,
            recent_refresh_ongoing_tv: setting.recent_refresh_ongoing_tv ?? true,
          },
        };
      },
      fetchLanguageCandidates: async () => [],
      fetchCountryCandidates: async () => [],
    },
  });

  let renderer;
  await act(async () => {
    renderer = create(React.createElement(ScrapeSettingsSection));
  });

  const hoursInput = renderer.root.findByProps({ id: "scrape-recent-refresh-interval-hours" });
  const daysInput = renderer.root.findByProps({ id: "scrape-recent-refresh-days" });
  assert.equal(hoursInput.props.placeholder, "24");
  assert.equal(daysInput.props.placeholder, "14");

  const saveBtn = () =>
    renderer.root
      .findAllByType("button")
      .find((b) => b.children.some((c) => typeof c === "string" && c.includes("保存")));

  // Invalid hours rejected client-side.
  await act(async () => {
    hoursInput.props.onChange({ target: { value: "200" } });
  });
  await act(async () => {
    saveBtn().props.onClick();
  });
  assert.equal(saved, null);
  assert.ok(errors.some((msg) => msg.includes("1–168")));

  // Invalid days rejected client-side.
  errors.length = 0;
  await act(async () => {
    hoursInput.props.onChange({ target: { value: "12" } });
    daysInput.props.onChange({ target: { value: "400" } });
  });
  await act(async () => {
    saveBtn().props.onClick();
  });
  assert.equal(saved, null);
  assert.ok(errors.some((msg) => msg.includes("0–365")));

  // Valid values save cleanly.
  await act(async () => {
    daysInput.props.onChange({ target: { value: "7" } });
  });
  await act(async () => {
    saveBtn().props.onClick();
  });
  assert.equal(saved.recent_refresh_interval_hours, 12);
  assert.equal(saved.recent_refresh_days, 7);
});
