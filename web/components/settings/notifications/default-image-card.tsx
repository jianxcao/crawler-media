"use client";

import { useEffect, useRef, useState } from "react";

import { PhotoIcon, TrashIcon } from "@/components/icons";
import {
  type DefaultNotificationImageMode,
  type NotificationSettings,
} from "@/lib/api/notifications";

const MAX_UPLOAD_BYTES = 5 * 1024 * 1024;
const BUILTIN_PREVIEW_URL = "/notification-default-banner.jpg";

const MODE_OPTIONS: {
  id: DefaultNotificationImageMode;
  label: string;
  desc: string;
}[] = [
  { id: "builtin", label: "内置横幅", desc: "默认随程序附带的通知封面" },
  { id: "upload", label: "上传图片", desc: "JPG / PNG，最大 5 MiB" },
  { id: "url", label: "远程 URL", desc: "通过 SSRF 安全校验的公网图片地址" },
  { id: "none", label: "禁用封面", desc: "无海报事件将以纯文本发送" },
];

export interface DefaultImageCardProps {
  settings: NotificationSettings | null;
  busy: boolean;
  onSave: (body: {
    default_image_mode: DefaultNotificationImageMode;
    default_image_url?: string | null;
  }) => Promise<void>;
  onUpload: (file: File) => Promise<void>;
  onDeleteUpload: () => Promise<void>;
}

