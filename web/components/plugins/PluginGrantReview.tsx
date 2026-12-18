"use client";

import { useState } from "react";

import type { InstallationPreparationView, PluginGrantSpec, UpgradePreparationView } from "@/lib/api/plugins";

import { grantCandidates, grantKey } from "./plugin-grants";

export type PackagePreparation = InstallationPreparationView | UpgradePreparationView;

interface ReviewProps {
  prep: PackagePreparation;
  source: string;
  fingerprint?: string | null;
  useDefaults?: boolean;
  local?: boolean;
  busy: boolean;
  error: string | null;
  onConfirm: (keys: ReadonlySet<string>, reauthPassword: string) => void;
  onCancel: () => void;
}

export function SignatureStatusBadge({ status, keyId }: { status: string; keyId?: string | null }) {
  if (status === "signed" || status === "trusted" || status === "minisign") {
    return (
      <span className="rounded-full border border-emerald-400/30 bg-emerald-400/15 px-2.5 py-0.5 text-micro font-medium text-emerald-300">
        已签名{keyId ? ` · ${keyId}` : ""}
      </span>
    );
  }
  if (status === "repository") {
    return (
      <span className="rounded-full border border-emerald-400/30 bg-emerald-400/15 px-2.5 py-0.5 text-micro font-medium text-emerald-300">
        可信仓库 (SHA-256)
      </span>
    );
  }
  if (status === "local") {
    return (
      <span className="rounded-full border border-sky-400/30 bg-sky-400/15 px-2.5 py-0.5 text-micro font-medium text-sky-200">
        本地上传
      </span>
    );
  }
  if (status === "development") {
    return (
      <span className="rounded-full border border-amber-400/30 bg-amber-400/15 px-2.5 py-0.5 text-micro font-medium text-amber-200">
        开发包
      </span>
    );
  }
  return (
    <span className="rounded-full border border-white/15 bg-white/[0.06] px-2.5 py-0.5 text-micro text-[var(--text-muted)]">
      {status}
    </span>
  );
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

function PackageDetails({ prep, source, fingerprint, useDefaults }: ReviewProps) {
  const upgrade = "state_policy" in prep ? prep : null;
  const key = fingerprint ?? ("fingerprint" in prep && prep.fingerprint);
  return (
    <div className="space-y-3 break-all text-caption">
      <div className="space-y-1.5 rounded-xl border border-white/10 bg-white/[0.03] p-3.5">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <span className="font-semibold">{prep.plugin_id} · v{prep.version}</span>
          <SignatureStatusBadge status={prep.signature_status} keyId={prep.signing_key_id} />
        </div>
        <p>来源：{source}</p>
        <p className="font-mono text-[var(--text-muted)]">SHA-256: {prep.package_hash}</p>
        {key && <p className="font-mono text-[var(--text-muted)]">密钥指纹：{key}</p>}
        <p>{prep.impact.summary}</p>
        <p className="text-[var(--text-muted)]">预检有效至 {new Date(prep.expires_at).toLocaleString()}</p>
      </div>
      {upgrade && (
        <div className="space-y-1.5 rounded-xl border border-white/10 bg-white/[0.03] p-3.5">
          <div className="font-medium">状态与配置迁移预览</div>
          <p>状态结构版本：v{upgrade.state_diff.old_state_schema} → v{upgrade.state_diff.new_state_schema}</p>
          <p>配置结构版本：{upgrade.config_diff.old_schema_revision ?? "无"} → {upgrade.config_diff.new_schema_revision}</p>
          <p className={useDefaults ? "text-amber-200" : undefined}>
            {useDefaults ? "将使用新版默认配置覆盖原配置" : "保留已保存的配置"}
          </p>
          {upgrade.state_policy === "reset" ? (
            <p className="text-amber-200">
              将重置插件私有状态
              {upgrade.state_diff.reset_preview &&
                `，清空 KV ${upgrade.state_diff.reset_preview.kv_entries} 项 / Blob ${upgrade.state_diff.reset_preview.blob_entries} 项`}
            </p>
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
  const blocked = busy || missing.length > 0 || (prep.impact.requires_reauth && !reauthPassword);
  const action = upgrade ? (props.local ? "升级" : "更新") : "安装";

  return (
    <form className="space-y-4" onSubmit={(e) => {
      e.preventDefault();
      if (!blocked) onConfirm(keys, reauthPassword);
    }}>
      <PackageDetails {...props} />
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
          <p>{prep.impact.requires_drain ? "升级后重新启用插件，仅恢复先前已启用的任务。" : "升级后插件保持停用。"}</p>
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
          {props.local ? "返回" : "取消"}
        </button>
        <button type="submit" disabled={blocked} className="btn-accent rounded-full px-4 py-2 text-sub font-semibold disabled:opacity-50">
          {busy ? "执行中…" : "确认" + action}
        </button>
      </div>
    </form>
  );
}
