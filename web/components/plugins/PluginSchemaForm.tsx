"use client";

import React, { useEffect, useMemo, useRef, useState } from "react";

import {
  ObjectFieldsGroup,
  type SchemaOptionItem,
} from "@/components/plugins/PluginSchemaFields";
import {
  buildInitialValues,
  extractSchemaDefs,
  type JsonSchemaProperty,
  mergeSchemaNode,
  setSchemaValueAtPath,
  validateAndNormalizeObject,
} from "@/lib/plugins/schema-helpers";

export type { SchemaOptionItem };

export interface PluginSchemaFormProps {
  schema: Record<string, unknown>;
  values: Record<string, unknown>;
  initialDraft?: Record<string, unknown>;
  editable: boolean;
  sites: SchemaOptionItem[];
  downloaders: SchemaOptionItem[];
  onSave: (values: Record<string, unknown>) => Promise<void>;
  onDirtyChange?: (dirty: boolean) => void;
  onDraftChange?: (next: Record<string, unknown>) => void;
  externalError?: string | null;
}

export function PluginSchemaForm({
  schema,
  values,
  initialDraft,
  editable,
  sites,
  downloaders,
  onSave,
  onDirtyChange,
  onDraftChange,
  externalError,
}: PluginSchemaFormProps) {
  const defs = useMemo(() => extractSchemaDefs(schema), [schema]);
  const mergedRoot = useMemo(
    () => mergeSchemaNode(schema as JsonSchemaProperty, defs),
    [schema, defs],
  );
  const initialDraftRef = useRef(initialDraft);
  initialDraftRef.current = initialDraft;
  const [draft, setDraft] = useState(() => buildInitialValues(mergedRoot, defs, initialDraft ?? values));
  const [saving, setSaving] = useState(false);
  const [localError, setLocalError] = useState<string | null>(null);
  const schemaSig = useMemo(() => JSON.stringify({ mergedRoot, defs }), [mergedRoot, defs]);
  const prevInputsRef = useRef({ schemaSig, values });
  const dirtyRef = useRef(false);
  const onDirtyChangeRef = useRef(onDirtyChange);
  onDirtyChangeRef.current = onDirtyChange;

  useEffect(() => {
    const prev = prevInputsRef.current;
    if (prev.schemaSig === schemaSig && prev.values === values) return;
    prevInputsRef.current = { schemaSig, values };
    setDraft(buildInitialValues(mergedRoot, defs, initialDraftRef.current ?? values));
    if (dirtyRef.current) {
      dirtyRef.current = false;
      onDirtyChangeRef.current?.(false);
    }
  }, [schemaSig, mergedRoot, defs, values]);

  async function handleSubmit(e: React.FormEvent) {
    e.preventDefault();
    setLocalError(null);
    const normalized = validateAndNormalizeObject(mergedRoot, draft, values, [], defs);
    if (!normalized.ok) {
      setLocalError(normalized.error);
      return;
    }
    setSaving(true);
    try {
      await onSave(normalized.value);
    } catch (err) {
      setLocalError((err as Error).message || "保存配置失败");
    } finally {
      setSaving(false);
    }
  }

  return (
    <form noValidate onSubmit={(e) => void handleSubmit(e)} className="space-y-4">
      <ObjectFieldsGroup
        objNode={mergedRoot}
        objDraft={draft}
        parentSegs={[]}
        defs={defs}
        editable={editable}
        saving={saving}
        sites={sites}
        downloaders={downloaders}
        onSetPath={(segs, val) => {
          const next = setSchemaValueAtPath(draft, mergedRoot, defs, segs, val);
          setDraft(next);
          onDraftChange?.(next);
          if (!dirtyRef.current) {
            dirtyRef.current = true;
            onDirtyChangeRef.current?.(true);
          }
        }}
      />

      {(localError || externalError) && (
        <div role="alert" className="rounded-lg border border-[var(--danger)]/30 bg-[var(--danger)]/10 px-3 py-2 text-caption text-[var(--danger)]">
          {localError || externalError}
        </div>
      )}

      <div className="flex justify-end">
        <button
          type="submit"
          disabled={!editable || saving}
          className="btn-accent rounded-full px-4 py-2 text-sub font-semibold disabled:opacity-50"
        >
          {saving ? "保存中…" : "保存配置"}
        </button>
      </div>
    </form>
  );
}
