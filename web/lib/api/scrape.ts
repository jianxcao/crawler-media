import { request } from "@/lib/http";

interface ApiEnvelope<T> {
  ok: boolean;
  data: T;
}

/** 刮削与整理设置（后端 `metadata.scrape` 域；空字段 = 跟随默认）。 */
export interface ScrapeSetting {
  language_priority: string[];
  cert_country_priority: string[];
  poster_mode: string;
  poster_language_priority: string[];
  backdrop_language_priority: string[];
  poster_min_width: number | null;
  backdrop_min_width: number | null;
  poster_size: string;
  backdrop_size: string;
  still_size: string;
  naming_entry_dir: string;
  naming_movie_file: string;
  naming_season_dir: string;
  naming_episode_file: string;
  mirror_images: boolean | null;
  mirror_nfo: boolean | null;
  mirror_episode_thumbs: boolean | null;
  theintrodb_enabled?: boolean | null;
  theintrodb_api_key?: string | null;
  fanart_api_key?: string | null;
  fanart_language?: string[];
  /** 声纹识别单集采样时长（秒），空 = 跟随默认 180（3 分钟）。 */
  fingerprint_duration_secs?: number | null;
  /** 声纹采样模式："full_window" | "adaptive"，空 = 跟随默认 "adaptive"。 */
  fingerprint_sampling_mode?: "full_window" | "adaptive" | "" | null;
  /** 是否启用全局定期刷新目录元数据（近期入库、未完结 TV、活跃订阅）。空 = 默认 true。 */
  recent_refresh_enabled?: boolean | null;
  /** 定期刷新目录元数据间隔（小时，1~168）。空 = 默认 24。 */
  recent_refresh_interval_hours?: number | null;
  /** 近期入库刷新窗口（天，0~365；0 表示不按近期入库天数筛选）。空 = 默认 14。 */
  recent_refresh_days?: number | null;
  /** 定期刷新是否包含未完结 TV Media。空 = 默认 true。 */
  recent_refresh_ongoing_tv?: boolean | null;
}

export interface EffectiveScrapeConfig {
  language_priority: string[];
  cert_country_priority: string[];
  poster_mode: string;
  poster_language_priority: string[];
  backdrop_language_priority: string[];
  poster_min_width: number;
  backdrop_min_width: number;
  poster_size: string;
  backdrop_size: string;
  still_size: string;
  naming_entry_dir: string;
  naming_movie_file: string;
  naming_season_dir: string;
  naming_episode_file: string;
  mirror_images: boolean;
  mirror_nfo: boolean;
  mirror_episode_thumbs: boolean;
  theintrodb_enabled: boolean;
  theintrodb_api_key: string | null;
  fanart_configured: boolean;
  fingerprint_duration_secs: number;
  fingerprint_sampling_mode: "full_window" | "adaptive" | string;
  recent_refresh_enabled: boolean;
  recent_refresh_interval_hours: number;
  recent_refresh_days: number;
  recent_refresh_ongoing_tv: boolean;
}

export interface ScrapeConfig {
  setting: ScrapeSetting;
  effective: EffectiveScrapeConfig;
}

export interface NamingPreview {
  movie: string;
  tv: string;
  movie_media_title: string;
  tv_media_title: string;
}

/** 默认设置：与后端默认值一致的展示常量（保存为空的字段 = 跟随默认）。 */
export const SCRAPE_DEFAULTS: ScrapeSetting = {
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

export async function getScrapeConfig(): Promise<ScrapeConfig> {
  const envelope = await request<ApiEnvelope<ScrapeConfig>>("/settings/scrape");
  return envelope.data;
}

export async function saveScrapeConfig(setting: ScrapeSetting): Promise<ScrapeConfig> {
  const envelope = await request<ApiEnvelope<ScrapeConfig>>("/settings/scrape", {
    method: "PUT",
    body: JSON.stringify({ setting }),
  });
  return envelope.data;
}

export async function previewScrapeNaming(): Promise<NamingPreview> {
  const envelope = await request<ApiEnvelope<NamingPreview>>("/settings/scrape/preview-naming", {
    method: "POST",
  });
  return envelope.data;
}

export interface LanguageCandidate {
  code: string;
  name: string;
  english_name: string;
}

/** TMDB configuration 语种全表（设置页「更多语言」搜索）。 */
export async function fetchLanguageCandidates(): Promise<LanguageCandidate[]> {
  const envelope = await request<ApiEnvelope<{ languages: LanguageCandidate[] }>>(
    "/settings/languages",
  );
  return envelope.data?.languages ?? [];
}

export interface CountryCandidate {
  code: string;
  name: string;
  english_name: string;
}

/** TMDB configuration 地区全表（设置页「更多地区」搜索）。 */
export async function fetchCountryCandidates(): Promise<CountryCandidate[]> {
  const envelope = await request<ApiEnvelope<{ countries: CountryCandidate[] }>>(
    "/settings/countries",
  );
  return envelope.data?.countries ?? [];
}
