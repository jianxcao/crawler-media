"use client";

import type { PluginConfigController } from "@crawler-media/plugin-ui-sdk";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { useToast } from "@/components/feedback";
import { PluginSchemaForm } from "@/components/plugins/PluginSchemaForm";
import { PluginSurfaceHost, type PluginSurfaceHostDeps } from "@/components/plugins/PluginSurfaceHost";
import { shouldEvictFederationCache, usePluginConfigData } from "@/components/plugins/usePluginConfigData";
import {
  type PluginDetailView,
  savePluginConfigLive,
  type UiDescriptorView,
} from "@/lib/api/plugins";
import { isPluginConfigConflict, PluginConfigRestartError } from "@/lib/api/plugin-workflows";
import { evictPluginFederationCache } from "@/lib/plugins/federation-loader";
import { useOptionalSession } from "@/lib/session";
import { useTheme } from "@/lib/ui-prefs";

function isConfigMountableLifecycle(lifecycle: string): boolean {
  return (
    lifecycle === "enabled" ||
    lifecycle === "disabled" ||
    lifecycle === "installed-disabled"
  );
}

function isFederatedConfigAvailable(uiDesc: UiDescriptorView | null): boolean {
  const configSurface = uiDesc?.surfaces.find((s) => s.kind === "config");
  return Boolean(
    uiDesc &&
      isConfigMountableLifecycle(uiDesc.lifecycle) &&
      uiDesc.ui_mode === "federation-react" &&
      uiDesc.ui_trusted &&
      uiDesc.ui_assets_present !== false &&
      configSurface &&
      configSurface.mountable,
  );
}

function computeConfigEditable(
  pluginEditable: boolean | undefined,
  detailView: PluginDetailView | null,
  uiDesc: UiDescriptorView | null,
  configSurface: UiDescriptorView["surfaces"][number] | undefined,
): boolean {
  if (uiDesc && !isConfigMountableLifecycle(uiDesc.lifecycle)) {
    return false;
  }
  if (pluginEditable !== undefined) {
    return pluginEditable;
  }
  if (detailView) {
    return (
      isConfigMountableLifecycle(detailView.lifecycle) && !detailView.active_operation_id
    );
  }
  if (uiDesc) {
    return isConfigMountableLifecycle(uiDesc.lifecycle);
  }
  if (configSurface) {
    return configSurface.editable || configSurface.mountable;
  }
  return false;
}

interface PluginConfigHostProps {
  pluginId: string;
  reloadKey?: string | number;
  pluginEditable?: boolean;
  pluginRunning?: boolean;
  credentialBound?: boolean;
  onSaved?: () => void;
  onDetailSnapshot?: (detail: PluginDetailView) => void;
  surfaceDeps?: PluginSurfaceHostDeps;
}

export function PluginConfigHost(props: PluginConfigHostProps) {
  const session = useOptionalSession();
  const editorKey = JSON.stringify([
    props.pluginId, session?.session.id, session?.session.role, session?.loginEpoch,
  ]);
  return <PluginConfigEditor key={editorKey} {...props} />;
}

