
import { useState, useMemo, useEffect } from "react";
import PropTypes from "prop-types";
import Modal from "./Modal";
import ProviderIcon from "./ProviderIcon";
import { getModelsByProviderId } from "@/shared/constants/models";
import { OAUTH_PROVIDERS, APIKEY_PROVIDERS, FREE_PROVIDERS, FREE_TIER_PROVIDERS, AI_PROVIDERS, isOpenAICompatibleProvider, isAnthropicCompatibleProvider, getProviderAlias } from "@/shared/constants/providers";
import { getProviderDisplayName, buildNodeNameMap } from "@/shared/utils/providerNaming";
import { classifyModelCategory, splitFullModel, isModelBlocked, isModelHidden } from "@/shared/utils/modelEligibility";
import { getPricingForModel } from "@/shared/constants/pricing";

// Provider order: OAuth first, then Free Tier, then API Key (matches dashboard/providers)
const PROVIDER_ORDER = [
  ...Object.keys(OAUTH_PROVIDERS),
  ...Object.keys(FREE_PROVIDERS),
  ...Object.keys(FREE_TIER_PROVIDERS),
  ...Object.keys(APIKEY_PROVIDERS),
];

// Providers that need no auth — always show in model selector
const NO_AUTH_PROVIDER_IDS = Object.entries(AI_PROVIDERS)
  .filter(([, provider]) => provider.noAuth)
  .map(([id]) => id);

const MODEL_CATEGORIES = [
  ["chat", "Chat"],
  ["all", "All Types"],
  ["image", "Text to Image"],
  ["tts", "Text To Speech"],
  ["stt", "Speech To Text"],
  ["embedding", "Embedding"],
  ["video", "Video"],
  ["search", "Web Fetch & Search"],
];

function getModelTestRecord(providerId, group, model, results) {
  const refs = [
    model.value,
    `${group.alias}/${model.id}`,
    `${getProviderAlias(providerId)}/${model.id}`,
    `${providerId}/${model.id}`,
  ];
  return refs.map((ref) => results?.[ref]).find(Boolean) || null;
}

function getModelStatus(record) {
  if (record?.status === "passed" || record?.status === "ok") return "working";
  if (record?.status === "failed" || record?.status === "timeout" || record?.status === "error") return "error";
  return "untested";
}

function isFreeModel(providerId, model) {
  const providerAlias = getProviderAlias(providerId);
  const pricing = model.pricing || getPricingForModel(providerAlias, model.id);
  const knownZeroCost = pricing && Number(pricing.input) === 0 && Number(pricing.output) === 0;
  return !!knownZeroCost
    || !!FREE_PROVIDERS[providerId]?.noAuth
    || /\bfree\b|:free\b/i.test(`${model.id} ${model.name}`);
}

