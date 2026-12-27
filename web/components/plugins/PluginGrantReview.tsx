"use client";

import { useState } from "react";

import type { InstallationPreparationView, PluginGrantSpec, UpgradePreparationView } from "@/lib/api/plugins";

import { grantCandidates, grantKey } from "./plugin-grants";

export type PackagePreparation = InstallationPreparationView | UpgradePreparationView;

interface ReviewProps {
  prep: PackagePreparation;
  source: string;
  useDefaults?: boolean;
  local?: boolean;
  busy: boolean;
  error: string | null;
  onConfirm: (keys: ReadonlySet<string>, reauthPassword: string) => void;
  onCancel: () => void;
}

function GrantLabel({ grant, action }: { grant: PluginGrantSpec; action: "新增" | "保留" | "移除" }) {
  const scope = grant.scope === "Global" ? "全局 (Global)"
    : "Site" in grant.scope ? "Site: " + grant.scope.Site
    : grant.scope.Object.kind + ": " + grant.scope.Object.id;
  return (
    <span className="min-w-0 space-y-1 break-all">
      <span className="flex flex-wrap items-center gap-2">
        <span className="font-mono">{grant.capability}</span>
        <span className={action === "新增" ? "text-sky-200" : "text-[var(--text-muted)]"}>{action}</span>
        {grant.sensitive && <span className="rounded bg-amber-400/15 px-1.5 py-0.5 text-amber-200">敏感</span>}
      </span>
      <span className="block font-mono text-[var(--text-muted)]">{scope}</span>
    </span>
  );
}

function isLocalOrPrivateOrigin(origin: string): boolean {
  let host = "";
  try {
    host = new URL(origin).hostname.toLowerCase().replace(/^\[|\]$/g, "");
  } catch {
    return false;
  }
  if (!host) return false;
  if (host.includes(":")) {
    return (
      host === "::1"
      || host === "::"
      || host.startsWith("fe80:")
      || host.startsWith("fc")
      || host.startsWith("fd")
      || host.startsWith("::ffff:")
    );
  }
  if (
    host === "localhost"
    || host.endsWith(".localhost")
    || host.endsWith(".local")
    || host.endsWith(".internal")
    || host === "0.0.0.0"
    || !host.includes(".")
  ) return true;
  const parts = host.split(".");
  if (parts.length !== 4 || !parts.every((p) => /^\d+$/.test(p))) return false;
  const [a, b] = parts.map(Number);
  return a === 127 || a === 10 || a === 0 || (a === 192 && b === 168)
    || (a === 172 && b >= 16 && b <= 31) || (a === 169 && b === 254)
    || (a === 100 && b >= 64 && b <= 127);
}

