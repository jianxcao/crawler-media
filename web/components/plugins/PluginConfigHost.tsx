"use client";

import type { PluginConfigController } from "@crawler-media/plugin-ui-sdk";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { useToast } from "@/components/feedback";
import {
  PluginSchemaForm,
  schemaHasSecrets,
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
  type SecretWriteAction,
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
  const [detailView, setDetailView] = useState<PluginDetailView | null>(null);
  const [uiDesc, setUiDesc] = useState<UiDescriptorView | null>(null);
  const [sites, setSites] = useState<SchemaOptionItem[]>([]);
  const [downloaders, setDownloaders] = useState<SchemaOptionItem[]>([]);
  const [draftValues, setDraftValues] = useState<Record<string, unknown>>({});
  const [useSchemaFallback, setUseSchemaFallback] = useState(false);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  const fetchDescRef = useRef(fetchDesc);
  fetchDescRef.current = fetchDesc;
  const loadedPluginRef = useRef<string | null>(null);
  const lastAppliedDraftRef = useRef<{ pluginId: string; configRevision: number | null } | null>(
    null,
  );
  const reqSeqRef = useRef(0);

  const applyConfigSnapshot = useCallback(
    (nextConfig: PluginConfigView) => {
      setConfigView(nextConfig);
      setDraftValues(nextConfig.values ?? {});
      lastAppliedDraftRef.current = {
        pluginId,
        configRevision:
          typeof nextConfig.config_revision === "number" ? nextConfig.config_revision : null,
      };
    },
    [pluginId],
  );

  const load = useCallback(async () => {
    const seq = ++reqSeqRef.current;
    if (loadedPluginRef.current !== pluginId) {
      setLoading(true);
    }
    setError(null);
    setUseSchemaFallback(false);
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
      const nextValues =
        validConfig?.values &&
        typeof validConfig.values === "object" &&
        !Array.isArray(validConfig.values)
          ? validConfig.values
          : {};
      setSchemaView(validSchema);
      setConfigView(validConfig);
      const nextConfigRev =
        validConfig && typeof validConfig.config_revision === "number"
          ? validConfig.config_revision
          : null;
      const shouldApplyDraft =
        lastAppliedDraftRef.current === null ||
        lastAppliedDraftRef.current.pluginId !== pluginId ||
        lastAppliedDraftRef.current.configRevision !== nextConfigRev ||
        nextConfigRev === null;
      if (shouldApplyDraft) {
        setDraftValues(nextValues);
        lastAppliedDraftRef.current = { pluginId, configRevision: nextConfigRev };
      }
      setDetailView(
        detailRes &&
          typeof detailRes === "object" &&
          !Array.isArray(detailRes) &&
          typeof detailRes.lifecycle === "string"
          ? detailRes
          : null,
      );
      const subjectMismatch = Boolean(
        uiRes && sessionUserId !== null && uiRes.subject_user_id !== sessionUserId,
      );
      const effectiveUi = subjectMismatch ? null : uiRes;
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
  }, [pluginId, skipDetailFetch, sessionUserId]);

  useEffect(() => {
    void load();
  }, [load, reloadKey]);

  return {
    schemaView,
    configView,
    applyConfigSnapshot,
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
    applyConfigSnapshot,
    detailView,
    uiDesc,
    draftValues,
    setDraftValues,
  } = data;

  const isCredentialBound = credentialBound ?? detailView?.credential_bound ?? false;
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
      secrets: Record<string, SecretWriteAction> = {},
      opts?: { siteId?: string; attachAttribution?: boolean; toastOnRestartError?: boolean },
    ) => {
      if (!configView || !schemaView || savingRef.current) return;
      const hasSecretWrite = Object.values(secrets).some(
        (s) => s.action === "replace" || s.action === "clear",
      );
      const singleSitesEntry = Array.isArray(values.sites)
        ? values.sites
            .filter((s): s is string => typeof s === "string" && s.trim().length > 0)
            .map((s) => s.trim())
        : [];
      const fallbackValueSite =
        typeof values.site_id === "string" && values.site_id.trim()
          ? values.site_id.trim()
          : singleSitesEntry.length === 1
            ? singleSitesEntry[0]
            : "";
      const rawSiteId = opts?.siteId?.trim() || fallbackValueSite;
      const resolvedSiteId = rawSiteId.replace(/^site:/i, "").trim();
      if (isCredentialBound && hasSecretWrite && !resolvedSiteId) {
        throw new Error("凭证绑定插件更新密钥时必须选择绑定站点 (site_id)");
      }
      savingRef.current = true;
      setSaving(true);
      let refresh = isRunning;
      try {
        const updated = await savePluginConfigLive(
          pluginId,
          {
            schema_revision: configView.schema_revision || schemaView.schema_revision,
            values,
            secrets,
            ...(isCredentialBound && resolvedSiteId ? { site_id: resolvedSiteId } : {}),
          },
          {
            expectedRevision: configView.revision,
            isRunning,
            attribution:
              opts?.attachAttribution && usingFederatedConfig && uiDesc
                ? { packageHash: uiDesc.package_hash, generation: uiDesc.generation }
                : undefined,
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
      configView,
      schemaView,
      isCredentialBound,
      isRunning,
      pluginId,
      usingFederatedConfig,
      uiDesc,
      applyConfigSnapshot,
      toast,
      onSaved,
    ],
  );

  const configController = useMemo<PluginConfigController | undefined>(() => {
    if (!configView || !schemaView) return undefined;
    return {
      values: draftValues,
      schemaRevision: configView.schema_revision || schemaView.schema_revision,
      revision: String(configView.revision),
      editable: editable && !saving,
      onDraftChange: (next) => setDraftValues(next),
      save: async (next) => {
        await saveFullConfig(next, {}, { attachAttribution: true, toastOnRestartError: true });
      },
    };
  }, [configView, schemaView, draftValues, editable, saving, setDraftValues, saveFullConfig]);

  if (data.loading) {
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
    !schemaView.schema ||
    typeof schemaView.schema !== "object"
  ) {
    return (
      <div className="rounded-xl border border-[var(--danger)]/30 bg-[var(--danger)]/10 p-4 text-sub text-[var(--danger)]">
        {data.error ?? "无法读取插件配置"}
      </div>
    );
  }

  const safeSecrets = configView.secrets && typeof configView.secrets === "object" ? configView.secrets : {};
  const hasSecrets = schemaHasSecrets(schemaView.schema, safeSecrets);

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
          {hasSecrets && (
            <PluginSchemaForm
              schema={schemaView.schema}
              values={draftValues}
              secrets={safeSecrets}
              editable={editable && !saving}
              sites={data.sites}
              downloaders={data.downloaders}
              hideNonSecrets
              credentialBound={isCredentialBound}
              onSave={(mergedValues, secrets, siteId) => saveFullConfig(mergedValues, secrets, { siteId })}
            />
          )}
        </>
      ) : (
        <PluginSchemaForm
          schema={schemaView.schema}
          values={draftValues}
          secrets={safeSecrets}
          editable={editable && !saving}
          sites={data.sites}
          downloaders={data.downloaders}
          credentialBound={isCredentialBound}
          onSave={(values, secrets, siteId) => saveFullConfig(values, secrets, { siteId })}
        />
      )}
    </div>
  );
}
