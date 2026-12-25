import type { GrantDiffView, PluginGrantSpec } from "@/lib/api/plugins";

function invalidDiff(): never {
  throw new Error("授权预检缺少明确的范围或包含矛盾的记录，请重新预检");
}

const asciiLower = (value: string) => value.replace(/[A-Z]/g, (letter) => letter.toLowerCase());

// Store parses simple, hyphenated, braced and URN UUIDs before comparing IDs.
function uuidKey(value: string) {
  if (/^[0-9a-f]{32}$/i.test(value)) return value.toLowerCase();
  const raw = value.startsWith("{") && value.endsWith("}") ? value.slice(1, -1)
    : value.startsWith("urn:uuid:") ? value.slice(9) : value;
  return /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(raw)
    ? raw.replaceAll("-", "").toLowerCase() : null;
}

export function grantKey(grant: PluginGrantSpec): string {
  const { capability, scope, sensitive } = grant;
  if (!capability || /[\s*]/.test(capability) || typeof sensitive !== "boolean") invalidDiff();
  if (scope === "Global") return JSON.stringify([capability, "global"]);
  if (!scope || typeof scope !== "object" || Object.keys(scope).length !== 1) invalidDiff();
  if ("Site" in scope) {
    if (typeof scope.Site !== "string" || !scope.Site.trim() || scope.Site.includes("*")) invalidDiff();
    return JSON.stringify([capability, "site", uuidKey(scope.Site) ?? scope.Site]);
  }
  const object = scope.Object;
  if (!object || typeof object.kind !== "string" || !object.kind || /[\sA-Z*]/.test(object.kind) ||
      typeof object.id !== "string" || !object.id.trim() || object.id.includes("*")) invalidDiff();
  const kind = object.kind;
  let id = object.id.trim();
  if (["site", "downloader", "library", "subscribe"].includes(kind)) {
    if (asciiLower(id.slice(0, kind.length + 1)) === kind + ":") id = id.slice(kind.length + 1).trim();
    if (!id) invalidDiff();
    const uuid = uuidKey(id);
    if (kind === "site" && uuid) return JSON.stringify([capability, "site", uuid]);
    id = uuid ?? asciiLower(id);
  }
  // Other object kinds have opaque, case-sensitive IDs.
  return JSON.stringify([capability, "object", kind, id]);
}

export function grantCandidates(diff: GrantDiffView) {
  const rows = new Map<string, { key: string; grant: PluginGrantSpec; added: boolean }>();
  const removed = new Set(diff.removed.map(grantKey));
  for (const added of [false, true]) {
    for (const grant of added ? diff.added : diff.kept) {
      const key = grantKey(grant);
      const existing = rows.get(key);
      if (removed.has(key) || (existing &&
          (existing.grant.sensitive !== grant.sensitive || existing.added !== added))) invalidDiff();
      if (!existing) rows.set(key, { key, grant, added });
    }
  }
  const candidates = [...rows.values()];
  const available = new Set(candidates.map(({ grant }) => grant.capability));
  if (diff.required.some((capability) => !available.has(capability))) invalidDiff();
  return candidates;
}

export function selectedGrants(diff: GrantDiffView, keys: ReadonlySet<string>): PluginGrantSpec[] {
  const selected = grantCandidates(diff)
    .filter(({ key }) => keys.has(key))
    .map(({ grant: { capability, scope, sensitive } }) => ({ capability, scope, sensitive }));
  const capabilities = new Set(selected.map((grant) => grant.capability));
  if (diff.required.some((capability) => !capabilities.has(capability))) {
    throw new Error("请为每个必需能力至少选择一个授权范围");
  }
  return selected;
}
