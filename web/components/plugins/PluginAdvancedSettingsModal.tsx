"use client";

import { useCallback, useEffect, useState } from "react";

import { useToast } from "@/components/feedback";
import { Modal } from "@/components/modal";
import {
  listPluginRepositories,
  type PluginRepositoryInput,
  type PluginRepositoryView,
  savePluginRepositories,
} from "@/lib/api/plugins";

export function resolvePluginRepositoryHref(indexUrl: string): string | null {
  let parsed: URL;
  try {
    parsed = new URL(indexUrl.trim());
  } catch {
    return null;
  }
  if (parsed.protocol !== "https:" && parsed.protocol !== "http:") {
    return null;
  }
  const host = parsed.hostname.toLowerCase();
  const segments = parsed.pathname.split("/").filter(Boolean);

  if (host === "raw.githubusercontent.com" && segments.length >= 2) {
    return `https://github.com/${segments[0]}/${segments[1]}`;
  }
  if (host === "github.com" && segments.length >= 2) {
    return `https://github.com/${segments[0]}/${segments[1]}`;
  }
  if (host === "cdn.jsdelivr.net" && segments[0] === "gh" && segments.length >= 3) {
    const repo = segments[2].split("@")[0];
    if (repo) {
      return `https://github.com/${segments[1]}/${repo}`;
    }
  }
  if (host === "gitlab.com") {
    const markerIdx = segments.indexOf("-");
    if (markerIdx >= 2) {
      return `https://gitlab.com/${segments.slice(0, markerIdx).join("/")}`;
    }
  }
  if (host === "gitee.com" && segments.length >= 2) {
    return `https://gitee.com/${segments[0]}/${segments[1]}`;
  }
  return parsed.toString();
}