export function DefaultImageCard({
  settings,
  busy,
  onSave,
  onUpload,
  onDeleteUpload,
}: DefaultImageCardProps) {
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const urlInputRef = useRef<HTMLInputElement | null>(null);
  const [urlDraft, setUrlDraft] = useState(settings?.default_image_url ?? "");
  const [localPreview, setLocalPreview] = useState<string | null>(null);
  const [urlFailed, setUrlFailed] = useState(false);
  const [urlError, setUrlError] = useState("");
  const [uploadError, setUploadError] = useState("");

  useEffect(() => {
    setUrlDraft(settings?.default_image_url ?? "");
    setUrlFailed(false);
  }, [settings?.default_image_url]);

  useEffect(() => {
    return () => {
      if (localPreview) URL.revokeObjectURL(localPreview);
    };
  }, [localPreview]);

  if (!settings) {
    return (
      <section className="css-glass !rounded-2xl p-5">
        <p className="text-caption text-[var(--text-faint)]">正在加载默认通知封面配置…</p>
      </section>
    );
  }

  const mode = settings.default_image_mode;

  const handleModeChange = async (next: DefaultNotificationImageMode) => {
    if (busy || next === mode) return;
    setUploadError("");
    setUrlError("");
    if (next === "url") {
      if (!urlDraft.trim()) {
        setUrlError("请先填写远程图片 URL");
        urlInputRef.current?.focus();
        return;
      }
      await onSave({ default_image_mode: "url", default_image_url: urlDraft.trim() });
      return;
    }
    if (next === "upload" && !settings.has_uploaded_image) {
      fileInputRef.current?.click();
      return;
    }
    await onSave({
      default_image_mode: next,
      default_image_url: settings.default_image_url,
    });
  };

  const handleFilePicked = async (event: React.ChangeEvent<HTMLInputElement>) => {
    const file = event.target.files?.[0];
    event.target.value = "";
    if (!file) return;
    setUploadError("");
    if (!["image/jpeg", "image/png"].includes(file.type)) {
      setUploadError("仅支持 JPG 或 PNG 图片");
      return;
    }
    if (file.size > MAX_UPLOAD_BYTES) {
      setUploadError("图片大小不能超过 5 MiB");
      return;
    }
    const previewUrl = URL.createObjectURL(file);
    try {
      await onUpload(file);
      if (localPreview) URL.revokeObjectURL(localPreview);
      setLocalPreview(previewUrl);
    } catch (error) {
      URL.revokeObjectURL(previewUrl);
      setUploadError((error as Error).message || "上传失败");
    }
  };

  const handleRemoveUpload = async () => {
    setUploadError("");
    try {
      await onDeleteUpload();
      if (localPreview) {
        URL.revokeObjectURL(localPreview);
        setLocalPreview(null);
      }
    } catch {
      /* caller reports toast error; keep localPreview intact */
    }
  };

  const handleSaveUrl = async () => {
    const trimmed = urlDraft.trim();
    if (!trimmed) {
      setUrlError("请先填写远程图片 URL");
      urlInputRef.current?.focus();
      return;
    }
    if (busy) return;
    setUrlFailed(false);
    setUrlError("");
    await onSave({ default_image_mode: "url", default_image_url: trimmed });
  };

  return (
    <section className="css-glass !rounded-2xl p-5">
      <div className="flex flex-col gap-5 lg:flex-row lg:items-start lg:justify-between">
        <div className="min-w-0 flex-1 space-y-4">
          <div>
            <h3 className="text-sub font-semibold text-[var(--text)]">默认通知封面</h3>
            <p className="mt-1 text-caption leading-5 text-[var(--text-muted)]">
              当通知事件未携带媒体海报时使用该封面。单个渠道可在编辑弹窗中单独关闭默认封面。
            </p>
          </div>

          <div className="grid gap-2 sm:grid-cols-2 xl:grid-cols-4">
            {MODE_OPTIONS.map((option) => {
              const active = mode === option.id;
              return (
                <button
                  key={option.id}
                  type="button"
                  disabled={busy}
                  aria-pressed={active}
                  onClick={() => void handleModeChange(option.id)}
                  className={`rounded-xl border px-3 py-2.5 text-left transition disabled:opacity-50 ${
                    active
                      ? "border-[var(--accent)]/60 bg-[var(--accent-soft)] text-[var(--text)]"
                      : "border-white/[0.08] bg-white/[0.03] text-[var(--text-muted)] hover:bg-white/[0.06]"
                  }`}
                >
                  <span className="block text-ui font-medium">{option.label}</span>
                  <span className="mt-0.5 block text-caption text-[var(--text-faint)]">
                    {option.desc}
                  </span>
                </button>
              );
            })}
          </div>

          <input
            ref={fileInputRef}
            type="file"
            accept="image/jpeg,image/png"
            className="hidden"
            onChange={(e) => void handleFilePicked(e)}
          />

          <div className="flex flex-wrap items-center gap-2.5">
            <button
              type="button"
              disabled={busy}
              onClick={() => fileInputRef.current?.click()}
              className="btn-glass btn-glass--muted px-3.5 py-1.5 text-caption font-medium"
            >
              <PhotoIcon className="size-3.5" />
              <span>{settings.has_uploaded_image ? "替换上传图片" : "上传 JPG / PNG"}</span>
            </button>
            {settings.has_uploaded_image && (
              <button
                type="button"
                disabled={busy}
                onClick={() => void handleRemoveUpload()}
                className="btn-glass btn-glass--danger px-3 py-1.5 text-caption font-medium"
              >
                <TrashIcon className="size-3.5" />
                <span>移除已上传图片</span>
              </button>
            )}
            {uploadError && (
              <span role="alert" className="text-caption text-[var(--danger)]">
                {uploadError}
              </span>
            )}
          </div>

          <div className="space-y-1.5">
            <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
              <input
                ref={urlInputRef}
                type="url"
                aria-label="默认通知封面 URL"
                value={urlDraft}
                onChange={(e) => {
                  setUrlDraft(e.target.value);
                  setUrlFailed(false);
                  if (urlError) setUrlError("");
                }}
                placeholder="https://example.com/notification-banner.jpg"
                disabled={busy}
                className="min-w-0 flex-1 rounded-xl border border-white/[0.08] bg-white/[0.04] px-3 py-2 text-ui text-[var(--text)] outline-none placeholder:text-[var(--text-faint)] focus:border-[var(--accent)]/60"
              />
              <button
                type="button"
                disabled={busy || !urlDraft.trim()}
                onClick={() => void handleSaveUrl()}
                className="btn-glass px-4 py-2 text-caption font-medium disabled:opacity-40"
              >
                保存并启用 URL
              </button>
            </div>
            {urlError && (
              <p role="alert" className="text-caption text-[var(--danger)]">
                {urlError}
              </p>
            )}
          </div>
        </div>

        <div className="w-full shrink-0 lg:w-64">
          <div className="relative aspect-[16/9] overflow-hidden rounded-xl border border-white/[0.1] bg-black/30">
            {mode === "builtin" && (
              <img
                src={BUILTIN_PREVIEW_URL}
                alt="内置默认通知封面"
                className="size-full object-cover"
              />
            )}
            {mode === "upload" && localPreview && (
              <img
                src={localPreview}
                alt="已上传默认通知封面预览"
                className="size-full object-cover"
              />
            )}
            {mode === "upload" && !localPreview && (
              <div className="flex size-full flex-col items-center justify-center gap-1.5 px-4 text-center">
                <PhotoIcon className="size-6 text-[var(--accent)]" />
                <span className="text-caption font-medium text-[var(--text)]">
                  {settings.has_uploaded_image ? "已保存自定义封面" : "尚未上传图片"}
                </span>
                <span className="text-[11px] text-[var(--text-faint)]">
                  发送通知时自动读取服务端文件
                </span>
              </div>
            )}
            {mode === "url" && settings.default_image_url && !urlFailed && (
              <img
                src={settings.default_image_url}
                alt="远程默认通知封面"
                className="size-full object-cover"
                onError={() => setUrlFailed(true)}
              />
            )}
            {mode === "url" && (!settings.default_image_url || urlFailed) && (
              <div className="flex size-full flex-col items-center justify-center gap-1 px-4 text-center text-caption text-[var(--text-faint)]">
                <PhotoIcon className="size-5 opacity-60" />
                <span>{urlFailed ? "浏览器预览加载失败，请确认 URL 可访问" : "请填写远程图片 URL"}</span>
              </div>
            )}
            {mode === "none" && (
              <div className="flex size-full flex-col items-center justify-center gap-1 px-4 text-center text-caption text-[var(--text-faint)]">
                <span>已禁用默认封面</span>
                <span className="text-[11px]">仅在有媒体海报时附带图片</span>
              </div>
            )}
          </div>
          <p className="mt-2 text-center text-[11px] text-[var(--text-faint)]">
            当前模式：{MODE_OPTIONS.find((m) => m.id === mode)?.label ?? mode}
          </p>
        </div>
      </div>
    </section>
  );
}
