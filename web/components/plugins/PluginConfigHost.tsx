"use client";

import type { PluginConfigController } from "@crawler-media/plugin-ui-sdk";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { useToast } from "@/components/feedback";
import {
  PluginSchemaForm,
  type SchemaOptionItem,
} from "@/components/plugins/PluginSchemaForm";
import { PluginSurfaceHost, type PluginSurfaceHostDeps } from "@/components/plugins/PluginSurfaceHost";
import { listDownloaders } from "@/lib/api/downloaders";
import {
  fetchPluginUiDescriptor,
  getPluginConfig,
  getPluginConfigSchema,
  getPluginDetail,
  type PluginConfigSchemaView,
  type PluginConfigView,
  type PluginDetailView,
  savePluginConfigLive,
  type UiDescriptorView,
} from "@/lib/api/plugins";
import { isPluginConfigConflict, PluginConfigRestartError } from "@/lib/api/plugin-workflows";
import { listConfiguredSites } from "@/lib/api/sites";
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

function shouldEvictFederationCache(uiDesc: UiDescriptorView | null): boolean {
  return !(
    uiDesc &&
    uiDesc.ui_trusted &&
    uiDesc.ui_assets_present !== false &&
    uiDesc.entry_url &&
    uiDesc.surfaces.some((s) => s.mountable)
  );
}

function sameTaskSnapshots(
  a: PluginConfigView["tasks"] | undefined,
  b: PluginConfigView["tasks"] | undefined,
): boolean {
  const listA = Array.isArray(a) ? a : [];
  const listB = Array.isArray(b) ? b : [];
  if (listA.length !== listB.length) return false;
  const mapA = new Map(listA.map((t) => [t.task_id, t]));
  if (mapA.size !== listA.length) return false;
  return listB.every((t) => {
    const prev = mapA.get(t.task_id);
    return (
      prev?.binding_id === t.binding_id &&
      prev?.definition_revision === t.definition_revision
    );
  });
}

function hasBaselineChanged(
  base: PluginConfigView,
  latest: PluginConfigView,
  baseSchema: PluginConfigSchemaView | null,
  latestSchema: PluginConfigSchemaView | null,
  basePackageHash: string | null,
  latestPackageHash: string | null,
): boolean {
  return (
    base.revision !== latest.revision ||
    base.config_revision !== latest.config_revision ||
    base.schema_revision !== latest.schema_revision ||
    (baseSchema?.schema_revision ?? null) !== (latestSchema?.schema_revision ?? null) ||
    (basePackageHash !== null &&
      latestPackageHash !== null &&
      basePackageHash !== latestPackageHash) ||
    !sameTaskSnapshots(base.tasks, latest.tasks)
  );
}