export function PluginAdvancedSettingsModal({
  open,
  onClose,
  onOpenUpload,
  onChanged,
}: {
  open: boolean;
  onClose: () => void;
  onOpenUpload: () => void;
  onChanged: () => Promise<void> | void;
}) {
  const toast = useToast();
  const [repos, setRepos] = useState<PluginRepositoryView[]>([]);
  const [loading, setLoading] = useState(false);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [newRepo, setNewRepo] = useState({ id: "", name: "", index_url: "" });

  const loadSources = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const repoRes = await listPluginRepositories();
      setRepos(repoRes.repositories);
      setLoaded(true);
    } catch (err) {
      setError((err as Error).message || "加载插件仓库源失败");
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    if (open) {
      void loadSources();
    } else {
      setLoaded(false);
    }
  }, [open, loadSources]);

  async function persistRepositories(
    next: PluginRepositoryInput[],
    message: string,
  ): Promise<boolean> {
    if (loading || !loaded) return false;
    setBusy(true);
    try {
      setRepos((await savePluginRepositories(next)).repositories);
      toast.success(message);
      await onChanged();
      return true;
    } catch (err) {
      toast.error((err as Error).message || "保存仓库列表失败");
      return false;
    } finally {
      setBusy(false);
    }
  }

  async function handleAddRepo(e: React.FormEvent) {
    e.preventDefault();
    if (loading || !loaded) return;
    const id = newRepo.id.trim();
    const index_url = newRepo.index_url.trim();
    if (!id || !index_url) return;
    const saved = await persistRepositories(
      [...repos, { id, name: newRepo.name.trim() || id, index_url, enabled: true, builtin: false }],
      "已添加插件仓库",
    );
    if (saved) {
      setNewRepo({ id: "", name: "", index_url: "" });
    }
  }

  if (!open) return null;

  return (
    <Modal open onClose={() => { if (!busy) onClose(); }} label="插件仓库与本地安装" width="lg">
      <div className="max-h-[82vh] space-y-5 overflow-y-auto p-6 scroll-thin">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h2 className="text-title font-bold text-[var(--text)]">插件仓库与本地安装</h2>
          <div className="flex items-center gap-2">
            <button
              type="button"
              disabled={busy}
              onClick={onOpenUpload}
              className="btn-accent rounded-full px-3.5 py-1.5 text-caption font-semibold disabled:opacity-50"
            >
              本地上传安装 (.cmplugin)
            </button>
            <button
              type="button"
              disabled={busy}
              onClick={() => {
                if (!busy) onClose();
              }}
              className="btn-glass px-3 py-1.5 text-caption disabled:opacity-50"
            >
              关闭
            </button>
          </div>
        </div>

        {error && (
          <div role="alert" className="rounded-xl border border-[var(--danger)]/30 bg-[var(--danger)]/10 px-4 py-3 text-sub text-[var(--danger)]">
            {error}
          </div>
        )}

        <section className="css-glass space-y-4 p-5">
          <div>
            <h3 className="text-body font-semibold text-[var(--text)]">插件市场仓库源</h3>
            <p className="mt-0.5 text-caption text-[var(--text-muted)]">
              添加作者的 GitHub 仓库索引地址 (index.json) 后即可在插件市场直接安装与更新，系统会自动通过 HTTPS 与 SHA-256 校验包完整性。
            </p>
          </div>
          {loading ? (
            <p className="text-caption text-[var(--text-muted)]">加载中…</p>
          ) : (
            <div className="space-y-2">
              {repos.map((repo) => {
                const repoHref = resolvePluginRepositoryHref(repo.index_url);
                return (
                <div
                  key={repo.id}
                  className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-white/[0.08] bg-white/[0.02] px-4 py-3"
                >
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-sub font-medium text-[var(--text)]">{repo.name}</span>
                      <span className="rounded-full border border-white/10 bg-white/[0.04] px-2 py-0.5 text-micro text-[var(--text-faint)]">
                        {repo.builtin ? "官方内置" : repo.id}
                      </span>
                    </div>
                    <p
                      title={repo.index_url}
                      className="truncate font-mono text-[11px] text-[var(--text-faint)]"
                    >
                      {repo.index_url}
                    </p>
                  </div>
                  <div className="flex items-center gap-2">
                    {repoHref && (
                      <a
                        href={repoHref}
                        target="_blank"
                        rel="noopener noreferrer"
                        title={`打开 ${repo.name} 仓库 (${repoHref})`}
                        className="btn-glass inline-flex items-center gap-1 px-3 py-1 text-caption font-medium"
                      >
                        打开仓库
                        <span aria-hidden="true" className="text-[11px] opacity-75">↗</span>
                      </a>
                    )}
                    <button
                      type="button"
                      disabled={busy || loading || !loaded}
                      onClick={() =>
                        void persistRepositories(
                          repos.map((r) => (r.id === repo.id ? { ...r, enabled: !r.enabled } : r)),
                          repo.enabled ? `已停用仓库 ${repo.name}` : `已启用仓库 ${repo.name}`,
                        )
                      }
                      className="btn-glass px-3 py-1 text-caption font-medium"
                    >
                      {repo.enabled ? "已启用" : "已停用"}
                    </button>
                    {!repo.builtin && (
                      <button
                        type="button"
                        disabled={busy || loading || !loaded}
                        onClick={() =>
                          void persistRepositories(
                            repos.filter((r) => r.id !== repo.id),
                            `已移除仓库 ${repo.name}`,
                          )
                        }
                        className="btn-glass btn-glass--danger px-3 py-1 text-caption font-medium"
                      >
                        移除
                      </button>
                    )}
                  </div>
                </div>
                );
              })}
            </div>
          )}
          <form onSubmit={(e) => void handleAddRepo(e)} className="grid gap-2.5 border-t border-white/[0.08] pt-4 sm:grid-cols-4">
            <input
              type="text"
              required
              value={newRepo.id}
              onChange={(e) => setNewRepo((s) => ({ ...s, id: e.target.value }))}
              placeholder="仓库 ID (如 community)"
              className="input-glass rounded-lg px-3 py-2 text-caption"
            />
            <input
              type="text"
              value={newRepo.name}
              onChange={(e) => setNewRepo((s) => ({ ...s, name: e.target.value }))}
              placeholder="显示名称"
              className="input-glass rounded-lg px-3 py-2 text-caption"
            />
            <input
              type="url"
              required
              value={newRepo.index_url}
              onChange={(e) => setNewRepo((s) => ({ ...s, index_url: e.target.value }))}
              placeholder="https://.../registry/index.json"
              className="input-glass rounded-lg px-3 py-2 text-caption sm:col-span-2"
            />
            <div className="flex justify-end sm:col-span-4">
              <button
                type="submit"
                disabled={busy || loading || !loaded || !newRepo.id.trim() || !newRepo.index_url.trim()}
                className="btn-accent rounded-full px-4 py-1.5 text-caption font-semibold disabled:opacity-50"
              >
                添加仓库源
              </button>
            </div>
          </form>
        </section>
      </div>
    </Modal>
  );
}
