"use client";

import { useState } from "react";

import { useToast } from "@/components/feedback";
import { Modal } from "@/components/modal";
import { captureUpgradeTasks, enableSnapshotAndTasks, PluginTaskEnableError } from "@/lib/api/plugin-workflows";
import {
  ensureOperationSucceeded,
  executePluginInstall,
  executePluginUpgrade,
  getPluginConfig,
  getPluginDetail,
  getProcessPluginStatus,
  type InstallationPreparationView,
  notifyPluginsChanged,
  type PluginConfigView,
  type PluginDetailView,
  extractHttpErrorCode,
  type PluginSummaryView,
  type PrepareUpgradeRequest,
  preparePluginInstall,
  preparePluginUpgrade,
  reauthPluginAdmin,
  type StagedUploadView,
  stagePluginUpload,
  type UpgradePreparationView,
  waitOperationTerminal,
} from "@/lib/api/plugins";
import { evictPluginFederationCache, resetPluginRuntime } from "@/lib/plugins/federation-loader";
import { queueUpgradeReloadNotice, type UpgradeReloadReason } from "@/lib/plugins/reload-notice";

import { PluginGrantReview, type PackagePreparation } from "./PluginGrantReview";
import { selectedGrants } from "./plugin-grants";

export function canResetUpgrade(err: unknown) {
  const code = extractHttpErrorCode(err);
  return code === "plugin.state_schema_mismatch" || code === "plugin.state_schema_incompatible" ||
    code === "plugin.config_invalid";
}

export function assertPackageTarget(
  prep: PackagePreparation,
  target: { hash: string; pluginId?: string; version?: string; revision: number; policy?: "preserve" | "reset" },
) {
  if (!prep?.preparation_id || !prep.consent_token || !prep.plugin_id || !prep.version ||
      !prep.package_hash || prep.package_hash !== target.hash ||
      (target.pluginId !== undefined && prep.plugin_id !== target.pluginId) ||
      (target.version !== undefined && prep.version !== target.version) ||
      prep.base_revision !== target.revision ||
      (target.policy ? !("state_policy" in prep) || prep.state_policy !== target.policy ||
        !prep.target_config_digest || (target.policy === "reset" && !prep.impact.requires_reauth)
        : "state_policy" in prep) ||
      !(Date.parse(prep.expires_at) > Date.now())) {
    throw new Error("预检已失效或目标包已变更，请刷新后重新预检");
  }
}

function assertUpgradeSnapshot(pluginId: string, detail: PluginDetailView, cfg: PluginConfigView): void {
  const isRecord = (value: unknown) => value !== null && typeof value === "object" && !Array.isArray(value);
  if (detail?.id !== pluginId || cfg?.plugin_id !== pluginId ||
      !Number.isSafeInteger(detail.revision) || detail.revision <= 0 || cfg.revision !== detail.revision ||
      !Number.isSafeInteger(detail.config_revision) || detail.config_revision < 0 ||
      cfg.config_revision !== detail.config_revision || !isRecord(cfg.values)) {
    throw new Error("插件配置不完整或版本已变更，请刷新后重新预检");
  }
}

export async function prepareUpgradeWithSavedConfig(
  pluginId: string,
  source: { upload_id?: string; repo_id?: string; version?: string },
  statePolicy: "preserve" | "reset",
  useDefaultCfg: boolean,
): Promise<{ prep: UpgradePreparationView; baseRevision: number }> {
  const [detail, cfg] = await Promise.all([
    getPluginDetail(pluginId),
    useDefaultCfg ? null : getPluginConfig(pluginId),
  ]).catch((err: unknown) => {
    // Only a rejected upgrade preflight can authorize showing reset actions.
    if (canResetUpgrade(err)) throw new Error("读取当前插件配置失败，请刷新后重新预检");
    throw err;
  });
  if (detail?.id !== pluginId || !Number.isSafeInteger(detail.revision) || detail.revision <= 0) {
    throw new Error("无法确认插件版本，请刷新后重新预检");
  }
  let targetConfig: PrepareUpgradeRequest["target_config"] = {
    schema_revision: "", values: {}, use_schema_defaults: true,
  };
  if (!useDefaultCfg) {
    if (!cfg) throw new Error("无法读取已保存的配置，请刷新后重新预检");
    assertUpgradeSnapshot(pluginId, detail, cfg);
    targetConfig = { schema_revision: "", values: cfg.values };
  }
  const op = await preparePluginUpgrade(
    pluginId,
    {
      ...source,
      state_policy: statePolicy,
      target_config: targetConfig,
    },
    detail.revision,
  );
  const term = ensureOperationSucceeded(await waitOperationTerminal(op, 60_000));
  return { prep: term.result as UpgradePreparationView, baseRevision: detail.revision };
}

