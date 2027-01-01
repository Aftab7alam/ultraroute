import { AI_PROVIDERS, getProviderAlias } from "@/shared/constants/providers";
import { isModelBlocked, isModelHidden, splitFullModel } from "@/shared/utils/modelEligibility";
import { getProviderDisplayName } from "@/shared/utils/providerNaming";

export const ALL_PROVIDERS_ID = "__all__";

export function buildAliasToProviderLookup(providers = [], nodes = []) {
  const map = new Map();
  for (const [id, def] of Object.entries(AI_PROVIDERS)) {
    map.set(String(id).toLowerCase(), id);
    if (def?.alias) map.set(String(def.alias).toLowerCase(), id);
  }
  for (const p of providers) {
    if (!p?.id) continue;
    map.set(String(p.id).toLowerCase(), p.id);
    const alias = getProviderAlias(p.id);
    if (alias) map.set(String(alias).toLowerCase(), p.id);
  }
  for (const n of nodes || []) {
    if (!n?.id) continue;
    map.set(String(n.id).toLowerCase(), n.id);
    if (n.prefix) map.set(String(n.prefix).toLowerCase(), n.id);
  }
  return map;
}

/**
 * Normalize GET /api/models/working response items into canonical model entries.
 * Supports canonical objects ({ provider, alias, id, fullModel, name, testedAt, kind })
 * and legacy string entries ("alias/model-id"), filtering disabled and blocked models.
 */
export function normalizeWorkingModelsList(rawModels, {
  providers = [],
  nodes = [],
  hiddenMap = {},
  blocksMap = {},
} = {}) {
  if (!Array.isArray(rawModels)) return null;
  const aliasToProvider = buildAliasToProviderLookup(providers, nodes);
  const seen = new Set();
  const out = [];

  for (const item of rawModels) {
    let provider = "";
    let alias = "";
    let id = "";
    let fullModel = "";
    let name = "";
    let testedAt = null;
    let kind = "chat";

    if (typeof item === "string") {
      fullModel = item.trim();
      if (!fullModel) continue;
      const parts = splitFullModel(fullModel);
      alias = parts.alias;
      id = parts.id || fullModel;
      provider = aliasToProvider.get(alias.toLowerCase()) || alias;
      name = id;
    } else if (item && typeof item === "object") {
      fullModel = String(item.fullModel || "").trim();
      const rawAlias = String(item.alias || "").trim();
      const rawId = String(item.id || "").trim();
      if (!fullModel && rawAlias && rawId) fullModel = `${rawAlias}/${rawId}`;
      if (!fullModel && rawId) fullModel = rawId;
      if (!fullModel) continue;

      const parsed = splitFullModel(fullModel);
      alias = rawAlias || parsed.alias || String(item.provider || "").trim();
      id = rawId || parsed.id || fullModel;
      const rawProv = String(item.provider || "").trim();
      provider = aliasToProvider.get(rawProv.toLowerCase())
        || aliasToProvider.get(alias.toLowerCase())
        || rawProv
        || alias;
      name = String(item.name || "").trim() || id;
      testedAt = item.testedAt || null;
      kind = String(item.kind || "chat").trim() || "chat";
    } else {
      continue;
    }

    if (!provider || !id || seen.has(fullModel)) continue;
    if (isModelHidden(provider, alias, id, hiddenMap) || isModelHidden(alias, provider, id, hiddenMap)) {
      continue;
    }
    if (isModelBlocked(provider, alias, id, blocksMap) || isModelBlocked(alias, provider, id, blocksMap)) {
      continue;
    }

    seen.add(fullModel);
    out.push({ provider, alias, id, fullModel, name, testedAt, kind });
  }

  return out.sort((a, b) => a.name.localeCompare(b.name));
}

export function derivePlaygroundCatalogState({
  workingOnly,
  workingList,
  eligibleProviders,
  providerId,
  nodeNames = {},
}) {
  let workingProviderIds;
  if (Array.isArray(workingList)) {
    workingProviderIds = [...new Set(workingList.map((w) => w.provider).filter(Boolean))];
  } else {
    const set = new Set();
    for (const p of eligibleProviders) {
      if (p.models.some((m) => m.test === "ok")) set.add(p.id);
    }
    workingProviderIds = [...set];
  }

  const providerOptions = workingOnly
    ? eligibleProviders.filter((p) => workingProviderIds.includes(p.id))
    : eligibleProviders;

  let modelOptions = [];
  if (workingOnly && Array.isArray(workingList)) {
    const scope = providerId === ALL_PROVIDERS_ID
      ? workingList
      : workingList.filter((w) => w.provider === providerId);
    modelOptions = scope.map((w) => {
      const displayProv = getProviderDisplayName(w.provider, { nodeNames });
      return {
        value: w.fullModel,
        label: providerId === ALL_PROVIDERS_ID ? `${w.name} (${displayProv})` : w.name,
        sub: w.fullModel,
        request: w.fullModel,
        providerId: w.provider,
        providerName: displayProv,
      };
    }).sort((a, b) => a.label.localeCompare(b.label));
  } else {
    const activeProvider = providerId === ALL_PROVIDERS_ID
      ? null
      : eligibleProviders.find((p) => p.id === providerId) || null;
    const scope = workingOnly
      ? (providerId === ALL_PROVIDERS_ID
        ? eligibleProviders
        : eligibleProviders.filter((p) => p.id === providerId))
      : (activeProvider ? [activeProvider] : []);
    for (const p of scope) {
      for (const m of p.models) {
        if (workingOnly && m.test !== "ok") continue;
        modelOptions.push({
          value: m.request,
          label: workingOnly && providerId === ALL_PROVIDERS_ID ? `${m.name} (${p.name})` : m.name,
          sub: m.request,
          request: m.request,
          providerId: p.id,
          providerName: p.name,
        });
      }
    }
    modelOptions.sort((a, b) => a.label.localeCompare(b.label));
  }

  return { workingProviderIds, providerOptions, modelOptions };
}
