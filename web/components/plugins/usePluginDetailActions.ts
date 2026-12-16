import type React from "react";
import { useNavigate } from "react-router-dom";

import { useConfirm, useToast } from "@/components/feedback";
import {
  disablePlugin,
  enablePluginAndTasks,
  ensureOperationSucceeded,
  extractHttpErrorCode,
  grantPermissions,
  grantPluginUiTrust,
  isPluginConfigEditable,
  listPluginTaskReceipts,
  newIdempotencyKey,
  notifyPluginsChanged,
  type PluginDetailView as PluginDetailData,
  type PluginGrantSpec,
  type PluginPermissionsView,
  type PluginTaskView,
  preparePermissions,
  preparePluginUiTrust,
  reauthPluginAdmin,
  requeuePluginEvent,
  revokePermissions,
  revokePluginUiTrust,
  runPluginTask,
  type TaskReceiptView,
  type UiDescriptorView,
  type UiTrustPreparationView,
  uninstallPlugin,
  updatePluginTask,
  waitOperationTerminal,
} from "@/lib/api/plugins";
import { resetPluginRuntime } from "@/lib/plugins/federation-loader";

export interface DetailActionsArgs {
  pluginId: string;
  detail: PluginDetailData | null;
  uiDesc: UiDescriptorView | null;
  perms: PluginPermissionsView | null;
  trustPrep: UiTrustPreparationView | null;
  reauthPassword: string;
  setBusyAction: (v: string | null) => void;
  setTrustPrep: (v: UiTrustPreparationView | null) => void;
  setReauthPassword: (v: string) => void;
  setTrustBusy: (v: boolean) => void;
  setReceiptsByTask: React.Dispatch<React.SetStateAction<Record<string, TaskReceiptView[]>>>;
  loadAll: () => Promise<void>;
}