export async function runPreparedInstallOrUpgrade(args: {
  installPrep: InstallationPreparationView | null;
  upgradePrep: UpgradePreparationView | null;
  upgradeBaseRev: number | null;
  selectedGrantKeys: ReadonlySet<string>;
  reauthPassword: string;
  autoEnable: boolean;
}): Promise<{ pluginId: string; upgraded: boolean; enableWarning: string | null; reloading: boolean }> {
  const { installPrep, upgradePrep, upgradeBaseRev } = args;
  const prep = installPrep ?? upgradePrep;
  if (!prep || (installPrep && upgradePrep) || (upgradePrep && upgradeBaseRev === null)) {
    throw new Error("缺少有效的安装或升级预检凭据");
  }
  const pluginId = prep.plugin_id;
  const target = { hash: prep.package_hash, revision: upgradeBaseRev ?? 0,
    policy: upgradePrep?.state_policy as "preserve" | "reset" | undefined };
  assertPackageTarget(prep, target);
  const request = {
    preparation_id: prep.preparation_id,
    consent_token: prep.consent_token,
    grants: selectedGrants(prep.grant_diff, args.selectedGrantKeys),
  };
  let receipt: unknown;
  let upgradeTasks: Awaited<ReturnType<typeof captureUpgradeTasks>> | undefined;
  if (upgradePrep && upgradeBaseRev !== null) {
    const reauth = prep.impact.requires_reauth
      ? await reauthPluginAdmin(args.reauthPassword, "plugin:upgrade") : null;
    if (prep.impact.requires_drain) upgradeTasks = await captureUpgradeTasks(pluginId, upgradeBaseRev);
    assertPackageTarget(prep, target);
    const op = await executePluginUpgrade(pluginId, {
      ...request,
      state_policy: target.policy!,
      target_config_digest: upgradePrep.target_config_digest,
      reauth_token: reauth?.reauth_token,
      expected_tasks: upgradeTasks?.expected,
    }, upgradeBaseRev);
    receipt = ensureOperationSucceeded(await waitOperationTerminal(op, 60_000)).result;
    evictPluginFederationCache(pluginId);
  } else {
    const op = await executePluginInstall(request);
    receipt = ensureOperationSucceeded(await waitOperationTerminal(op, 60_000)).result;
  }

  let enableWarning: string | null = null;
  let pendingTaskIds: string[] = [];
  let reloadReason: UpgradeReloadReason | undefined;
  if (upgradePrep ? upgradePrep.impact.requires_drain : args.autoEnable) {
    try {
      const fresh = await getPluginDetail(pluginId);
      const result = receipt as { plugin_id: string; package_hash: string; version: string;
        revision?: number; generation?: number; lifecycle?: string } | null;
      if (fresh.id !== pluginId || fresh.package_hash !== prep.package_hash || fresh.version !== prep.version ||
          result?.plugin_id !== pluginId || result.package_hash !== fresh.package_hash || result.version !== fresh.version ||
          (upgradePrep
            ? result.revision !== fresh.revision || result.generation !== fresh.generation
            : result.lifecycle !== "installed-disabled" || fresh.lifecycle !== result.lifecycle || fresh.revision !== 1)) {
        throw new Error("插件版本已变更，请刷新后核对");
      }
      if (!fresh.enabled) {
        if (prep.runtime === "process") {
          let trustOk = false;
          let trustFetchFailed = false;
          try {
            const procStatus = await getProcessPluginStatus(pluginId);
            const trust = procStatus.trust;
            const preview = prep.process_preview;
            trustOk = Boolean(
              trust &&
              trust.trusted === true &&
              trust.package_sha256 === prep.package_hash &&
              (!preview || (
                trust.platform === preview.platform &&
                trust.binary_sha256 === preview.binary_sha256
              )),
            );
          } catch {
            trustFetchFailed = true;
          }
          if (trustFetchFailed) {
            enableWarning = "无法核验进程执行信任状态，请刷新后在详情页核对并启动。";
            reloadReason = "trust-unavailable";
          } else if (!trustOk) {
            enableWarning = "新版本进程插件尚未获得进程执行信任，请在详情页单独授予信任后再启动。";
            reloadReason = "trust-required";
          } else {
            await enableSnapshotAndTasks(fresh, upgradeTasks?.enabled);
          }
        } else {
          await enableSnapshotAndTasks(fresh, upgradeTasks?.enabled);
        }
      }
    } catch (enableErr) {
      if (enableErr instanceof PluginTaskEnableError) {
        enableWarning = enableErr.message;
        pendingTaskIds = enableErr.pendingTaskIds;
      } else {
        enableWarning = "插件启动失败：" + (enableErr as Error).message;
      }
    }
  }
  const reloading = Boolean(upgradePrep && resetPluginRuntime(pluginId, undefined, () => {
    queueUpgradeReloadNotice(pluginId, prep.version, enableWarning !== null, pendingTaskIds, reloadReason);
  }));
  if (!reloading) notifyPluginsChanged();
  return { pluginId, upgraded: Boolean(upgradePrep), enableWarning, reloading };
}

