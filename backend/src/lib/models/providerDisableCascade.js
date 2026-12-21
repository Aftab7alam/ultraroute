/**
 * Keep model disabled state synchronized with provider connection state.
 *
 * When ALL connections for a provider are disabled (`isActive === false`),
 * every known model for that provider is added to `disabledModels` so it is
 * excluded from model selectors, working lists, combo execution, and tests.
 *
 * We record ONLY the model IDs that were automatically disabled by this cascade
 * in `providerAutoDisabledModels` KV. When the provider is re-enabled later,
 * only those auto-disabled models are re-enabled — manual per-model disables
 * are always preserved.
 */

import {
  disableModels,
  enableModels,
  getCombos,
  getCustomModels,
  getDisabledModels,
  getModelAliases,
  getProviderConnections,
  getProviderNodes,
} from "../db/index.js";
import { makeKv } from "../db/helpers/kvStore.js";
import { getSyncedModels } from "./modelSync.js";
import { PROVIDER_MODELS } from "../../../open-sse/config/providerModels.js";
import {
  getProviderAlias,
  isAnthropicCompatibleProvider,
  isOpenAICompatibleProvider,
} from "../../shared/constants/providers.js";

const autoDisabledKv = makeKv("providerAutoDisabledModels");

function isCompatibleProvider(providerId) {
  return isOpenAICompatibleProvider(providerId) || isAnthropicCompatibleProvider(providerId);
}

/**
 * Determine storage keys associated with a provider:
 * - primaryKey: matches the Models/Provider detail page (`providerId` for custom compatible nodes, alias for built-ins)
 * - allKeys: includes providerId, providerAlias, and any custom node prefix (e.g. "radoxai")
 *   so combo entries referencing either form are flagged/skipped consistently.
 */
export function getProviderStorageKeys(providerId, providerNodes = []) {
  const pid = String(providerId || "").trim();
  const alias = getProviderAlias(pid) || pid;
  const compatible = isCompatibleProvider(pid);
  const primaryKey = compatible ? pid : alias;

  const node = (providerNodes || []).find((n) => n?.id === pid);
  const nodePrefix = typeof node?.prefix === "string" && node.prefix.trim()
    ? node.prefix.trim()
    : null;

  const allKeys = [...new Set([primaryKey, pid, alias, nodePrefix].filter(Boolean))];
  return { primaryKey, allKeys, nodePrefix, alias };
}

/**
 * Collect all known model IDs belonging to a provider across static catalog,
 * custom models, synced/discovered models, aliases, and combo entries.
 */
export async function collectProviderModelIds(providerId, deps = {}) {
  const loadNodes = deps.getProviderNodes || getProviderNodes;
  const loadCustom = deps.getCustomModels || getCustomModels;
  const loadSynced = deps.getSyncedModels || getSyncedModels;
  const loadAliases = deps.getModelAliases || getModelAliases;
  const loadCombos = deps.getCombos || getCombos;
  const staticCatalog = deps.providerModels || PROVIDER_MODELS;

  const [providerNodes, customModels, syncedMap, aliases, combos] = await Promise.all([
    loadNodes().catch(() => []),
    loadCustom().catch(() => []),
    loadSynced(null).catch(() => ({})),
    loadAliases().catch(() => ({})),
    loadCombos().catch(() => []),
  ]);

  const { primaryKey, allKeys } = getProviderStorageKeys(providerId, providerNodes);
  const keySet = new Set(allKeys);
  const ids = new Set();

  // 1. Static catalog entries
  for (const key of allKeys) {
    const list = staticCatalog?.[key];
    if (Array.isArray(list)) {
      for (const entry of list) {
        const id = entry?.id || entry?.model;
        if (id) ids.add(String(id));
      }
    }
  }

  // 2. Custom user-added models
  for (const m of customModels || []) {
    if (m?.id && keySet.has(m.providerAlias)) {
      ids.add(String(m.id));
    }
  }

  // 3. Synced/discovered models
  for (const [key, record] of Object.entries(syncedMap || {})) {
    if (!record?.id) continue;
    const prefix = key.includes("|") ? key.slice(0, key.indexOf("|")) : "";
    if (keySet.has(record.storageAlias) || keySet.has(record.providerAlias) || keySet.has(prefix)) {
      ids.add(String(record.id));
    }
  }

  // 4. Model aliases pointing to this provider
  for (const target of Object.values(aliases || {})) {
    if (typeof target !== "string" || !target.includes("/")) continue;
    const slash = target.indexOf("/");
    const refProvider = target.slice(0, slash);
    const refModel = target.slice(slash + 1);
    if (refModel && keySet.has(refProvider)) {
      ids.add(refModel);
    }
  }

  // 5. Combo references pointing to this provider (e.g. "radoxai/claude-fable-5")
  for (const combo of combos || []) {
    for (const ref of combo?.models || []) {
      if (typeof ref !== "string" || !ref.includes("/")) continue;
      const slash = ref.indexOf("/");
      const refProvider = ref.slice(0, slash);
      const refModel = ref.slice(slash + 1);
      if (refModel && keySet.has(refProvider)) {
        ids.add(refModel);
      }
    }
  }

  return {
    primaryKey,
    allKeys,
    modelIds: [...ids],
  };
}