function PluginConfigEditor({
  pluginId,
  reloadKey,
  pluginEditable,
  pluginRunning,
  credentialBound,
  onSaved,
  onDetailSnapshot,
  surfaceDeps,
}: PluginConfigHostProps) {
  const toast = useToast();
  const theme = useTheme();
  const data = usePluginConfigData(
    pluginId,
    reloadKey,
    surfaceDeps?.fetchDescriptor,
    pluginEditable !== undefined && credentialBound !== undefined,
    onDetailSnapshot,
  );
  const {
    schemaView,
    configView,
    draftBase,
    draftSchema,
    draftDetail,
    draftBaseRef,
    draftSchemaRef,
    draftPackageRef,
    draftGenerationRef,
    applyConfigSnapshot,
    advanceRolledBackBaseline,
    retryLoad,
    detailView,
    uiDesc,
    draftValues,
    setDraftValues,
  } = data;

  const configSurface = uiDesc?.surfaces.find((s) => s.kind === "config");
  const editable = computeConfigEditable(pluginEditable, detailView, uiDesc, configSurface);
  const canUseFederatedConfig = isFederatedConfigAvailable(uiDesc);
  const usingFederatedConfig = canUseFederatedConfig && !data.useSchemaFallback;
  const federatedConfigKey =
    usingFederatedConfig &&
    editable &&
    configSurface &&
    data.acceptedPackageHash !== null &&
    data.acceptedGeneration !== null &&
    data.acceptedSubjectUserId !== null
      ? JSON.stringify([
          data.acceptedPackageHash,
          data.acceptedGeneration,
          data.acceptedSubjectUserId,
          configSurface.id,
        ])
      : null;
  const activeFederatedConfigKey = useRef(federatedConfigKey);
  activeFederatedConfigKey.current = federatedConfigKey;

  const prevFederatedRef = useRef<{ pluginId: string; active: boolean }>({
    pluginId,
    active: false,
  });
  useEffect(() => {
    if (
      prevFederatedRef.current.pluginId === pluginId &&
      prevFederatedRef.current.active &&
      !canUseFederatedConfig &&
      shouldEvictFederationCache(uiDesc)
    ) {
      evictPluginFederationCache(pluginId);
    }
    prevFederatedRef.current = { pluginId, active: canUseFederatedConfig };
  }, [pluginId, canUseFederatedConfig, uiDesc]);

  const isRunning = Boolean(
    draftDetail !== null
      ? draftDetail.enabled
      : (pluginRunning ?? (uiDesc?.lifecycle === "enabled")),
  );
  const savingRef = useRef(false);
  const [saving, setSaving] = useState(false);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => { mountedRef.current = false; };
  }, []);

  const saveFullConfig = useCallback(
    async (
      values: Record<string, unknown>,
      opts?: { attachAttribution?: boolean; toastOnRestartError?: boolean },
    ) => {
      const base = draftBaseRef.current;
      const baseSchema = draftSchemaRef.current;
      if (
        !base ||
        !baseSchema ||
        savingRef.current ||
        !mountedRef.current ||
        data.schemaMismatch ||
        base.plugin_id !== baseSchema.plugin_id ||
        !base.schema_revision ||
        base.schema_revision !== baseSchema.schema_revision
      ) {
        return;
      }
      savingRef.current = true;
      setSaving(true);
      let refresh = isRunning;
      try {
        const attribution =
          opts?.attachAttribution &&
          usingFederatedConfig &&
          draftPackageRef.current !== null &&
          draftGenerationRef.current !== null
            ? {
                packageHash: draftPackageRef.current,
                generation: draftGenerationRef.current,
              }
            : undefined;
        const updated = await savePluginConfigLive(
          pluginId,
          {
            schema_revision: base.schema_revision,
            values,
          },
          {
            expectedRevision: base.revision,
            isRunning,
            expectedTasks: base.tasks,
            attribution,
            onRolledBack: (next) => {
              if (mountedRef.current) advanceRolledBackBaseline(base, next);
            },
          },
        );
        if (mountedRef.current && draftBaseRef.current === base) {
          applyConfigSnapshot(updated);
          toast.success(isRunning ? "配置已保存并自动生效" : "插件配置已保存");
        }
        refresh = true;
      } catch (err) {
        const restartSaved =
          err instanceof PluginConfigRestartError && Boolean(err.savedConfig);
        // Reloading a newer config after a conflict would discard the user's draft.
        if (isPluginConfigConflict(err)) {
          refresh = false;
          if (mountedRef.current && draftBaseRef.current === base && !restartSaved) {
            void retryLoad(false);
          }
        }
        if (mountedRef.current && draftBaseRef.current === base && restartSaved) {
          applyConfigSnapshot((err as PluginConfigRestartError).savedConfig!);
        }
        if (mountedRef.current && opts?.toastOnRestartError && err instanceof Error &&
            (err instanceof PluginConfigRestartError || isPluginConfigConflict(err))) {
          toast.error(err.message);
        }
        throw err;
      } finally {
        savingRef.current = false;
        if (mountedRef.current) {
          setSaving(false);
          if (refresh) onSaved?.();
        }
      }
    },
    [
      draftBaseRef,
      draftSchemaRef,
      draftPackageRef,
      draftGenerationRef,
      isRunning,
      pluginId,
      usingFederatedConfig,
      data.schemaMismatch,
      applyConfigSnapshot,
      advanceRolledBackBaseline,
      retryLoad,
      toast,
      onSaved,
    ],
  );

  const { markDirty } = data;
  const configController = useMemo<PluginConfigController | undefined>(() => {
    if (!draftBase || !draftSchema) return undefined;
    const canUseDraft = () =>
      mountedRef.current &&
      draftBaseRef.current === draftBase &&
      federatedConfigKey !== null &&
      activeFederatedConfigKey.current === federatedConfigKey;
    return {
      values: draftValues,
      schemaRevision: draftBase.schema_revision,
      revision: String(draftBase.revision),
      editable: editable && !saving && !data.schemaMismatch,
      onDraftChange: (next) => {
        if (!canUseDraft()) return;
        markDirty();
        setDraftValues(next);
      },
      save: async (next) => {
        if (!canUseDraft()) return;
        await saveFullConfig(next, { attachAttribution: true, toastOnRestartError: true });
      },
    };
  }, [
    draftBase,
    draftBaseRef,
    draftSchema,
    draftValues,
    editable,
    saving,
    data.schemaMismatch,
    markDirty,
    setDraftValues,
    saveFullConfig,
    federatedConfigKey,
  ]);

  if (data.loading || (!data.error && draftBase && draftBase.plugin_id !== pluginId)) {
    return (
      <div className="rounded-xl border border-white/10 bg-white/[0.03] p-5 text-sub text-[var(--text-muted)]">
        正在加载配置表单…
      </div>
    );
  }
  if (
    !schemaView ||
    !configView ||
    !draftBase ||
    !draftSchema ||
    !draftSchema.schema ||
    typeof draftSchema.schema !== "object"
  ) {
    return (
      <div className="rounded-xl border border-[var(--danger)]/30 bg-[var(--danger)]/10 p-4 text-sub text-[var(--danger)]">
        {data.error ?? "无法读取插件配置"}
      </div>
    );
  }

  return (
    <div className="space-y-5">
      {data.error && (
        <div role="status" className="flex flex-wrap items-center gap-3 text-caption text-amber-300">
          <span>{data.error}，已保留当前草稿</span>
          <button type="button" onClick={() => void data.retryLoad()}>重新读取</button>
        </div>
      )}
      {(!editable || isRunning) && (
        <div className="flex flex-wrap items-center justify-between gap-2 text-caption text-[var(--text-faint)]">
          {!editable ? (
            <span className="text-amber-300">当前状态只读</span>
          ) : (
            <span>插件运行中，保存配置后会自动重载生效</span>
          )}
        </div>
      )}

      {data.conflictNotice && (
        <div
          role="status"
          className="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-amber-400/30 bg-amber-400/10 px-3 py-2 text-caption text-amber-200"
        >
          <span>{data.conflictNotice}</span>
          <button
            type="button"
            onClick={data.discardAndReload}
            className="rounded-full border border-amber-300/40 px-3 py-1 font-medium text-amber-100 hover:bg-amber-300/10"
          >
            放弃草稿并重新加载
          </button>
        </div>
      )}

      {usingFederatedConfig && configSurface && configController ? (
        <>
          <PluginSurfaceHost
            key={federatedConfigKey ?? undefined}
            pluginId={pluginId}
            surfaceId={configSurface.id}
            expectedKind="config"
            expectedGeneration={data.acceptedGeneration}
            expectedPackageHash={data.acceptedPackageHash}
            reloadKey={reloadKey}
            config={configController}
            fallbackAction={{
              label: "切换为基础表单配置",
              onSelect: () => data.setUseSchemaFallback(true),
            }}
            deps={{
              theme: theme.id,
              notifyToast: (msg) =>
                msg.level === "error" ? toast.error(msg.message) : toast.info(msg.message),
              ...surfaceDeps,
            }}
          />
        </>
      ) : (
        <PluginSchemaForm
          schema={draftSchema.schema}
          values={draftBase.values}
          initialDraft={draftValues}
          editable={editable && !saving && !data.schemaMismatch}
          sites={data.sites}
          downloaders={data.downloaders}
          onSave={saveFullConfig}
          onDirtyChange={data.handleDirtyChange}
          onDraftChange={setDraftValues}
        />
      )}
    </div>
  );
}
