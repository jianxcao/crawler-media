"use client";

import type React from "react";

import { Modal } from "@/components/modal";
import type { UpgradePreparationView } from "@/lib/api/plugins";

export interface PendingUpgradeReauth {
  pluginId: string;
  pluginName: string;
  targetVersion: string;
  upgradePrep: UpgradePreparationView;
  baseRevision: number;
  autoEnable: boolean;
  password: string;
  executing: boolean;
  error: string | null;
}

export function PluginUpgradeReauthModal({
  pending,
  onPasswordChange,
  onClose,
  onConfirm,
}: {
  pending: PendingUpgradeReauth;
  onPasswordChange: (password: string) => void;
  onClose: () => void;
  onConfirm: (e: React.FormEvent) => void;
}) {
  return (
    <Modal
      open
      onClose={pending.executing ? () => {} : onClose}
      label={`更新 ${pending.pluginName}`}
      width="md"
    >
      <form onSubmit={onConfirm} className="space-y-4 p-6">
        <h2 className="text-title font-bold text-[var(--text)]">更新 {pending.pluginName}</h2>
        {pending.error && (
          <div
            role="alert"
            className="rounded-xl border border-[#ff6b6b]/30 bg-[#ff6b6b]/10 p-4 text-caption text-[#ff6b6b]"
          >
            {pending.error}
          </div>
        )}
        <p className="text-sub text-[var(--text-muted)]">
          更新到 v{pending.targetVersion} 需要管理员密码确认。
          {pending.upgradePrep.impact.summary ? `（${pending.upgradePrep.impact.summary}）` : ""}
        </p>
        <input
          type="password"
          required
          value={pending.password}
          onChange={(e) => onPasswordChange(e.target.value)}
          placeholder="管理员密码二次验证"
          className="input-glass w-full rounded-lg px-3 py-2 text-ui"
        />
        <div className="flex justify-end gap-2">
          <button
            type="button"
            disabled={pending.executing}
            onClick={onClose}
            className="btn-glass px-4 py-2 text-sub"
          >
            取消
          </button>
          <button
            type="submit"
            disabled={pending.executing || !pending.password}
            className="btn-accent rounded-full px-4 py-2 text-sub font-semibold disabled:opacity-50"
          >
            {pending.executing ? "更新中…" : "确认更新"}
          </button>
        </div>
      </form>
    </Modal>
  );
}