function usePluginConfigData(
  pluginId: string,
  reloadKey: string | number | undefined,
  fetchDesc: PluginSurfaceHostDeps["fetchDescriptor"] | undefined,
  skipDetailFetch: boolean,
) {
  const sessionCtx = useOptionalSession();
  const sessionUserId = sessionCtx?.session.id ?? null;
  const [schemaView, setSchemaView] = useState<PluginConfigSchemaView | null>(null);
  const [configView, setConfigView] = useState<PluginConfigView | null>(null);
  const [draftBase, setDraftBase] = useState<PluginConfigView | null>(null);
  const [draftSchema, setDraftSchema] = useState<PluginConfigSchemaView | null>(null);
  const [detailView, setDetailView] = useState<PluginDetailView | null>(null);
  const [uiDesc, setUiDesc] = useState<UiDescriptorView | null>(null);
  const [sites, setSites] = useState<SchemaOptionItem[]>([]);
  const [downloaders, setDownloaders] = useState<SchemaOptionItem[]>([]);
  const [draftValues, setDraftValues] = useState<Record<string, unknown>>({});
  const [conflictNotice, setConflictNotice] = useState<string | null>(null);
  const [useSchemaFallback, setUseSchemaFallback] = useState(false);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  const fetchDescRef = useRef(fetchDesc);
  fetchDescRef.current = fetchDesc;
  const loadedPluginRef = useRef<string | null>(null);
  const draftBaseRef = useRef<PluginConfigView | null>(null);
  const draftSchemaRef = useRef<PluginConfigSchemaView | null>(null);
  const draftPackageRef = useRef<string | null>(null);
  const draftGenerationRef = useRef<number | null>(null);
  const dirtyRef = useRef(false);
  const reqSeqRef = useRef(0);

  const handleDirtyChange = useCallback((nextDirty: boolean) => {
    dirtyRef.current = nextDirty;
  }, []);

  const markDirty = useCallback(() => {
    dirtyRef.current = true;
  }, []);

  const applyConfigSnapshot = useCallback((nextConfig: PluginConfigView) => {
    draftBaseRef.current = nextConfig;
    setDraftBase(nextConfig);
    setConfigView(nextConfig);
    setDraftValues(nextConfig.values ?? {});
    dirtyRef.current = false;
    setConflictNotice(null);
  }, []);

  const advanceRolledBackBaseline = useCallback(
    (next: { revision: number; config_revision: number; tasks: PluginConfigView["tasks"] }) => {
      const base = draftBaseRef.current;
      if (!base) return;
      const updated: PluginConfigView = {
        ...base,
        revision: next.revision,
        config_revision: next.config_revision,
        tasks: next.tasks,
      };
      draftBaseRef.current = updated;
      setDraftBase(updated);
    },
    [],
  );

  const load = useCallback(
    async (discardDraft = false) => {
      const seq = ++reqSeqRef.current;
      const isPluginSwitch = loadedPluginRef.current !== pluginId;
      if (isPluginSwitch) {
        setLoading(true);
        setUseSchemaFallback(false);
        dirtyRef.current = false;
        draftBaseRef.current = null;
        draftSchemaRef.current = null;
        draftPackageRef.current = null;
        draftGenerationRef.current = null;
        setDraftBase(null);
        setDraftSchema(null);
        setConflictNotice(null);
      } else if (discardDraft) {
        setUseSchemaFallback(false);
      }
      setError(null);
      try {
        const [schemaRes, configRes, detailRes, uiRes, siteRes, dlRes] = await Promise.all([
          getPluginConfigSchema(pluginId),
          getPluginConfig(pluginId),
          skipDetailFetch ? Promise.resolve(null) : getPluginDetail(pluginId).catch(() => null),
          (fetchDescRef.current ?? fetchPluginUiDescriptor)(pluginId).catch(() => null),
          listConfiguredSites().catch(() => []),
          listDownloaders().catch(() => []),
        ]);
        if (seq !== reqSeqRef.current) return;
        const validSchema =
          schemaRes &&
          typeof schemaRes === "object" &&
          !Array.isArray(schemaRes) &&
          schemaRes.schema &&
          typeof schemaRes.schema === "object"
            ? schemaRes
            : null;
        const validConfig =
          configRes &&
          typeof configRes === "object" &&
          !Array.isArray(configRes) &&
          typeof configRes.revision === "number"
            ? configRes
            : null;
        const validDetail =
          detailRes &&
          typeof detailRes === "object" &&
          !Array.isArray(detailRes) &&
          typeof detailRes.lifecycle === "string"
            ? detailRes
            : null;
        const subjectMismatch = Boolean(
          uiRes && sessionUserId !== null && uiRes.subject_user_id !== sessionUserId,
        );
        const effectiveUi = subjectMismatch ? null : uiRes;
        const latestPackageHash = validDetail?.package_hash ?? effectiveUi?.package_hash ?? null;
        const latestGeneration = validDetail?.generation ?? effectiveUi?.generation ?? null;
        const nextValues =
          validConfig?.values &&
          typeof validConfig.values === "object" &&
          !Array.isArray(validConfig.values)
            ? validConfig.values
            : {};
        setSchemaView(validSchema);
        setConfigView(validConfig);
        const acceptBaseline =
          isPluginSwitch || discardDraft || !dirtyRef.current || draftBaseRef.current === null;
        if (acceptBaseline) {
          draftBaseRef.current = validConfig;
          draftSchemaRef.current = validSchema;
          draftPackageRef.current = latestPackageHash;
          draftGenerationRef.current = latestGeneration;
          setDraftBase(validConfig);
          setDraftSchema(validSchema);
          setDraftValues(nextValues);
          dirtyRef.current = false;
          setConflictNotice(null);
        } else if (
          validConfig &&
          draftBaseRef.current &&
          hasBaselineChanged(
            draftBaseRef.current,
            validConfig,
            draftSchemaRef.current,
            validSchema,
            draftPackageRef.current,
            latestPackageHash,
          )
        ) {
          setConflictNotice(
            "检测到配置、插件包或任务已变更，当前草稿已保留，请先重新加载并核对后再保存",
          );
        }
        setDetailView(validDetail);
        if (shouldEvictFederationCache(effectiveUi)) {
          evictPluginFederationCache(pluginId);
        }
        setUiDesc(effectiveUi);
        setSites(siteRes.map((s) => ({ id: s.id, name: s.name })));
        setDownloaders(dlRes.map((d) => ({ id: d.id, name: d.name })));
        loadedPluginRef.current = pluginId;
      } catch (err) {
        if (seq !== reqSeqRef.current) return;
        setError((err as Error).message || "读取插件配置失败");
      } finally {
        if (seq === reqSeqRef.current) {
          setLoading(false);
        }
      }
    },
    [pluginId, skipDetailFetch, sessionUserId],
  );

  const discardAndReload = useCallback(() => {
    void load(true);
  }, [load]);

  useEffect(() => {
    void load(false);
  }, [load, reloadKey]);

  return {
    schemaView,
    configView,
    draftBase,
    draftSchema,
    draftBaseRef,
    draftSchemaRef,
    draftPackageRef,
    draftGenerationRef,
    applyConfigSnapshot,
    advanceRolledBackBaseline,
    handleDirtyChange,
    markDirty,
    conflictNotice,
    discardAndReload,
    detailView,
    uiDesc,
    sites,
    downloaders,
    draftValues,
    setDraftValues,
    useSchemaFallback,
    setUseSchemaFallback,
    loading,
    error,
  };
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

export function PluginConfigHost({
  pluginId,
  reloadKey,
  pluginEditable,
  pluginRunning,
  credentialBound,
  onSaved,
  surfaceDeps,
}: {
  pluginId: string;
  reloadKey?: string | number;
  pluginEditable?: boolean;
  pluginRunning?: boolean;
  credentialBound?: boolean;
  onSaved?: () => void;
  surfaceDeps?: PluginSurfaceHostDeps;
}) {
  const toast = useToast();
  const theme = useTheme();
  const data = usePluginConfigData(
    pluginId,
    reloadKey,
    surfaceDeps?.fetchDescriptor,
    pluginEditable !== undefined && credentialBound !== undefined,
  );
  const {
    schemaView,
    configView,
    draftBase,
    draftSchema,
    draftBaseRef,
    draftSchemaRef,
    draftPackageRef,
    draftGenerationRef,
    applyConfigSnapshot,
    advanceRolledBackBaseline,
    detailView,
    uiDesc,
    draftValues,
    setDraftValues,
  } = data;

  const configSurface = uiDesc?.surfaces.find((s) => s.kind === "config");
  const editable = computeConfigEditable(pluginEditable, detailView, uiDesc, configSurface);
  const canUseFederatedConfig = isFederatedConfigAvailable(uiDesc);
  const usingFederatedConfig = canUseFederatedConfig && !data.useSchemaFallback;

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
    pluginRunning ?? detailView?.enabled ?? (uiDesc?.lifecycle === "enabled"),
  );
  const savingRef = useRef(false);
  const [saving, setSaving] = useState(false);

  const saveFullConfig = useCallback(
    async (
      values: Record<string, unknown>,
      opts?: { attachAttribution?: boolean; toastOnRestartError?: boolean },
    ) => {
      const base = draftBaseRef.current;
      const baseSchema = draftSchemaRef.current;
      if (!base || !baseSchema || savingRef.current) return;
      savingRef.current = true;
      setSaving(true);
      let refresh = isRunning;
      try {
        const attribution =
          opts?.attachAttribution && usingFederatedConfig && uiDesc
            ? {
                packageHash: draftPackageRef.current ?? uiDesc.package_hash,
                generation: draftGenerationRef.current ?? uiDesc.generation,
              }
            : undefined;
        const updated = await savePluginConfigLive(
          pluginId,
          {
            schema_revision: base.schema_revision || baseSchema.schema_revision,
            values,
          },
          {
            expectedRevision: base.revision,
            isRunning,
            expectedTasks: base.tasks,
            attribution,
            onRolledBack: advanceRolledBackBaseline,
          },
        );
        applyConfigSnapshot(updated);
        toast.success(isRunning ? "配置已保存并自动生效" : "插件配置已保存");
        refresh = true;
      } catch (err) {
        // Reloading a newer config after a conflict would discard the user's draft.
        if (isPluginConfigConflict(err)) refresh = false;
        if (err instanceof PluginConfigRestartError && err.savedConfig) {
          applyConfigSnapshot(err.savedConfig);
        }
        if (opts?.toastOnRestartError && err instanceof Error &&
            (err instanceof PluginConfigRestartError || isPluginConfigConflict(err))) {
          toast.error(err.message);
        }
        throw err;
      } finally {
        savingRef.current = false;
        setSaving(false);
        if (refresh) {
          onSaved?.();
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
      uiDesc,
      applyConfigSnapshot,
      advanceRolledBackBaseline,
      toast,
      onSaved,
    ],
  );

  const { markDirty } = data;
  const configController = useMemo<PluginConfigController | undefined>(() => {
    if (!draftBase || !draftSchema) return undefined;
    return {
      values: draftValues,
      schemaRevision: draftBase.schema_revision || draftSchema.schema_revision,
      revision: String(draftBase.revision),
      editable: editable && !saving,
      onDraftChange: (next) => {
        markDirty();
        setDraftValues(next);
      },
      save: async (next) => {
        await saveFullConfig(next, { attachAttribution: true, toastOnRestartError: true });
      },
    };
  }, [
    draftBase,
    draftSchema,
    draftValues,
    editable,
    saving,
    markDirty,
    setDraftValues,
    saveFullConfig,
  ]);

  if (data.loading || (!data.error && draftBase && draftBase.plugin_id !== pluginId)) {
    return (
      <div className="rounded-xl border border-white/10 bg-white/[0.03] p-5 text-sub text-[var(--text-muted)]">
        正在加载配置表单…
      </div>
    );
  }
  if (
    data.error ||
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
            pluginId={pluginId}
            surfaceId={configSurface.id}
            expectedKind="config"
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
          values={draftValues}
          editable={editable && !saving}
          sites={data.sites}
          downloaders={data.downloaders}
          onSave={saveFullConfig}
          onDirtyChange={data.handleDirtyChange}
        />
      )}
    </div>
  );
}
