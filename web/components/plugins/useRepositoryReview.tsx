"use client";

import { useEffect, useRef, useState } from "react";

import { useToast } from "@/components/feedback";
import { Modal } from "@/components/modal";
import {
  ensureOperationSucceeded,
  type InstallationPreparationView,
  type PluginCatalogEntryView,
  preparePluginInstall,
  waitOperationTerminal,
} from "@/lib/api/plugins";

import type { PackagePreparation } from "./PluginGrantReview";
import {
  assertPackageTarget,
  canResetUpgrade,
  prepareUpgradeWithSavedConfig,
  PreparedPluginReview,
} from "./PluginUploadModal";

interface Target {
  repoId: string;
  entry: PluginCatalogEntryView;
  mode: "install" | "upgrade";
}

interface Review extends Target {
  prep: PackagePreparation | null;
  policy: "preserve" | "reset";
  useDefaults: boolean;
  error?: string;
}

// Repository installs and upgrades share one consent boundary. A reset always
// creates a new preparation from the original repository, never the current tab.
export function useRepositoryReview(onChanged: () => Promise<void> | void, pluginId?: string) {
  const toast = useToast();
  const [review, setReview] = useState<Review | null>(null);
  const [preparing, setPreparing] = useState<string | null>(null);
  const [executing, setExecuting] = useState(false);
  const sequence = useRef(0);
  useEffect(() => () => { sequence.current++; }, [pluginId]);

  async function prepare(target: Target, policy: "preserve" | "reset" = "preserve", useDefaults = false) {
    const { entry, repoId, mode } = target;
    const request = ++sequence.current;
    const pending = { entry, repoId, mode, policy, useDefaults, prep: null };
    setPreparing(entry.id);
    if (review) setReview(pending);
    try {
      let prep: PackagePreparation;
      const expected = { hash: entry.sha256, version: entry.version, pluginId: entry.id };
      if (mode === "install") {
        const op = await preparePluginInstall({ repo_id: repoId, plugin_id: entry.id, version: entry.version });
        prep = ensureOperationSucceeded(await waitOperationTerminal(op, 60_000)).result as InstallationPreparationView;
        assertPackageTarget(prep, { ...expected, revision: 0 });
      } else {
        const result = await prepareUpgradeWithSavedConfig(entry.id, { repo_id: repoId, version: entry.version }, policy, useDefaults);
        prep = result.prep;
        assertPackageTarget(prep, { ...expected, revision: result.baseRevision, policy });
      }
      if (request === sequence.current) setReview({ ...pending, prep });
    } catch (err) {
      if (request !== sequence.current) return;
      if (mode === "upgrade" && canResetUpgrade(err)) {
        setReview({ ...pending, error: (err as Error).message || "更新预检失败" });
      } else {
        setReview(null);
        toast.error((err as Error).message || "插件预检失败");
      }
    } finally {
      if (request === sequence.current) setPreparing(null);
    }
  }

  const busy = preparing !== null || executing;
  const close = () => setReview(null);
  const title = review ? (review.mode === "install" ? "安装 " : "更新 ") + review.entry.name : "";
  const dialog = review && (!pluginId || review.entry.id === pluginId) && (
    <Modal open onClose={busy ? () => {} : close} label={title} width="lg">
      <div className="space-y-4 p-6">
        <h2 className="text-title font-bold text-[var(--text)]">{title}</h2>
        {review.prep ? (
          <PreparedPluginReview prep={review.prep} source={"仓库 " + review.repoId}
            useDefaults={review.useDefaults} busy={busy} setBusy={setExecuting}
            onCancel={close} onInvalid={(message) => { close(); toast.error(message); }}
            onCompleted={() => { close(); return onChanged(); }} />
        ) : preparing ? (
          <p role="status">正在检查插件兼容性…</p>
        ) : (
          <>
            <p role="alert" className="text-caption text-[var(--danger)]">{review.error}</p>
            <div className="flex flex-wrap gap-2">
              <button type="button" onClick={() => void prepare(review, "reset", review.useDefaults)}
                className="btn-glass px-3 py-1.5 text-caption">以重置状态模式重试</button>
              <button type="button" onClick={() => void prepare(review, review.policy, true)}
                className="btn-glass px-3 py-1.5 text-caption">使用新版默认配置重试</button>
            </div>
            <div className="flex justify-end">
              <button type="button" onClick={close} className="btn-glass px-4 py-2 text-sub">取消</button>
            </div>
          </>
        )}
      </div>
    </Modal>
  );
  return { prepare, dialog, busyPluginId: preparing ?? review?.entry.id ?? null };
}