function usePluginTrustAndLifecycleActions(args: DetailActionsArgs) {
  const { pluginId, detail, uiDesc, trustPrep, reauthPassword, loadAll } = args;
  const navigate = useNavigate();
  const toast = useToast();
  const confirm = useConfirm();

  async function runLifecycle(action: "enable" | "disable" | "uninstall") {
    if (!detail) return;
    let removePrivateData = false;
    if (action === "disable") {
      const ok = await confirm({
        title: `停用插件「${detail.name}」？`,
        description: "停用后将暂停定时任务与页面功能，配置与数据会保留。",
        confirmLabel: "停用",
      });
      if (!ok) return;
    }
    if (action === "uninstall") {
      const res = await confirm({
        title: `卸载插件「${detail.name}」？`,
        description: "卸载后将移除插件版本与授权。",
        confirmLabel: "卸载",
        tone: "danger",
        checkbox: {
          label: "同时删除插件私有数据",
          description: "一并清除该插件保存的配置、密钥和状态数据",
        },
      });
      if (!res.ok) return;
      removePrivateData = res.checked;
    }
    let uninstalled = false;
    args.setBusyAction(action);
    try {
      if (action === "enable") {
        await enablePluginAndTasks(pluginId, detail.revision);
        toast.success(`已启动 ${detail.name}`);
      } else {
        const op =
          action === "disable"
            ? await disablePlugin(pluginId, detail.revision, "admin-ui")
            : await uninstallPlugin(pluginId, removePrivateData, detail.revision);
        ensureOperationSucceeded(await waitOperationTerminal(op, 30_000));
        toast.success(action === "disable" ? `已停用 ${detail.name}` : `已卸载 ${detail.name}`);
      }
      if (action === "uninstall") {
        uninstalled = true;
        if (resetPluginRuntime(pluginId, "/settings/plugins")) return;
        notifyPluginsChanged();
        navigate("/settings/plugins", { replace: true });
        return;
      }
    } catch (err) {
      toast.error((err as Error).message || "生命周期操作失败");
    } finally {
      if (!uninstalled) {
        notifyPluginsChanged();
        await loadAll();
      }
      args.setBusyAction(null);
    }
  }

  async function handlePrepareTrust() {
    if (!detail) return;
    args.setBusyAction("prepare-trust");
    try {
      const prep = await preparePluginUiTrust(pluginId, detail.package_hash);
      if (prep.plugin_id !== pluginId || prep.package_hash !== detail.package_hash ||
          prep.package_sha256 !== detail.package_hash || !(Date.parse(prep.expires_at) > Date.now())) {
        throw new Error("插件包已变更或预检已过期，请刷新后重新授权");
      }
      args.setTrustPrep(prep);
      args.setReauthPassword("");
    } catch (err) {
      toast.error((err as Error).message || "准备 UI 信任失败");
    } finally {
      args.setBusyAction(null);
    }
  }

  async function handleConfirmTrust(e: React.FormEvent) {
    e.preventDefault();
    if (!trustPrep || !reauthPassword) return;
    if (detail?.id !== pluginId || trustPrep.plugin_id !== pluginId || detail.package_hash !== trustPrep.package_hash ||
        !(Date.parse(trustPrep.expires_at) > Date.now())) {
      args.setTrustPrep(null);
      args.setReauthPassword("");
      toast.error("插件包已变更或预检已过期，请刷新后重新授权");
      return;
    }
    args.setTrustBusy(true);
    try {
      const reauth = await reauthPluginAdmin(reauthPassword, "plugin-ui-trust");
      await grantPluginUiTrust(
        pluginId,
        {
          preparation_id: trustPrep.preparation_id,
          package_hash: trustPrep.package_hash,
          consent_token: trustPrep.consent_token,
          reauth_token: reauth.reauth_token,
        },
        trustPrep.trust_revision,
      );
      args.setTrustPrep(null);
      args.setReauthPassword("");
      toast.success("已授予插件 UI 信任");
      await loadAll();
    } catch (err) {
      const code = extractHttpErrorCode(err);
      if (code !== "auth.invalid" && code !== "auth.invalid_credentials") args.setTrustPrep(null);
      args.setReauthPassword("");
      toast.error((err as Error).message || "授予 UI 信任失败");
    } finally {
      args.setTrustBusy(false);
    }
  }

  async function handleRevokeTrust() {
    if (!detail || !uiDesc) return;
    const ok = await confirm({
      title: `撤销「${detail.name}」的 UI 信任？`,
      description: "撤销后将立即阻止加载该插件的前端联邦脚本，插件后端与配置文件不受影响。",
      confirmLabel: "撤销信任",
      tone: "danger",
    });
    if (!ok) return;
    args.setBusyAction("revoke-trust");
    try {
      await revokePluginUiTrust(
        pluginId,
        { package_hash: detail.package_hash, reason: "admin-ui-revoke" },
        uiDesc.trust.revision,
      );
      toast.success("已撤销 UI 信任");
      if (resetPluginRuntime(pluginId)) return;
      await loadAll();
    } catch (err) {
      toast.error((err as Error).message || "撤销失败");
    } finally {
      args.setBusyAction(null);
    }
  }

  return {
    runLifecycle,
    handlePrepareTrust,
    handleConfirmTrust,
    handleRevokeTrust,
  };
}

function usePluginTaskActions(args: DetailActionsArgs) {
  const { pluginId, loadAll } = args;
  const toast = useToast();

  async function handleToggleTask(task: PluginTaskView) {
    args.setBusyAction(`task-toggle:${task.id}`);
    try {
      const op = await updatePluginTask(
        pluginId,
        task.id,
        {
          enabled: !task.enabled,
          schedule: { interval_secs: task.schedule.interval_secs },
          config: task.config ?? {},
        },
        task.definition_revision,
        newIdempotencyKey(),
      );
      ensureOperationSucceeded(await waitOperationTerminal(op));
      toast.success(`任务${task.enabled ? "停用" : "启用"}设置已保存：${task.id}`);
      await loadAll();
    } catch (err) {
      toast.error((err as Error).message || "更新任务状态失败");
    } finally {
      args.setBusyAction(null);
    }
  }

  async function handleRunTask(task: PluginTaskView) {
    if (!task.enabled) {
      toast.error("任务已停用，请先启用再运行");
      return;
    }
    args.setBusyAction(`task:${task.id}`);
    try {
      const op = await runPluginTask(pluginId, task.id, {}, task.definition_revision, newIdempotencyKey());
      if (!["failed", "rejected", "cancelled"].includes(op.state)) {
        toast.info(`已触发任务 ${task.id} (${op.state})`);
      }
      ensureOperationSucceeded(await waitOperationTerminal(op));
      const rc = await listPluginTaskReceipts(pluginId, task.id);
      args.setReceiptsByTask((prev) => ({ ...prev, [task.id]: rc.items }));
      await loadAll();
    } catch (err) {
      toast.error((err as Error).message || "触发任务失败");
    } finally {
      args.setBusyAction(null);
    }
  }

  return { handleToggleTask, handleRunTask };
}