function PackageDetails({ prep, source, useDefaults }: ReviewProps) {
  const upgrade = "state_policy" in prep ? prep : null;
  const httpDests = prep.http_destinations ?? [];
  return (
    <div className="space-y-3 break-all text-caption">
      <div className="space-y-1.5 rounded-xl border border-white/10 bg-white/[0.03] p-3.5">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <span className="font-semibold">{prep.plugin_id} · v{prep.version}</span>
        </div>
        <p>来源：{source}</p>
        <p className="font-mono text-[var(--text-muted)]">SHA-256: {prep.package_hash}</p>
        <p>{prep.impact.summary}</p>
        <p className="text-[var(--text-muted)]">预检有效至 {new Date(prep.expires_at).toLocaleString()}</p>
      </div>
      {httpDests.length > 0 && (
        <div className="space-y-1.5 rounded-xl border border-white/10 bg-white/[0.03] p-3.5">
          <div className="font-medium">声明的 HTTP 访问目标</div>
          <ul className="space-y-1">
            {httpDests.map((dest) => {
              const target = `${dest.origin.replace(/\/+$/, "")}${dest.path_prefix.startsWith("/") ? dest.path_prefix : `/${dest.path_prefix}`}`;
              const isPrivate = isLocalOrPrivateOrigin(dest.origin);
              return (
                <li
                  key={`${dest.origin}|${dest.path_prefix}|${dest.methods.join(",")}`}
                  className={isPrivate
                    ? "flex flex-wrap items-center gap-2 rounded-lg border border-amber-400/30 bg-amber-400/10 px-2.5 py-1.5 text-amber-100"
                    : "flex flex-wrap items-center gap-2 px-1 py-0.5"}
                >
                  <span className="font-mono text-[var(--text-muted)]">{dest.methods.join(", ")}</span>
                  <span className="font-mono">{target}</span>
                  {isPrivate && (
                    <span className="rounded bg-amber-400/20 px-1.5 py-0.5 text-amber-200">本地/内网</span>
                  )}
                </li>
              );
            })}
          </ul>
        </div>
      )}
      {upgrade && (
        <div className="space-y-1.5 rounded-xl border border-white/10 bg-white/[0.03] p-3.5">
          <div className="font-medium">状态与配置迁移预览</div>
          <p>状态结构版本：v{upgrade.state_diff.old_state_schema} → v{upgrade.state_diff.new_state_schema}</p>
          <p>配置结构版本：{upgrade.config_diff.old_schema_revision ?? "无"} → {upgrade.config_diff.new_schema_revision}</p>
          <p className={useDefaults ? "text-amber-200" : undefined}>
            {useDefaults ? "将使用新版默认配置覆盖原配置" : "保留已保存的配置"}
          </p>
          {upgrade.state_policy === "reset" ? (
            upgrade.state_diff.reset_preview && typeof upgrade.state_diff.reset_preview.removes_private_data === "boolean" ? (
              <div className="space-y-1">
                <p className="text-amber-200">
                  {`将重置插件私有状态，清空 KV ${upgrade.state_diff.reset_preview.kv_entries} 项 / Blob ${upgrade.state_diff.reset_preview.blob_entries} 项`}
                </p>
                {upgrade.state_diff.reset_preview.removes_private_data && (
                  <p role="alert" className="text-amber-200">
                    注意：完整重置将删除整个进程插件私有目录（含私有状态与本地数据文件）。
                  </p>
                )}
              </div>
            ) : (
              <p role="alert" className="text-amber-200">状态重置预检信息不完整，请重新预检。</p>
            )
          ) : <p>保留插件私有状态</p>}
        </div>
      )}
    </div>
  );
}

export function PluginGrantReview(props: ReviewProps) {
  const { prep, onCancel } = props;
  let rows: ReturnType<typeof grantCandidates>;
  try {
    rows = grantCandidates(prep.grant_diff);
  } catch {
    return (
      <div className="space-y-3">
        <p role="alert">授权范围不完整或互相矛盾，请重新预检。</p>
        <button type="button" onClick={onCancel} className="btn-glass px-4 py-2 text-sub">取消</button>
      </div>
    );
  }
  // Reset every choice synchronously, including the password.
  return <ReviewForm key={JSON.stringify([prep.preparation_id, prep.package_hash])} {...props} rows={rows} />;
}