export function PreparedPluginReview({
  prep, source, useDefaults, local, busy, setBusy, onCancel, onInvalid, onCompleted,
}: {
  prep: PackagePreparation;
  source: string;
  useDefaults: boolean;
  local?: boolean;
  busy: boolean;
  setBusy: (v: boolean) => void;
  onCancel: () => void;
  onInvalid: (message: string) => void;
  onCompleted: () => Promise<void> | void;
}) {
  const toast = useToast();
  const [error, setError] = useState<string | null>(null);
  async function confirm(keys: ReadonlySet<string>, reauthPassword: string) {
    setBusy(true);
    setError(null);
    let reloading = false;
    try {
      const result = await runPreparedInstallOrUpgrade({
        installPrep: "state_policy" in prep ? null : prep,
        upgradePrep: "state_policy" in prep ? prep : null,
        upgradeBaseRev: "state_policy" in prep ? prep.base_revision : null,
        selectedGrantKeys: keys, reauthPassword, autoEnable: false,
      });
      reloading = result.reloading;
      if (reloading) return;
      const status = (result.upgraded ? "已升级 " : "已安装 ") + result.pluginId + " v" + prep.version;
      if (result.enableWarning) toast.info(status + "。" + result.enableWarning);
      else if (result.upgraded) toast.success(status);
      else toast.success(status + "，请配置后启动");
    } catch (err) {
      const code = extractHttpErrorCode(err);
      if (code === "auth.invalid" || code === "auth.invalid_credentials") setError((err as Error).message);
      else onInvalid((err as Error).message + "。请刷新后重新预检");
      return;
    } finally {
      if (!reloading) setBusy(false);
    }
    // Installation is durable. A failed refresh must not offer the same consent again.
    try {
      await onCompleted();
    } catch {
      toast.info("插件操作已完成，状态未刷新，请手动刷新");
    }
  }
  return (
    <PluginGrantReview prep={prep} source={source} local={local}
      useDefaults={useDefaults} busy={busy} error={error} onConfirm={confirm} onCancel={onCancel} />
  );
}

interface UploadProps {
  open: boolean;
  onClose: () => void;
  installedPlugins: PluginSummaryView[];
  initialUpgradePlugin?: PluginSummaryView | null;
  onCompleted: () => Promise<void> | void;
}

export function PluginUploadModal(props: UploadProps) {
  return props.open ? <UploadForm key={props.initialUpgradePlugin?.id} {...props} /> : null;
}

