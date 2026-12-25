import { useCallback, useEffect, useRef, useState } from "react";

import type { SchemaOptionItem } from "@/components/plugins/PluginSchemaForm";
import type { PluginSurfaceHostDeps } from "@/components/plugins/PluginSurfaceHost";
import { listDownloaders } from "@/lib/api/downloaders";
import {
  fetchPluginUiDescriptor,
  getPluginConfig,
  getPluginConfigSchema,
  getPluginDetail,
  type PluginConfigSchemaView,
  type PluginConfigView,
  type PluginDetailView,
  type UiDescriptorView,
} from "@/lib/api/plugins";
import type { PluginConfigRollbackBaseline } from "@/lib/api/plugin-workflows";
import { listConfiguredSites } from "@/lib/api/sites";
import { HttpError } from "@/lib/http";
import { evictPluginFederationCache } from "@/lib/plugins/federation-loader";
import { useOptionalSession } from "@/lib/session";

export function shouldEvictFederationCache(uiDesc: UiDescriptorView | null): boolean {
  return !(
    uiDesc &&
    uiDesc.ui_trusted &&
    uiDesc.ui_assets_present !== false &&
    uiDesc.entry_url &&
    uiDesc.surfaces.some((s) => s.mountable)
  );
}

const SCHEMA_MISMATCH_MESSAGE = "配置字段已变更，请重新加载";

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

function detailMatchesSnapshot(
  pluginId: string,
  detail: PluginDetailView,
  config: PluginConfigView,
  ui: UiDescriptorView | null,
): boolean {
  return (
    detail.id === pluginId &&
    config.plugin_id === pluginId &&
    detail.revision === config.revision &&
    (!ui || (ui.package_hash === detail.package_hash && ui.generation === detail.generation))
  );
}

function hasBaselineChanged(
  base: PluginConfigView,
  latest: PluginConfigView,
  baseSchema: PluginConfigSchemaView | null,
  latestSchema: PluginConfigSchemaView | null,
  basePackageHash: string | null,
  latestPackageHash: string | null,
  baseGeneration: number | null,
  latestGeneration: number | null,
  baseEnabled: boolean | null,
  latestEnabled: boolean | null,
): boolean {
  return (
    base.revision !== latest.revision ||
    base.config_revision !== latest.config_revision ||
    base.schema_revision !== latest.schema_revision ||
    (baseSchema?.schema_revision ?? null) !== (latestSchema?.schema_revision ?? null) ||
    (basePackageHash !== null &&
      latestPackageHash !== null &&
      basePackageHash !== latestPackageHash) ||
    (baseGeneration !== null && latestGeneration !== null && baseGeneration !== latestGeneration) ||
    (baseEnabled !== null && latestEnabled !== null && baseEnabled !== latestEnabled) ||
    !sameTaskSnapshots(base.tasks, latest.tasks)
  );
}