function usePluginPermAndEventActions(args: DetailActionsArgs) {
  const { pluginId, detail, perms, loadAll } = args;
  const toast = useToast();
  const confirm = useConfirm();

  async function handleGrantMissingPerms() {
    if (!detail || !perms) return;
    if (!isPluginConfigEditable(detail)) {
      toast.error("请先停用插件并等待排空完成后再同步授予能力");
      return;
    }
    if (perms.plugin_id !== pluginId || perms.package_hash !== detail.package_hash || perms.revision !== detail.revision) {
      toast.error("授权信息已变更，请刷新后重新预检");
      return;
    }
    // A granted object already covers the capability for this action. Never
    // silently replace limited access with an additional Global grant.
    const existing = new Set(perms.effective_grants.filter((g) => g.status === "granted").map((g) => g.capability));
    const requested: PluginGrantSpec[] = perms.required_capabilities.filter((cap) => !existing.has(cap))
      .map((capability) => ({
        capability,
        scope: "Global",
        sensitive: capability === "command:downloader.delete-files" || capability.startsWith("hooks:") || capability.startsWith("http"),
      }));
    if (!requested.length) return toast.info("没有需要补充的权限");
    args.setBusyAction("grant-perms");
    try {
      const prep = await preparePermissions(pluginId, requested);
      if (prep.plugin_id !== pluginId || prep.package_hash !== detail.package_hash ||
          prep.base_revision !== detail.revision || !prep.consent_token || !(Date.parse(prep.expires_at) > Date.now()) ||
          prep.grant_diff.added.length !== requested.length || prep.grant_diff.kept.length ||
          prep.grant_diff.added.some((g, i) => g.scope !== "Global" || g.capability !== requested[i].capability ||
            g.sensitive !== requested[i].sensitive)) {
        throw new Error("授权预检不一致，请刷新后重新预检");
      }
      const ok = await confirm({
        title: "确认补充全局权限？",
        description: "以下权限将适用于所有对象 (Global)。已有授权范围不变。",
        bullets: prep.grant_diff.added.map((g) => g.capability + (g.sensitive ? "（敏感）" : "")),
        confirmLabel: "确认授予",
      });
      if (!ok) return;
      if (!(Date.parse(prep.expires_at) > Date.now())) throw new Error("授权已过期，请刷新后重新预检");
      const op = await grantPermissions(
        pluginId,
        { consent_token: prep.consent_token, grants: requested },
        detail.revision,
      );
      ensureOperationSucceeded(await waitOperationTerminal(op));
      toast.success("权限授予已更新");
      await loadAll();
    } catch (err) {
      toast.error((err as Error).message || "权限授予失败");
    } finally {
      args.setBusyAction(null);
    }
  }

  async function handleRevokeSingleGrant(grant: PluginGrantSpec) {
    if (!detail) return;
    const cleanGrant: PluginGrantSpec = {
      capability: grant.capability,
      scope: grant.scope,
      sensitive: grant.sensitive,
    };
    args.setBusyAction(`revoke:${cleanGrant.capability}`);
    try {
      const op = await revokePermissions(
        pluginId,
        { grants: [cleanGrant], reason: "admin-ui-revoke" },
        detail.revision,
      );
      ensureOperationSucceeded(await waitOperationTerminal(op));
      toast.success(`已撤销 ${cleanGrant.capability}`);
    } catch (err) {
      toast.error((err as Error).message || "撤销权限失败");
    } finally {
      notifyPluginsChanged();
      await loadAll();
      args.setBusyAction(null);
    }
  }

  async function handleRequeueEvent(eventId: string) {
    args.setBusyAction(`requeue:${eventId}`);
    try {
      await requeuePluginEvent(pluginId, eventId);
      toast.success("事件已重新入队");
      await loadAll();
    } catch (err) {
      toast.error((err as Error).message || "重新入队失败");
    } finally {
      args.setBusyAction(null);
    }
  }

  return { handleGrantMissingPerms, handleRevokeSingleGrant, handleRequeueEvent };
}

export function usePluginDetailActions(args: DetailActionsArgs) {
  return {
    ...usePluginTrustAndLifecycleActions(args),
    ...usePluginTaskActions(args),
    ...usePluginPermAndEventActions(args),
  };
}