export default function ModelSelectModal({
  isOpen,
  onClose,
  onSelect,
  onDeselect,
  selectedModel,
  activeProviders = [],
  title = "Select Model",
  modelAliases = {},
  kindFilter = null,
  addedModelValues = [],
  closeOnSelect = true,
  comboPicker = false,
  currentComboName = "",
  onSelectMany,
}) {
  // Filter activeProviders by serviceKinds when kindFilter set (e.g. "webSearch", "webFetch")
  const filteredActiveProviders = useMemo(() => {
    if (!kindFilter) return activeProviders;
    return activeProviders.filter((p) => {
      const info = AI_PROVIDERS[p.provider];
      const kinds = info?.serviceKinds || ["llm"];
      return kinds.includes(kindFilter);
    });
  }, [activeProviders, kindFilter]);
  const [searchQuery, setSearchQuery] = useState("");
  const [combos, setCombos] = useState([]);
  const [providerNodes, setProviderNodes] = useState([]);
  const [syncedModels, setSyncedModels] = useState([]);
  const [customModels, setCustomModels] = useState([]);
  const [disabledModels, setDisabledModels] = useState({});
  const [blockedModels, setBlockedModels] = useState({});
  const [restrictionsLoaded, setRestrictionsLoaded] = useState(false);
  const [restrictionsFailed, setRestrictionsFailed] = useState(false);
  const [testResults, setTestResults] = useState({});
  const [statusFilter, setStatusFilter] = useState("working");
  const [categoryFilter, setCategoryFilter] = useState("chat");
  const [providerFilter, setProviderFilter] = useState("all");
  const [freeOnly, setFreeOnly] = useState(false);
  const [visibleLimit, setVisibleLimit] = useState(50);

  const fetchCombos = async () => {
    try {
      const res = await fetch("/api/combos");
      if (!res.ok) throw new Error(`Failed to fetch combos: ${res.status}`);
      const data = await res.json();
      setCombos(data.combos || []);
    } catch (error) {
      console.error("Error fetching combos:", error);
      setCombos([]);
    }
  };

  useEffect(() => {
    if (isOpen) fetchCombos();
  }, [isOpen]);

  const fetchProviderNodes = async () => {
    try {
      const res = await fetch("/api/provider-nodes");
      if (!res.ok) throw new Error(`Failed to fetch provider nodes: ${res.status}`);
      const data = await res.json();
      setProviderNodes(data.nodes || []);
    } catch (error) {
      console.error("Error fetching provider nodes:", error);
      setProviderNodes([]);
    }
  };

  useEffect(() => {
    if (isOpen) fetchProviderNodes();
  }, [isOpen]);

  const fetchCustomModels = async () => {
    try {
      const res = await fetch("/api/models/custom");
      if (!res.ok) throw new Error(`Failed to fetch custom models: ${res.status}`);
      const data = await res.json();
      setCustomModels(data.models || []);
    } catch (error) {
      console.error("Error fetching custom models:", error);
      setCustomModels([]);
    }
  };

  useEffect(() => {
    if (isOpen) fetchCustomModels();
  }, [isOpen]);

  const fetchSyncedModels = async () => {
    try {
      const res = await fetch("/api/models/synced");
      if (!res.ok) throw new Error(`Failed to fetch synced models: ${res.status}`);
      const data = await res.json();
      setSyncedModels(data.models || []);
    } catch (error) {
      console.error("Error fetching synced models:", error);
      setSyncedModels([]);
    }
  };

  useEffect(() => {
    if (isOpen) fetchSyncedModels();
  }, [isOpen]);

  const fetchDisabledModels = async () => {
    try {
      const res = await fetch("/api/models/disabled");
      if (!res.ok) throw new Error(`Failed to fetch disabled models: ${res.status}`);
      const data = await res.json();
      setDisabledModels(data.disabled || {});
      return true;
    } catch (error) {
      console.error("Error fetching disabled models:", error);
      setDisabledModels({});
      return false;
    }
  };

  const fetchBlockedModels = async () => {
    try {
      const res = await fetch("/api/models/blocks");
      if (!res.ok) throw new Error(`Failed to fetch blocked models: ${res.status}`);
      const data = await res.json();
      setBlockedModels(data.blocked || {});
      return true;
    } catch (error) {
      console.error("Error fetching blocked models:", error);
      setBlockedModels({});
      return false;
    }
  };

  useEffect(() => {
    if (!isOpen) return undefined;
    let active = true;
    setRestrictionsLoaded(false);
    setRestrictionsFailed(false);
    Promise.all([fetchDisabledModels(), fetchBlockedModels()]).then((results) => {
      if (!active || !comboPicker) return;
      setRestrictionsFailed(results.some((loaded) => !loaded));
      setRestrictionsLoaded(true);
    });
    return () => { active = false; };
  }, [isOpen, comboPicker]);

  const fetchTestResults = async () => {
    try {
      const res = await fetch("/api/models/test-results");
      if (!res.ok) throw new Error(`Failed to fetch model test results: ${res.status}`);
      const data = await res.json();
      setTestResults(data.results || {});
    } catch (error) {
      console.error("Error fetching model test results:", error);
      setTestResults({});
    }
  };

  useEffect(() => {
    if (isOpen && comboPicker) fetchTestResults();
  }, [isOpen, comboPicker]);

  useEffect(() => {
    setVisibleLimit(50);
  }, [searchQuery, statusFilter, categoryFilter, providerFilter, freeOnly]);

  const allProviders = useMemo(() => ({ ...OAUTH_PROVIDERS, ...FREE_PROVIDERS, ...FREE_TIER_PROVIDERS, ...APIKEY_PROVIDERS }), []);

  // providerId → configured node name, so every group header shows the name the
  // user gave the custom provider rather than a generic label.
  const nodeNameMap = useMemo(() => buildNodeNameMap(providerNodes), [providerNodes]);

  // Group models by provider with priority order
  const groupedModels = useMemo(() => {
    const groups = {};

    // Kinds where the provider IS the model (no per-model selection needed)
    const PROVIDER_AS_MODEL_KINDS = new Set(["webSearch", "webFetch"]);
    // Kinds that map directly to model.type field
    const TYPED_KINDS = new Set(["image", "tts", "stt", "embedding", "imageToText"]);
    // For these kinds, providers without hardcoded models can still be picked (provider-as-model fallback)
    const ALLOW_PROVIDER_FALLBACK_KINDS = new Set(["tts", "image", "webFetch"]);

    // Filter a models[] array by kindFilter (keep only matching m.type)
    const filterByKind = (models) => {
      // No kindFilter → LLM context: keep only LLM models (no type or type === "llm")
      if (!kindFilter) return models.filter((m) => m.isPlaceholder || !m.type || m.type === "llm");
      if (!TYPED_KINDS.has(kindFilter)) return models;
      return models.filter((m) => m.isPlaceholder || m.type === kindFilter);
    };

    // Get all active provider IDs from connections (filtered by kindFilter if set)
    const activeConnectionIds = filteredActiveProviders
      .filter((provider) => provider.isActive !== false)
      .map((provider) => provider.provider);

    // No-auth providers: filter by kindFilter as well
    const noAuthIds = kindFilter
      ? NO_AUTH_PROVIDER_IDS.filter((id) => (AI_PROVIDERS[id]?.serviceKinds || ["llm"]).includes(kindFilter))
      : NO_AUTH_PROVIDER_IDS;

    // Only show connected providers (including both standard and custom)
    const providerIdsToShow = new Set([
      ...activeConnectionIds,  // Only connected providers
      ...noAuthIds,            // No-auth providers (kind-filtered)
    ]);

    // Sort by PROVIDER_ORDER
    const sortedProviderIds = [...providerIdsToShow].sort((a, b) => {
      const indexA = PROVIDER_ORDER.indexOf(a);
      const indexB = PROVIDER_ORDER.indexOf(b);
      return (indexA === -1 ? 999 : indexA) - (indexB === -1 ? 999 : indexB);
    });

    sortedProviderIds.forEach((providerId) => {
      const alias = getProviderAlias(providerId);
      const providerInfo = allProviders[providerId] || { name: providerId, color: "#666" };
      const isCustomProvider = isOpenAICompatibleProvider(providerId) || isAnthropicCompatibleProvider(providerId);
      const providerSyncedModels = syncedModels
        .filter((model) => (model.storageAlias || model.providerAlias) === alias)
        .map((model) => ({
          id: model.id,
          name: model.name || model.id,
          value: model.fullModel || `${alias}/${model.id}`,
          type: model.type || "llm",
          isCustom: true,
          isFree: !!model.isFree,
        }));

      // For provider-as-model kinds (webSearch/webFetch): emit a single entry where value === providerId
      if (kindFilter && PROVIDER_AS_MODEL_KINDS.has(kindFilter)) {
        groups[providerId] = {
          name: providerInfo.name,
          alias,
          color: providerInfo.color,
          models: [{ id: providerId, name: providerInfo.name, value: providerId }],
        };
        return;
      }

      if (providerInfo.passthroughModels) {
        const aliasModels = Object.entries(modelAliases)
          .filter(([, fullModel]) => fullModel.startsWith(`${alias}/`))
          .map(([aliasName, fullModel]) => ({
            id: fullModel.replace(`${alias}/`, ""),
            name: aliasName,
            value: fullModel,
          }));

        // For typed kinds, only include hardcoded typed models (aliases are typically LLM-only and lack type info)
        let combined = [...aliasModels, ...providerSyncedModels];
        if (kindFilter && TYPED_KINDS.has(kindFilter)) {
          combined = getModelsByProviderId(providerId)
            .filter((m) => m.type === kindFilter)
            .map((m) => ({ id: m.id, name: m.name, value: `${alias}/${m.id}`, type: m.type }));
          // Fallback: provider-as-model when no hardcoded models match (tts/image/webFetch only)
          if (combined.length === 0 && ALLOW_PROVIDER_FALLBACK_KINDS.has(kindFilter)) {
            const supports = (providerInfo.serviceKinds || ["llm"]).includes(kindFilter);
            if (supports) combined = [{ id: providerId, name: providerInfo.name, value: alias }];
          }
        }

        if (combined.length > 0) {
          // Custom provider names come from the node record ("Xkiro"), not the
          // generic type label or the node id.
          const displayName = getProviderDisplayName(providerId, {
            nodeNames: nodeNameMap,
            providerNodes,
          });

          groups[providerId] = {
            name: displayName,
            alias: alias,
            color: providerInfo.color,
            models: combined,
          };
        }
      } else if (isCustomProvider) {
        // Custom (openai/anthropic-compatible) providers are LLM-only — skip for typed media kinds
        if (kindFilter && TYPED_KINDS.has(kindFilter)) return;
        // Find connection object to get prefix synchronously without waiting for providerNodes fetch
        const connection = activeProviders.find(p => p.provider === providerId);
        const matchedNode = providerNodes.find(node => node.id === providerId);
        // The provider LABEL is always the configured name. The connection's own
        // name is a per-key label, not the provider name — using it here is what
        // made one key's alias appear as the provider title.
        const displayName = getProviderDisplayName(providerId, {
          nodeNames: nodeNameMap,
          node: matchedNode,
          connection,
        });
        const nodePrefix = connection?.providerSpecificData?.prefix || matchedNode?.prefix || providerId;

        // Aliases are stored using the raw providerId as key (e.g. "openai-compatible-chat-<uuid>/glm-4.7"),
        // so we must filter by providerId, not by the display prefix.
        const nodeModels = Object.entries(modelAliases)
          .filter(([, fullModel]) => fullModel.startsWith(`${providerId}/`))
          .map(([aliasName, fullModel]) => ({
            id: fullModel.replace(`${providerId}/`, ""),
            name: aliasName,
            value: `${nodePrefix}/${fullModel.replace(`${providerId}/`, "")}`,
          }));
        const syncedNodeModels = syncedModels
          .filter((model) => (model.storageAlias || model.providerAlias) === providerId)
          .map((model) => ({
            id: model.id,
            name: model.name || model.id,
            value: `${nodePrefix}/${model.id}`,
            type: model.type || "llm",
            isCustom: true,
            isFree: !!model.isFree,
          }));
        const customNodeModels = customModels
          .filter((model) => model.providerAlias === providerId)
          .map((model) => ({
            id: model.id,
            name: model.name || model.id,
            value: `${nodePrefix}/${model.id}`,
            type: model.type || "llm",
            isCustom: true,
          }));
        const modelById = new Map();
        [...nodeModels, ...syncedNodeModels, ...customNodeModels].forEach((model) => {
          if (!modelById.has(model.id)) modelById.set(model.id, model);
        });
        const allNodeModels = [...modelById.values()];

        // Always show compatible providers that are connected, even with no aliases.
        // When no aliases exist, show a placeholder so users know it's available.
        const modelsToShow = allNodeModels.length > 0 ? allNodeModels : [{
          id: `__placeholder__${providerId}`,
          name: `${nodePrefix}/model-id`,
          value: `${nodePrefix}/model-id`,
          isPlaceholder: true,
        }];

        groups[providerId] = {
          name: displayName,
          alias: nodePrefix,
          color: providerInfo.color,
          models: modelsToShow,
          isCustom: true,
          hasModels: allNodeModels.length > 0,
        };
      } else {
        const hardcodedModels = getModelsByProviderId(providerId);
        const hardcodedIds = new Set(hardcodedModels.map((m) => m.id));

        // Custom models: if no hardcoded models (e.g. openrouter), show all aliases for this provider
        // Otherwise only show aliases where aliasName === modelId ("Add Model" button pattern)
        const hasHardcoded = hardcodedModels.length > 0;
        const customAliasModels = Object.entries(modelAliases)
          .filter(([aliasName, fullModel]) =>
            fullModel.startsWith(`${alias}/`) &&
            (hasHardcoded ? aliasName === fullModel.replace(`${alias}/`, "") : true) &&
            !hardcodedIds.has(fullModel.replace(`${alias}/`, ""))
          )
          .map(([aliasName, fullModel]) => {
            const modelId = fullModel.replace(`${alias}/`, "");
            return { id: modelId, name: aliasName, value: fullModel, isCustom: true };
          });

        // Custom models registered via /api/models/custom (provider "Add Model" button)
        const customAliasIds = new Set(customAliasModels.map((m) => m.id));
        const customRegisteredModels = customModels
          .filter((m) => m.providerAlias === alias && !hardcodedIds.has(m.id) && !customAliasIds.has(m.id))
          .map((m) => ({ id: m.id, name: m.name || m.id, value: `${alias}/${m.id}`, isCustom: true }));

        const merged = [
          ...hardcodedModels.map((m) => ({ id: m.id, name: m.name, value: `${alias}/${m.id}`, type: m.type })),
          ...providerSyncedModels.filter((m) => !hardcodedIds.has(m.id)),
          ...customAliasModels,
          ...customRegisteredModels,
        ];
        // Dedupe by value (alias may equal hardcoded id, causing React key collision)
        const seen = new Set();
        let allModels = filterByKind(merged.filter((m) => {
          if (seen.has(m.value)) return false;
          seen.add(m.value);
          return true;
        }));

        // Provider-as-model fallback: providers that support the kind but have no hardcoded models
        // can still be picked (value = providerAlias). Skips embedding (always needs model).
        if (allModels.length === 0 && kindFilter && ALLOW_PROVIDER_FALLBACK_KINDS.has(kindFilter)) {
          const supports = (providerInfo.serviceKinds || ["llm"]).includes(kindFilter);
          if (supports) {
            allModels = [{ id: providerId, name: providerInfo.name, value: alias }];
          }
        }

        if (allModels.length > 0) {
          groups[providerId] = {
            name: providerInfo.name,
            alias: alias,
            color: providerInfo.color,
            models: allModels,
          };
        }
      }
    });

    // Filter out hidden (disabled endpoint) AND hard-blocked models per
    // provider (both keyed by storage alias OR providerId)
    Object.entries(groups).forEach(([providerId, group]) => {
      const aliasKey = getProviderAlias(providerId);
      const excludedIds = new Set([
        ...(disabledModels[aliasKey] || []),
        ...(disabledModels[providerId] || []),
        ...(blockedModels[aliasKey] || []),
        ...(blockedModels[providerId] || []),
      ]);
      if (excludedIds.size === 0) return;
      group.models = group.models.filter((m) => !excludedIds.has(m.id));
      if (group.models.length === 0) delete groups[providerId];
    });

    return groups;
  }, [filteredActiveProviders, modelAliases, allProviders, providerNodes, nodeNameMap, syncedModels, customModels, disabledModels, blockedModels, kindFilter, activeProviders]);

  const combosByName = useMemo(() => new Map(combos.map((combo) => [combo.name, combo])), [combos]);

  const comboMembersAllowed = (combo, visited = new Set()) => {
    if (comboPicker && (!restrictionsLoaded || restrictionsFailed)) return false;
    if (!combo || combo.name === currentComboName || visited.has(combo.name)) return false;
    const nextVisited = new Set(visited).add(combo.name);
    return (combo.models || []).length > 0 && combo.models.every((member) => {
      const nested = combosByName.get(member);
      if (nested) return comboMembersAllowed(nested, nextVisited);
      const { alias, id } = splitFullModel(member);
      return id
        && !isModelBlocked(alias, alias, id, blockedModels)
        && !isModelHidden(alias, alias, id, disabledModels);
    });
  };

  const comboMembersWorking = (combo, visited = new Set()) => {
    if (!combo || visited.has(combo.name)) return false;
    const nextVisited = new Set(visited).add(combo.name);
    return (combo.models || []).length > 0 && combo.models.every((member) => {
      const nested = combosByName.get(member);
      if (nested) return comboMembersWorking(nested, nextVisited);
      return getModelStatus(testResults[member]) === "working";
    });
  };

  const filteredCombos = useMemo(() => {
    if (kindFilter || (comboPicker && categoryFilter !== "all" && categoryFilter !== "chat")) return [];
    const query = searchQuery.trim().toLowerCase();
    return combos.filter((combo) =>
      combo.name !== currentComboName
      && (!query || combo.name.toLowerCase().includes(query))
      && (!comboPicker || comboMembersAllowed(combo))
      && (!comboPicker || statusFilter !== "working" || comboMembersWorking(combo))
    );
  }, [combos, searchQuery, kindFilter, comboPicker, categoryFilter, currentComboName, statusFilter, blockedModels, disabledModels, testResults, restrictionsLoaded, restrictionsFailed]);

  const sortModels = (models) => {
    const added = models.filter((model) => addedModelValues.includes(model.value)).sort((a, b) => a.name.localeCompare(b.name));
    const rest = models.filter((model) => !addedModelValues.includes(model.value)).sort((a, b) => a.name.localeCompare(b.name));
    return [...added, ...rest];
  };

  const query = searchQuery.trim().toLowerCase();
  const baseMatches = (providerId, group, model) => {
    if (comboPicker && (!restrictionsLoaded || restrictionsFailed)) return false;
    if (providerFilter !== "all" && providerFilter !== providerId) return false;
    if (isModelBlocked(providerId, group.alias, model.id, blockedModels)
      || isModelHidden(providerId, group.alias, model.id, disabledModels)) return false;
    if (comboPicker) {
      const status = getModelStatus(getModelTestRecord(providerId, group, model, testResults));
      if (statusFilter === "working" && status !== "working") return false;
      if (statusFilter === "active" && status === "error") return false;
      if (freeOnly && !isFreeModel(providerId, model)) return false;
    }
    if (query && !group.name.toLowerCase().includes(query)
      && !model.name.toLowerCase().includes(query)
      && !model.id.toLowerCase().includes(query)) return false;
    return true;
  };

  const categoryCounts = useMemo(() => {
    const counts = { all: 0 };
    Object.entries(groupedModels).forEach(([providerId, group]) => {
      group.models.forEach((model) => {
        if (!baseMatches(providerId, group, model)) return;
        const category = classifyModelCategory(model, AI_PROVIDERS[providerId] || {});
        counts[category] = (counts[category] || 0) + 1;
        counts.all += 1;
      });
    });
    return counts;
  }, [groupedModels, providerFilter, blockedModels, disabledModels, testResults, statusFilter, freeOnly, query, comboPicker, restrictionsLoaded, restrictionsFailed]);

  const filteredGroups = useMemo(() => {
    const filtered = {};
    Object.entries(groupedModels).forEach(([providerId, group]) => {
      const models = group.models.filter((model) =>
        baseMatches(providerId, group, model)
        && (!comboPicker || categoryFilter === "all" || classifyModelCategory(model, AI_PROVIDERS[providerId] || {}) === categoryFilter)
      );
      if (models.length > 0) filtered[providerId] = { ...group, models: sortModels(models) };
    });
    return filtered;
  }, [groupedModels, providerFilter, blockedModels, disabledModels, testResults, statusFilter, freeOnly, query, comboPicker, categoryFilter, addedModelValues, restrictionsLoaded, restrictionsFailed]);

  const totalFilteredModels = Object.values(filteredGroups).reduce((total, group) => total + group.models.length, 0);
  let remainingModels = comboPicker ? visibleLimit : Number.POSITIVE_INFINITY;
  const visibleGroups = Object.fromEntries(Object.entries(filteredGroups).flatMap(([providerId, group]) => {
    const models = group.models.slice(0, remainingModels);
    remainingModels -= models.length;
    return models.length > 0 ? [[providerId, { ...group, visibleModels: models }]] : [];
  }));

  const addAllWorking = (providerId, group) => {
    const working = group.models.filter((model) =>
      getModelStatus(getModelTestRecord(providerId, group, model, testResults)) === "working"
      && !isModelBlocked(providerId, group.alias, model.id, blockedModels)
      && !isModelHidden(providerId, group.alias, model.id, disabledModels)
      && (categoryFilter === "all" || classifyModelCategory(model, AI_PROVIDERS[providerId] || {}) === categoryFilter)
      && (!freeOnly || isFreeModel(providerId, model))
      && !addedModelValues.includes(model.value)
    );
    if (onSelectMany) onSelectMany(working);
    else working.forEach(onSelect);
  };

  const handleSelect = (model) => {
    const value = model?.value || model?.name || model;
    const isAdded = addedModelValues.includes(value);

    if (isAdded && onDeselect) {
      onDeselect(model);
    } else {
      onSelect(model);
    }

    if (closeOnSelect) {
      onClose();
      setSearchQuery("");
    }
  };

  return (
    <Modal
      isOpen={isOpen}
      onClose={() => {
        onClose();
        setSearchQuery("");
      }}
      title={title}
      size="md"
      className="p-4!"
      footer={null}
    >
      {/* Info bar */}
      <div className="flex items-center gap-2 mb-3 px-2.5 py-2 bg-primary/8 border border-primary/20 rounded-lg text-xs text-text-muted">
        <span className="material-symbols-outlined text-primary shrink-0" style={{ fontSize: "14px" }}>info</span>
        <span>Click to add, click again to remove. Changes are saved automatically.</span>
      </div>

      {comboPicker && (
        <div className="mb-3 space-y-2">
          <div className="flex flex-wrap items-center gap-1.5">
            {[
              ["working", "Working Only"],
              ["active", "All Active"],
            ].map(([value, label]) => (
              <button
                key={value}
                type="button"
                onClick={() => setStatusFilter(value)}
                className={`rounded-full border px-2.5 py-1 text-[11px] font-medium transition-colors ${statusFilter === value ? "border-primary bg-primary text-white" : "border-border bg-surface text-text-muted hover:border-primary/50"}`}
              >
                {label}
              </button>
            ))}
            <select
              value={providerFilter}
              onChange={(event) => setProviderFilter(event.target.value)}
              className="max-w-[170px] rounded-full border border-border bg-surface px-2.5 py-1 text-[11px] text-text-main"
              aria-label="Filter by provider"
            >
              <option value="all">All Connected</option>
              {Object.entries(groupedModels).map(([providerId, group]) => (
                <option key={providerId} value={providerId}>{group.name}</option>
              ))}
            </select>
            <button
              type="button"
              onClick={() => setFreeOnly((current) => !current)}
              aria-pressed={freeOnly}
              className={`rounded-full border px-2.5 py-1 text-[11px] font-medium transition-colors ${freeOnly ? "border-emerald-500 bg-emerald-500 text-white" : "border-border bg-surface text-text-muted hover:border-emerald-500/50"}`}
            >
              Free Only
            </button>
          </div>
          <div className="flex flex-wrap gap-1.5">
            {MODEL_CATEGORIES.map(([value, label]) => (
              <button
                key={value}
                type="button"
                onClick={() => setCategoryFilter(value)}
                className={`rounded-full border px-2.5 py-1 text-[11px] font-medium transition-colors ${categoryFilter === value ? "border-primary bg-primary/10 text-primary" : "border-border bg-surface text-text-muted hover:border-primary/50"}`}
              >
                {label}
                <span className="ml-1 opacity-70">{categoryCounts[value] || 0}</span>
              </button>
            ))}
          </div>
        </div>
      )}

      {/* Search - compact */}
      <div className="mb-3">
        <div className="relative">
          <span className="material-symbols-outlined absolute left-2.5 top-1/2 -translate-y-1/2 text-text-muted text-[16px]">
            search
          </span>
          <input
            type="text"
            placeholder="Search..."
            value={searchQuery}
            onChange={(e) => setSearchQuery(e.target.value)}
            className="w-full pl-8 pr-3 py-1.5 bg-surface border border-border rounded text-xs focus:outline-none focus:ring-1 focus:ring-primary/50"
          />
        </div>
      </div>

      {/* Models grouped by provider - compact */}
      <div
        className="max-h-[55vh] overflow-y-auto space-y-3"
        onScroll={(event) => {
          const element = event.currentTarget;
          if (element.scrollHeight - element.scrollTop - element.clientHeight < 120
            && visibleLimit < totalFilteredModels) {
            setVisibleLimit((limit) => Math.min(totalFilteredModels, limit + 50));
          }
        }}
      >
        {comboPicker && !restrictionsLoaded && (
          <p className="py-3 text-center text-xs text-text-muted">Checking disabled model restrictions...</p>
        )}
        {comboPicker && restrictionsLoaded && restrictionsFailed && (
          <p className="py-3 text-center text-xs text-red-500">Could not verify disabled models. Close and reopen this picker to retry.</p>
        )}
        {/* Combos section - always first */}
        {filteredCombos.length > 0 && (
          <div>
            <div className="flex items-center gap-1.5 mb-1.5 sticky top-0 bg-surface py-0.5">
              <span className="material-symbols-outlined text-primary text-[14px]">layers</span>
              <span className="text-xs font-medium text-primary">Combos</span>
              <span className="text-[10px] text-text-muted">({filteredCombos.length})</span>
            </div>
            <div className="flex flex-wrap gap-1.5">
              {filteredCombos.map((combo) => {
                const isSelected = selectedModel === combo.name;
                return (
                  <button
                    key={combo.id}
                    onClick={() => handleSelect({ id: combo.name, name: combo.name, value: combo.name })}
                    className={`
                      px-2 py-1 rounded-xl text-xs font-medium transition-all border hover:cursor-pointer flex items-center gap-1
                      ${isSelected
                        ? "bg-primary text-white border-primary"
                        : addedModelValues.includes(combo.name)
                          ? "bg-primary border-primary text-white hover:bg-primary-hover"
                          : "bg-surface border-border text-text-main hover:border-primary/50 hover:bg-primary/5"
                      }
                    `}
                  >
                    {addedModelValues.includes(combo.name) && (
                      <span className="material-symbols-outlined leading-none" style={{ fontSize: "10px" }}>check</span>
                    )}
                    {combo.name}
                  </button>
                );
              })}
            </div>
          </div>
        )}

        {/* Provider models */}
        {Object.entries(visibleGroups).map(([providerId, group]) => (
          <div key={providerId}>
            {/* Provider header */}
            <div className="flex items-center gap-1.5 mb-1.5 sticky top-0 bg-surface py-0.5">
              <ProviderIcon
                src={providerId === "codebuddy" || providerId === "cb" ? "/providers/codebuddy.svg" : `/providers/${providerId}.png`}
                alt={group.name}
                size={14}
                fallbackText={(group.name || providerId).slice(0, 2).toUpperCase()}
                fallbackColor={group.color}
              />
              <span className="text-xs font-medium text-primary">
                {group.name}
              </span>
              <span className="text-[10px] text-text-muted">
                ({group.models.length})
              </span>
              {comboPicker && (
                <button
                  type="button"
                  onClick={() => addAllWorking(providerId, group)}
                  className="ml-auto rounded-full border border-primary/30 px-2 py-0.5 text-[10px] font-medium text-primary hover:bg-primary/10"
                  title={`Add all working ${group.name} models`}
                >
                  + Add All Working
                </button>
              )}
            </div>

            <div className="flex flex-wrap gap-1.5">
              {group.visibleModels.map((model) => {
                const isSelected = selectedModel === model.value;
                const isPlaceholder = model.isPlaceholder;
                const testRecord = comboPicker ? getModelTestRecord(providerId, group, model, testResults) : null;
                const modelStatus = getModelStatus(testRecord);
                const free = comboPicker && isFreeModel(providerId, model);
                return (
                  <button
                    key={model.value}
                    onClick={() => handleSelect(model)}
                    title={isPlaceholder ? "Select to pre-fill, then edit model ID in the input" : undefined}
                    className={`
                      px-2 py-1 rounded-xl text-xs font-medium transition-all border hover:cursor-pointer
                      ${isPlaceholder
                        ? "border-dashed border-border text-text-muted hover:border-primary/50 hover:text-primary bg-surface italic"
                        : isSelected
                          ? "bg-primary text-white border-primary"
                          : addedModelValues.includes(model.value)
                            ? "bg-primary border-primary text-white hover:bg-primary-hover"
                            : "bg-surface border-border text-text-main hover:border-primary/50 hover:bg-primary/5"
                      }
                    `}
                  >
                    <span className="flex items-center gap-1">
                      {addedModelValues.includes(model.value) && !isPlaceholder && (
                        <span className="material-symbols-outlined leading-none" style={{ fontSize: "10px" }}>check</span>
                      )}
                      {isPlaceholder ? (
                        <>
                          <span className="material-symbols-outlined text-[11px]">edit</span>
                          {model.name}
                        </>
                      ) : model.isCustom ? (
                        <>
                          {model.name}
                          <span className="text-[9px] opacity-60 font-normal">custom</span>
                        </>
                      ) : (
                        model.name
                      )}
                      {comboPicker && (
                        <span className="ml-1 inline-flex items-center gap-1 border-l border-current/20 pl-1.5 text-[9px] font-normal opacity-80">
                          <span className={`size-1.5 rounded-full ${modelStatus === "working" ? "bg-emerald-500" : modelStatus === "error" ? "bg-red-500" : "bg-gray-400"}`} />
                          {modelStatus === "working"
                            ? (Number.isFinite(Number(testRecord?.latencyMs)) ? `${testRecord.latencyMs}ms` : "Working")
                            : modelStatus === "error" ? "Error" : "Untested"}
                          {free && <span className="rounded bg-emerald-500/15 px-1 text-emerald-600 dark:text-emerald-400">Free</span>}
                        </span>
                      )}
                    </span>
                  </button>
                );
              })}
            </div>
          </div>
        ))}

        {Object.keys(filteredGroups).length === 0 && filteredCombos.length === 0
          && (!comboPicker || (restrictionsLoaded && !restrictionsFailed)) && (
          <div className="text-center py-4 text-text-muted">
            <span className="material-symbols-outlined text-2xl mb-1 block">
              search_off
            </span>
            <p className="text-xs">No models found</p>
          </div>
        )}
        {comboPicker && totalFilteredModels > visibleLimit && (
          <button
            type="button"
            onClick={() => setVisibleLimit((limit) => limit + 50)}
            className="w-full rounded-lg border border-border py-2 text-xs font-medium text-primary hover:bg-primary/5"
          >
            Show more ({totalFilteredModels - visibleLimit} remaining)
          </button>
        )}
      </div>
    </Modal>
  );
}

ModelSelectModal.propTypes = {
  isOpen: PropTypes.bool.isRequired,
  onClose: PropTypes.func.isRequired,
  onSelect: PropTypes.func.isRequired,
  onDeselect: PropTypes.func,
  selectedModel: PropTypes.string,
  activeProviders: PropTypes.arrayOf(
    PropTypes.shape({
      provider: PropTypes.string.isRequired,
    })
  ),
  title: PropTypes.string,
  modelAliases: PropTypes.object,
  kindFilter: PropTypes.string,
  addedModelValues: PropTypes.arrayOf(PropTypes.string),
  closeOnSelect: PropTypes.bool,
  comboPicker: PropTypes.bool,
  currentComboName: PropTypes.string,
  onSelectMany: PropTypes.func,
};