function ReviewForm(props: ReviewProps & { rows: ReturnType<typeof grantCandidates> }) {
  const { prep, busy, error, onConfirm, onCancel, rows } = props;
  const upgrade = "state_policy" in prep;
  const [keys, setKeys] = useState(() => new Set(rows.filter((r) => !r.added).map((r) => r.key)));
  const [reauthPassword, setPassword] = useState("");
  const selected = new Set(rows.filter((row) => keys.has(row.key)).map((row) => row.grant.capability));
  const missing = prep.grant_diff.required.filter((cap) => !selected.has(cap));
  const resetPreviewInvalid = upgrade && prep.state_policy === "reset" && (
    !prep.state_diff.reset_preview || typeof prep.state_diff.reset_preview.removes_private_data !== "boolean"
  );
  const isProcess = prep.runtime === "process";
  const procPreview = isProcess ? prep.process_preview : null;
  const processPreviewValid = !isProcess || (
    Boolean(procPreview)
    && typeof procPreview?.platform === "string"
    && procPreview.platform.trim().length > 0
    && typeof procPreview.binary_sha256 === "string"
    && /^[0-9a-f]{64}$/i.test(procPreview.binary_sha256)
  );
  const blocked = busy || missing.length > 0 || resetPreviewInvalid || !processPreviewValid || (prep.impact.requires_reauth && !reauthPassword);
  const action = upgrade ? (props.local ? "升级" : "更新") : "安装";

  return (
    <form className="space-y-4" onSubmit={(e) => {
      e.preventDefault();
      if (!blocked) onConfirm(keys, reauthPassword);
    }}>
      <PackageDetails {...props} />
      {isProcess && (
        <div role="note" className="space-y-1.5 rounded-xl border border-amber-400/35 bg-amber-400/10 p-3 text-caption text-amber-100">
          <p>该插件为独立进程插件，安装或升级后不会自动启用，需在详情页核对包与二进制摘要并单独授予进程执行信任才会启动。</p>
          {processPreviewValid && procPreview ? (
            <div className="space-y-1 font-mono text-[var(--text-muted)]">
              <p>平台：{procPreview.platform}</p>
              <p>二进制 SHA-256：{procPreview.binary_sha256}</p>
              {procPreview.writable_dir_slots.length > 0 && (
                <p>可写目录槽位：{procPreview.writable_dir_slots.join(", ")}</p>
              )}
              {procPreview.public_routes.length > 0 && (
                <ul className="space-y-0.5">
                  {procPreview.public_routes.map((route) => (
                    <li key={`${route.method}:${route.path}`}>
                      公开路由：{route.method} {route.path}
                      {route.allow_external_redirect ? "（允许外部 302 跳转）" : ""}
                    </li>
                  ))}
                </ul>
              )}
            </div>
          ) : (
            <p role="alert" className="text-amber-200">当前平台的运行信息不完整，请重新预检</p>
          )}
        </div>
      )}
      <fieldset disabled={busy} className="min-w-0 space-y-2 text-caption">
        <legend className="mb-1 font-medium">权限及对象范围</legend>
        {!rows.length && <p>未声明额外权限。</p>}
        {rows.map(({ key, grant, added }) => (
          <label key={key} className="flex min-h-11 cursor-pointer items-center gap-3 rounded-lg border border-white/10 px-3 py-2">
            <input type="checkbox" checked={keys.has(key)} className="size-4 shrink-0 accent-[var(--accent-2)]"
              onChange={() => setKeys((prev) => {
                const next = new Set(prev);
                if (next.has(key)) next.delete(key); else next.add(key);
                return next;
              })} />
            <GrantLabel grant={grant} action={added ? "新增" : "保留"} />
          </label>
        ))}
        {prep.grant_diff.removed.map((grant) => (
          <div key={grantKey(grant)} className="flex rounded-lg bg-white/[0.03] px-3 py-2 text-[var(--text-muted)]">
            <GrantLabel grant={grant} action="移除" />
          </div>
        ))}
        {missing.length > 0 && (
          <p className="break-all text-amber-200">每个必需能力至少选择一个范围。尚未选择：{missing.join("、")}</p>
        )}
        <p className="text-[var(--text-muted)]">此操作不授予前端信任。如需运行插件界面，请在详情页单独核对包摘要并验证密码。</p>
        {upgrade ? (
          <p>
            {isProcess
              ? "进程插件升级后保持停用，须重新授予进程执行信任后手动启动。"
              : prep.impact.requires_drain ? "升级后重新启用插件，仅恢复先前已启用的任务。" : "升级后插件保持停用。"}
          </p>
        ) : (
          <p>安装后插件保持停用。请先配置，再在插件列表或详情页启动。</p>
        )}
        {prep.impact.requires_reauth && (
          <label className="block space-y-1">
            <span>管理员密码二次验证</span>
            <input type="password" required autoComplete="current-password" value={reauthPassword}
              onChange={(e) => setPassword(e.target.value)} placeholder="管理员密码二次验证"
              className="input-glass w-full rounded-lg px-3 py-2 text-ui" />
          </label>
        )}
      </fieldset>
      {error && <p role="alert" className="text-caption text-[var(--danger)]">{error}</p>}
      <div className="flex justify-end gap-2">
        <button type="button" disabled={busy} onClick={onCancel} className="btn-glass px-4 py-2 text-sub">
          {resetPreviewInvalid ? "重新预检" : props.local ? "返回" : "取消"}
        </button>
        <button type="submit" disabled={blocked} className="btn-accent rounded-full px-4 py-2 text-sub font-semibold disabled:opacity-50">
          {busy ? "执行中…" : "确认" + action}
        </button>
      </div>
    </form>
  );
}