/**
 * Synchronize disabledModels for a single provider based on its connections'
 * `isActive` state.
 */
export async function syncProviderDisabledModels(providerId, deps = {}) {
  const pid = String(providerId || "").trim();
  if (!pid) return { providerId: pid, changed: false, disabled: false, affectedCount: 0 };

  const loadConns = deps.getProviderConnections || getProviderConnections;
  const loadDisabled = deps.getDisabledModels || getDisabledModels;
  const applyDisable = deps.disableModels || disableModels;
  const applyEnable = deps.enableModels || enableModels;
  const getAuto = deps.getAutoDisabled || ((key) => autoDisabledKv.get(key, null));
  const setAuto = deps.setAutoDisabled || ((key, val) => autoDisabledKv.set(key, val));
  const removeAuto = deps.removeAutoDisabled || ((key) => autoDisabledKv.remove(key));

  const connections = await loadConns({ provider: pid }).catch(() => []);
  const hasConnections = Array.isArray(connections) && connections.length > 0;
  const allDisabled = hasConnections && connections.every((c) => c?.isActive === false);

  if (allDisabled) {
    const { primaryKey, allKeys, modelIds } = await collectProviderModelIds(pid, deps);
    if (modelIds.length === 0) {
      return { providerId: pid, primaryKey, allKeys, changed: false, disabled: true, affectedCount: 0 };
    }

    const currentDisabled = await loadDisabled().catch(() => ({}));
    const existingAuto = (await getAuto(pid)) || {};
    const nextAuto = {};
    let totalNewlyDisabled = 0;

    for (const key of allKeys) {
      const manuallyDisabled = new Set(Array.isArray(currentDisabled[key]) ? currentDisabled[key] : []);
      const prevAuto = Array.isArray(existingAuto[key]) ? existingAuto[key] : [];
      const newlyAuto = modelIds.filter((id) => !manuallyDisabled.has(id));
      const combinedAuto = [...new Set([...prevAuto, ...newlyAuto])];
      if (combinedAuto.length > 0) nextAuto[key] = combinedAuto;
      await applyDisable(key, modelIds);
      if (key === primaryKey) totalNewlyDisabled = modelIds.length;
    }

    await setAuto(pid, nextAuto);
    return {
      providerId: pid,
      primaryKey,
      allKeys,
      changed: true,
      disabled: true,
      affectedCount: totalNewlyDisabled || modelIds.length,
    };
  }

  // Provider has at least one active connection (or no connections):
  // re-enable ONLY models that were previously auto-disabled by the provider toggle.
  const savedAuto = await getAuto(pid);
  if (!savedAuto || typeof savedAuto !== "object") {
    return { providerId: pid, changed: false, disabled: false, affectedCount: 0 };
  }

  let restoredCount = 0;
  const entries = Object.entries(savedAuto);
  for (const [key, ids] of entries) {
    if (Array.isArray(ids) && ids.length > 0) {
      await applyEnable(key, ids);
      restoredCount = Math.max(restoredCount, ids.length);
    }
  }
  await removeAuto(pid);

  return {
    providerId: pid,
    changed: restoredCount > 0,
    disabled: false,
    affectedCount: restoredCount,
  };
}

/**
 * Reconcile all providers that currently have connections so providers disabled
 * before this feature existed (e.g. radoxai, beamapi) immediately have their
 * associated models disabled as well.
 */
export async function reconcileDisabledProviders(deps = {}) {
  const loadConns = deps.getProviderConnections || getProviderConnections;
  const connections = await loadConns().catch(() => []);
  const providerIds = [...new Set((connections || []).map((c) => c?.provider).filter(Boolean))];
  const summary = { checked: providerIds.length, disabledProviders: 0, affectedModels: 0 };

  for (const pid of providerIds) {
    const providerConns = connections.filter((c) => c?.provider === pid);
    const allDisabled = providerConns.length > 0 && providerConns.every((c) => c?.isActive === false);
    if (!allDisabled) continue;
    const res = await syncProviderDisabledModels(pid, deps);
    if (res.disabled) {
      summary.disabledProviders += 1;
      summary.affectedModels += res.affectedCount;
    }
  }

  return summary;
}