export function usePluginConfigData(
  pluginId: string,
  reloadKey: string | number | undefined,
  fetchDesc: PluginSurfaceHostDeps["fetchDescriptor"] | undefined,
  skipDetailFetch: boolean,
  onDetailSnapshot?: (detail: PluginDetailView) => void,
) {
  const sessionCtx = useOptionalSession();
  const sessionUserId = sessionCtx?.session.id ?? null;
  const [schemaView, setSchemaView] = useState<PluginConfigSchemaView | null>(null);
  const [configView, setConfigView] = useState<PluginConfigView | null>(null);
  const [draftBase, setDraftBase] = useState<PluginConfigView | null>(null);
  const [draftSchema, setDraftSchema] = useState<PluginConfigSchemaView | null>(null);
  const [draftDetail, setDraftDetail] = useState<PluginDetailView | null>(null);
  const [detailView, setDetailView] = useState<PluginDetailView | null>(null);
  const [uiDesc, setUiDesc] = useState<UiDescriptorView | null>(null);
  const [sites, setSites] = useState<SchemaOptionItem[]>([]);
  const [downloaders, setDownloaders] = useState<SchemaOptionItem[]>([]);
  const [draftValues, setDraftValues] = useState<Record<string, unknown>>({});
  const [acceptedPackageHash, setAcceptedPackageHash] = useState<string | null>(null);
  const [acceptedGeneration, setAcceptedGeneration] = useState<number | null>(null);
  const [acceptedSubjectUserId, setAcceptedSubjectUserId] = useState<string | null>(null);
  const [schemaMismatch, setSchemaMismatch] = useState(false);
  const [conflictNotice, setConflictNotice] = useState<string | null>(null);
  const [useSchemaFallback, setUseSchemaFallback] = useState(false);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  const fetchDescRef = useRef(fetchDesc);
  fetchDescRef.current = fetchDesc;
  const onDetailSnapshotRef = useRef(onDetailSnapshot);
  onDetailSnapshotRef.current = onDetailSnapshot;
  const loadedPluginRef = useRef<string | null>(null);
  const draftBaseRef = useRef<PluginConfigView | null>(null);
  const draftSchemaRef = useRef<PluginConfigSchemaView | null>(null);
  const draftDetailRef = useRef<PluginDetailView | null>(null);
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
    if (draftDetailRef.current && draftDetailRef.current.id === nextConfig.plugin_id) {
      const nextDetail = {
        ...draftDetailRef.current,
        revision: nextConfig.revision,
        config_revision: nextConfig.config_revision,
      };
      draftDetailRef.current = nextDetail;
      setDraftDetail(nextDetail);
      setDetailView(nextDetail);
    }
    setDraftBase(nextConfig);
    setConfigView(nextConfig);
    setDraftValues(nextConfig.values ?? {});
    dirtyRef.current = false;
    setConflictNotice(null);
  }, []);

  const advanceRolledBackBaseline = useCallback(
    (base: PluginConfigView, next: PluginConfigRollbackBaseline) => {
      if (draftBaseRef.current !== base ||
          (draftPackageRef.current !== null && draftPackageRef.current !== next.package_hash)) return;
      const updated: PluginConfigView = {
        ...base,
        revision: next.revision,
        config_revision: next.config_revision,
        tasks: next.tasks,
      };
      draftPackageRef.current = next.package_hash;
      draftGenerationRef.current = next.generation;
      draftBaseRef.current = updated;
      setAcceptedPackageHash(next.package_hash);
      setAcceptedGeneration(next.generation);
      if (draftDetailRef.current && draftDetailRef.current.id === base.plugin_id) {
        const nextDetail = {
          ...draftDetailRef.current,
          revision: next.revision,
          config_revision: next.config_revision,
          package_hash: next.package_hash,
          generation: next.generation,
        };
        draftDetailRef.current = nextDetail;
        setDraftDetail(nextDetail);
        setDetailView(nextDetail);
      }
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
        draftDetailRef.current = null;
        draftPackageRef.current = null;
        draftGenerationRef.current = null;
        setDraftBase(null);
        setDraftSchema(null);
        setDraftDetail(null);
        setDetailView(null);
        setUiDesc(null);
        setAcceptedPackageHash(null);
        setAcceptedGeneration(null);
        setAcceptedSubjectUserId(null);
        setSchemaMismatch(false);
        setConflictNotice(null);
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
        if (!validSchema || !validConfig) throw new Error("无法读取插件配置");
        const nextSchemaMismatch =
          validSchema.plugin_id !== pluginId ||
          validConfig.plugin_id !== pluginId ||
          !validSchema.schema_revision ||
          validSchema.schema_revision !== validConfig.schema_revision;
        if (nextSchemaMismatch) {
          setSchemaMismatch(true);
          if (draftBaseRef.current === null) {
            setError(SCHEMA_MISMATCH_MESSAGE);
          } else {
            setConflictNotice(SCHEMA_MISMATCH_MESSAGE);
          }
          return;
        }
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
        const acceptBaseline =
          isPluginSwitch || discardDraft || !dirtyRef.current || draftBaseRef.current === null;
        const snapshotMismatch =
          !skipDetailFetch &&
          validDetail !== null &&
          !detailMatchesSnapshot(pluginId, validDetail, validConfig, effectiveUi);
        const missingDetailOnDiscard =
          !skipDetailFetch && discardDraft && validDetail === null;
        if (acceptBaseline) {
          if (snapshotMismatch || missingDetailOnDiscard) {
            const msg = missingDetailOnDiscard
              ? "无法读取插件运行状态，当前草稿已保留，请重新加载后再保存"
              : "检测到配置与插件状态快照不一致，当前草稿已保留，请重新加载后再保存";
            if (draftBaseRef.current === null) {
              setError(msg);
            } else {
              setConflictNotice(msg);
            }
          } else {
            if (discardDraft) setUseSchemaFallback(false);
            setSchemaMismatch(false);
            setSchemaView(validSchema);
            setConfigView(validConfig);
            draftBaseRef.current = validConfig;
            draftSchemaRef.current = validSchema;
            draftDetailRef.current = validDetail;
            draftPackageRef.current = latestPackageHash;
            draftGenerationRef.current = latestGeneration;
            setAcceptedPackageHash(latestPackageHash);
            setAcceptedGeneration(latestGeneration);
            setAcceptedSubjectUserId(effectiveUi?.subject_user_id ?? sessionUserId);
            setDraftBase(validConfig);
            setDraftSchema(validSchema);
            setDraftDetail(validDetail);
            setDetailView(validDetail);
            setDraftValues(nextValues);
            dirtyRef.current = false;
            setConflictNotice(null);
            if (validDetail) {
              onDetailSnapshotRef.current?.(validDetail);
            }
            if (shouldEvictFederationCache(effectiveUi)) {
              evictPluginFederationCache(pluginId);
            }
            setUiDesc(effectiveUi);
          }
        } else if (
          validConfig &&
          draftBaseRef.current &&
          (snapshotMismatch ||
            hasBaselineChanged(
              draftBaseRef.current,
              validConfig,
              draftSchemaRef.current,
              validSchema,
              draftPackageRef.current,
              latestPackageHash,
              draftGenerationRef.current,
              latestGeneration,
              draftDetailRef.current?.enabled ?? null,
              validDetail?.enabled ?? null,
            ))
        ) {
          setSchemaMismatch(false);
          setConflictNotice(
            "检测到配置、插件包或任务已变更，当前草稿已保留，请先重新加载并核对后再保存",
          );
        } else {
          setSchemaMismatch(false);
          setSchemaView(validSchema);
          setConfigView(validConfig);
          setConflictNotice((prev) => (prev === SCHEMA_MISMATCH_MESSAGE ? null : prev));
          if (shouldEvictFederationCache(effectiveUi)) {
            evictPluginFederationCache(pluginId);
          }
          setUiDesc(effectiveUi);
        }
        setSites(siteRes.map((s) => ({ id: s.id, name: s.name })));
        setDownloaders(dlRes.map((d) => ({ id: d.id, name: d.name })));
        loadedPluginRef.current = pluginId;
      } catch (err) {
        if (seq !== reqSeqRef.current) return;
        // A failed refresh cannot vouch for the currently mounted remote surface.
        setUiDesc(null);
        evictPluginFederationCache(pluginId);
        if (err instanceof HttpError && [401, 403, 404].includes(err.status)) {
          draftBaseRef.current = null;
          draftSchemaRef.current = null;
          draftDetailRef.current = null;
          draftPackageRef.current = null;
          draftGenerationRef.current = null;
          dirtyRef.current = false;
          setDraftBase(null);
          setDraftSchema(null);
          setDraftDetail(null);
          setDetailView(null);
          setAcceptedPackageHash(null);
          setAcceptedGeneration(null);
          setAcceptedSubjectUserId(null);
          setSchemaMismatch(false);
          setDraftValues({});
          setConflictNotice(null);
        }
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
    return () => { reqSeqRef.current += 1; };
  }, [load, reloadKey]);

  return {
    schemaView,
    configView,
    draftBase,
    draftSchema,
    draftDetail,
    draftBaseRef,
    draftSchemaRef,
    draftPackageRef,
    draftGenerationRef,
    acceptedPackageHash,
    acceptedGeneration,
    acceptedSubjectUserId,
    schemaMismatch,
    applyConfigSnapshot,
    advanceRolledBackBaseline,
    handleDirtyChange,
    markDirty,
    conflictNotice,
    discardAndReload,
    retryLoad: load,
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