function UploadForm({ open, onClose, installedPlugins, initialUpgradePlugin, onCompleted }: UploadProps) {
  const upgradablePlugins = installedPlugins.filter((p) => p.source !== "builtin");
  const [mode, setMode] = useState<"install" | "upgrade">(initialUpgradePlugin ? "upgrade" : "install");
  const [targetPluginId, setTargetPluginId] = useState(initialUpgradePlugin?.id ?? upgradablePlugins[0]?.id ?? "");
  const [packageFile, setPackageFile] = useState<File | null>(null);
  const [expectedSha256, setExpectedSha256] = useState("");
  const [uploadPassword, setUploadPassword] = useState("");
  const [statePolicy, setStatePolicy] = useState<"preserve" | "reset">("preserve");
  const [resetConfigDefaults, setResetConfigDefaults] = useState(false);
  const [staged, setStaged] = useState<StagedUploadView | null>(null);
  const [prep, setPrep] = useState<PackagePreparation | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [canRetry, setCanRetry] = useState(false);

  function clearStagedPreparation() {
    setStaged(null);
    setPrep(null);
    setResetConfigDefaults(false);
    setCanRetry(false);
  }

  function goBack(message: string | null) {
    clearStagedPreparation();
    setPackageFile(null);
    setStatePolicy("preserve");
    setError(message);
  }

  async function runPrepareUpgrade(up: StagedUploadView, pluginId: string, policy: "preserve" | "reset", defaults: boolean) {
    setBusy(true);
    setError(null);
    setPrep(null);
    setMode("upgrade");
    setTargetPluginId(pluginId);
    setStatePolicy(policy);
    setResetConfigDefaults(defaults);
    try {
      const result = await prepareUpgradeWithSavedConfig(pluginId, { upload_id: up.upload_id }, policy, defaults);
      assertPackageTarget(result.prep, { hash: up.hash, pluginId, revision: result.baseRevision, policy });
      setPrep(result.prep);
    } catch (err) {
      setCanRetry(canResetUpgrade(err));
      setError((err as Error).message || "升级预检失败");
    } finally {
      setBusy(false);
    }
  }

  async function handleStageAndPrepare(e: React.FormEvent) {
    e.preventDefault();
    if (busy) return;
    if (!packageFile) return setError("请选择 .cmplugin 插件包文件");
    if (mode === "upgrade" && !targetPluginId) return setError("请选择要升级的目标插件");
    setBusy(true);
    setError(null);
    clearStagedPreparation();
    try {
      const reauth = await reauthPluginAdmin(uploadPassword, "plugin:upload");
      const up = await stagePluginUpload(packageFile, {
        reauthToken: reauth.reauth_token,
        expectedSha256: expectedSha256.trim() || undefined,
      });
      setUploadPassword("");
      setStaged(up);
      if (mode === "install") {
        const op = await preparePluginInstall({ upload_id: up.upload_id });
        const result = ensureOperationSucceeded(await waitOperationTerminal(op, 60_000)).result as InstallationPreparationView;
        assertPackageTarget(result, { hash: up.hash, revision: 0 });
        setPrep(result);
      } else {
        await runPrepareUpgrade(up, targetPluginId, statePolicy, false);
      }
    } catch (err) {
      setError((err as Error).message || "上传或预检失败");
    } finally {
      setBusy(false);
    }
  }

  const alreadyInstalled = mode === "install" && installedPlugins.some((p) => p.id === prep?.plugin_id);
  const upgradeRetryActions =
    canRetry && staged && mode === "upgrade" ? (
      <div className="flex flex-wrap gap-2">
        <button type="button" disabled={busy} onClick={() => void runPrepareUpgrade(staged, targetPluginId, "reset", resetConfigDefaults)} className="btn-glass px-3 py-1 text-micro font-medium text-[var(--text)]">
          改为重置状态重试
        </button>
        <button type="button" disabled={busy} onClick={() => void runPrepareUpgrade(staged, targetPluginId, statePolicy, true)} className="btn-glass px-3 py-1 text-micro font-medium text-[var(--text)]">
          使用新版默认配置重试
        </button>
      </div>
    ) : null;

  return (
    <Modal open={open} onClose={busy ? () => {} : onClose} label="本地上传安装或升级插件" width="lg">
      {!prep || !staged ? (
        <form onSubmit={(e) => void handleStageAndPrepare(e)} className="p-6">
          <fieldset className="min-w-0 space-y-4" disabled={busy}>
            <div className="flex items-center justify-between gap-2">
              <h2 className="text-title font-bold text-[var(--text)]">
                {mode === "upgrade" ? "本地上传升级 (.cmplugin)" : "本地上传安装 (.cmplugin)"}
              </h2>
              {upgradablePlugins.length > 0 && (
                <div className="segmented-glass inline-flex rounded-full p-0.5 text-caption">
                  {(["install", "upgrade"] as const).map((m) => (
                    <button
                      key={m}
                      type="button"
                      onClick={() => {
                        if (m !== mode) {
                          setMode(m);
                          setStatePolicy("preserve");
                          clearStagedPreparation();
                        }
                        setError(null);
                      }}
                      aria-pressed={mode === m}
                      className="segmented-glass__item rounded-full px-3 py-1 font-medium"
                    >
                      {m === "install" ? "新装" : "升级"}
                    </button>
                  ))}
                </div>
              )}
            </div>

            {error && (
              <div role="alert" className="space-y-2 rounded-xl border border-[var(--danger)]/30 bg-[var(--danger)]/10 px-3.5 py-2.5 text-caption text-[var(--danger)]">
                <p>{error}</p>
                {upgradeRetryActions}
              </div>
            )}

            {mode === "upgrade" && (
              <div>
                <label className="mb-1 block text-caption font-medium text-[var(--text-muted)]">目标插件</label>
                <select
                  value={targetPluginId}
                  onChange={(e) => {
                    setTargetPluginId(e.target.value);
                    setStatePolicy("preserve");
                    clearStagedPreparation();
                    setError(null);
                  }}
                  className="input-glass w-full rounded-lg px-3 py-2 text-ui"
                >
                  {upgradablePlugins.map((p) => (
                    <option key={p.id} value={p.id}>{p.name} ({p.id} · v{p.version})</option>
                  ))}
                </select>
                <div className="mt-2 flex flex-wrap gap-4 text-caption text-[var(--text-muted)]">
                  <label className="flex items-center gap-1.5">
                    <input type="radio" name="upload-state-policy" checked={statePolicy === "preserve"} onChange={() => setStatePolicy("preserve")} />
                    保留插件私有状态
                  </label>
                  <label className="flex items-center gap-1.5">
                    <input type="radio" name="upload-state-policy" checked={statePolicy === "reset"} onChange={() => setStatePolicy("reset")} />
                    重置私有状态 (需二次密码验证)
                  </label>
                </div>
              </div>
            )}

            <div className="space-y-3">
              <div>
                <label className="mb-1 block text-caption font-medium text-[var(--text-muted)]">插件归档文件 (.cmplugin) *</label>
                <input
                  type="file"
                  accept=".cmplugin"
                  required
                  onChange={(e) => {
                    setPackageFile(e.target.files?.[0] ?? null);
                    clearStagedPreparation();
                    setError(null);
                  }}
                  className="input-glass w-full rounded-lg px-3 py-2 text-caption file:mr-3 file:rounded-full file:border-0 file:bg-white/10 file:px-3 file:py-1 file:text-caption file:text-[var(--text)]"
                />
              </div>
              <div>
                <label className="mb-1 block text-caption font-medium text-[var(--text-muted)]">预期 SHA-256（可选，64 位十六进制）</label>
                <input type="text" value={expectedSha256} onChange={(e) => { setExpectedSha256(e.target.value); clearStagedPreparation(); }} placeholder="留空则跳过额外摘要比对" className="input-glass w-full rounded-lg px-3 py-2 font-mono text-caption" />
              </div>
              <div>
                <label htmlFor="plugin-upload-reauth" className="mb-1 block text-caption font-medium text-[var(--text-muted)]">管理员密码二次验证 *</label>
                <input id="plugin-upload-reauth" type="password" required value={uploadPassword} onChange={(e) => setUploadPassword(e.target.value)} placeholder="上传并暂存插件包需要管理员密码" className="input-glass w-full rounded-lg px-3 py-2 text-ui" />
              </div>
            </div>

            <div className="flex justify-end gap-2 pt-2">
              <button type="button" disabled={busy} onClick={onClose} className="btn-glass px-4 py-2 text-sub">取消</button>
              <button type="submit" disabled={busy || !packageFile || !uploadPassword} className="btn-accent rounded-full px-4 py-2 text-sub font-semibold disabled:opacity-50">
                {busy ? "上传并校验中…" : "上传并预检"}
              </button>
            </div>
          </fieldset>
        </form>
      ) : (
        <div className="space-y-4 p-6">
          <h2 className="text-title font-bold text-[var(--text)]">{mode === "upgrade" ? "确认升级插件" : "确认安装插件"}</h2>
          {alreadyInstalled ? (
            <div className="space-y-3 text-caption">
              <p>来源：本地上传 · {packageFile?.name}</p>
              <p className="break-all font-mono">SHA-256: {staged.hash}</p>
              <p>插件 {prep.plugin_id} 已存在，请切换为升级流程继续。</p>
              <div className="flex justify-end gap-2">
                <button type="button" disabled={busy} onClick={() => goBack(null)} className="btn-glass px-4 py-2">返回</button>
                <button type="button" disabled={busy} className="btn-accent rounded-full px-4 py-2 font-semibold"
                  onClick={() => void runPrepareUpgrade(staged, prep.plugin_id, "preserve", false)}>
                  转为升级预览
                </button>
              </div>
            </div>
          ) : (
            <PreparedPluginReview prep={prep} source={"本地上传 · " + packageFile?.name} local
              useDefaults={resetConfigDefaults} busy={busy} setBusy={setBusy}
              onCancel={() => goBack(null)} onInvalid={goBack} onCompleted={() => {
                clearStagedPreparation();
                onClose();
                return onCompleted();
              }} />
          )}
        </div>
      )}
    </Modal>
  );
}
