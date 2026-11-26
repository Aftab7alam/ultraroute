
import { useState, useMemo, useEffect } from "react";
import PropTypes from "prop-types";
import Modal from "./Modal";
import ProviderIcon from "./ProviderIcon";
import { AI_PROVIDERS, FREE_PROVIDERS, getProviderAlias } from "@/shared/constants/providers";
import { buildActiveModelCatalog } from "@/shared/utils/activeModelCatalog";
import { classifyModelCategory, splitFullModel, isModelBlocked, isModelHidden } from "@/shared/utils/modelEligibility";
import { getPricingForModel } from "@/shared/constants/pricing";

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
const TYPED_KINDS = new Set(["image", "tts", "stt", "embedding", "imageToText"]);
const PROVIDER_AS_MODEL_KINDS = new Set(["webSearch", "webFetch"]);
const PROVIDER_FALLBACK_KINDS = new Set(["tts", "image", "webFetch"]);

function getModelStatus(record) {
  if (record?.status === "passed" || record?.status === "ok") return "working";
  if (record?.status === "failed" || record?.status === "timeout" || record?.status === "error") return "error";
  return "untested";
}

function isFreeModel(providerId, model) {
  const providerAlias = getProviderAlias(providerId);
  const pricing = model.pricing || getPricingForModel(providerAlias, model.id);
  const knownZeroCost = pricing && Number(pricing.input) === 0 && Number(pricing.output) === 0;
  return !!model.isFree
    || !!knownZeroCost
    || !!FREE_PROVIDERS[providerId]?.noAuth
    || /\bfree\b|:free\b/i.test(`${model.id} ${model.name}`);
}

function readHiddenModelMap() {
  try {
    const stored = JSON.parse(localStorage.getItem("ultraroute.models.hidden") || "{}");
    return stored && typeof stored === "object" && !Array.isArray(stored) ? stored : {};
  } catch {
    return {};
  }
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
  const [searchQuery, setSearchQuery] = useState("");
  const [combos, setCombos] = useState([]);
  const [providerNodes, setProviderNodes] = useState([]);
  const [syncedModels, setSyncedModels] = useState([]);
  const [customModels, setCustomModels] = useState([]);
  const [disabledModels, setDisabledModels] = useState({});
  const [blockedModels, setBlockedModels] = useState({});
  const [hiddenModels, setHiddenModels] = useState(readHiddenModelMap);
  const [restrictionsLoaded, setRestrictionsLoaded] = useState(false);
  const [restrictionsFailed, setRestrictionsFailed] = useState(false);
  const [testResults, setTestResults] = useState({});
  const [statusFilter, setStatusFilter] = useState("working");
  const [categoryFilter, setCategoryFilter] = useState("chat");
  const [providerFilter, setProviderFilter] = useState("connected");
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
    setHiddenModels(readHiddenModelMap());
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

  const activeCatalog = useMemo(() => buildActiveModelCatalog({
    connections: activeProviders,
    providerNodes,
    customModels,
    syncedModels,
    modelAliases,
    testResults,
    hiddenMap: hiddenModels,
    disabledMap: disabledModels,
    blocksMap: blockedModels,
  }), [activeProviders, providerNodes, customModels, syncedModels, modelAliases, testResults, hiddenModels, disabledModels, blockedModels]);

  const groupedModels = useMemo(() => {
    let models = activeCatalog;
    if (!comboPicker && !kindFilter) {
      models = models.filter((model) => model.kind === "llm");
    } else if (kindFilter && TYPED_KINDS.has(kindFilter)) {
      models = models.filter((model) => model.kind === kindFilter);
    } else if (kindFilter && PROVIDER_AS_MODEL_KINDS.has(kindFilter)) {
      const providers = new Map();
      activeCatalog.forEach((model) => {
        const provider = AI_PROVIDERS[model.providerId];
        if (!model.hasConnection || !(provider?.serviceKinds || ["llm"]).includes(kindFilter)) return;
        if (!providers.has(model.providerKey)) providers.set(model.providerKey, {
          ...model,
          id: model.providerId,
          name: model.providerName,
          value: model.providerAlias,
          fullModel: model.providerAlias,
          category: "search",
        });
      });
      models = [...providers.values()];
    }

    if (kindFilter && PROVIDER_FALLBACK_KINDS.has(kindFilter) && models.length === 0) {
      const providers = new Map();
      activeCatalog.forEach((model) => {
        const provider = AI_PROVIDERS[model.providerId];
        if (!model.hasConnection || !(provider?.serviceKinds || ["llm"]).includes(kindFilter)) return;
        if (!providers.has(model.providerKey)) providers.set(model.providerKey, {
          ...model,
          id: model.providerId,
          name: model.providerName,
          value: model.providerAlias,
          fullModel: model.providerAlias,
          category: kindFilter,
        });
      });
      models = [...providers.values()];
    }

    const groups = {};
    for (const model of models) {
      if (model.hidden || model.disabled || model.blocked) continue;
      const group = groups[model.providerKey] || {
        providerKey: model.providerKey,
        providerId: model.providerId,
        name: model.providerName,
        alias: model.providerAlias,
        color: AI_PROVIDERS[model.providerId]?.color || "#666",
        models: [],
      };
      group.models.push(model);
      groups[model.providerKey] = group;
    }
    return groups;
  }, [activeCatalog, comboPicker, kindFilter]);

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
        && !isModelHidden(alias, alias, id, disabledModels)
        && !isModelHidden(alias, alias, id, hiddenModels);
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
  }, [combos, searchQuery, kindFilter, comboPicker, categoryFilter, currentComboName, statusFilter, blockedModels, disabledModels, hiddenModels, testResults, restrictionsLoaded, restrictionsFailed]);

  const sortModels = (models) => {
    const added = models.filter((model) => addedModelValues.includes(model.value)).sort((a, b) => a.name.localeCompare(b.name));
    const rest = models.filter((model) => !addedModelValues.includes(model.value)).sort((a, b) => a.name.localeCompare(b.name));
    return [...added, ...rest];
  };

  const query = searchQuery.trim().toLowerCase();
  const baseMatches = (providerKey, group, model, includeProviderFilter = true) => {
    if (comboPicker && (!restrictionsLoaded || restrictionsFailed)) return false;
    if (includeProviderFilter) {
      if (providerFilter === "connected" && !model.hasConnection) return false;
      if (providerFilter !== "connected" && providerFilter !== "all" && providerFilter !== providerKey) return false;
    }
    if (model.blocked || model.disabled || model.hidden
      || isModelBlocked(model.providerId, model.providerAlias, model.id, blockedModels)
      || isModelHidden(model.providerId, model.providerAlias, model.id, disabledModels)
      || isModelHidden(model.providerId, model.providerAlias, model.id, hiddenModels)) return false;
    if (comboPicker) {
      if (statusFilter === "working" && model.testStatus !== "passed") return false;
      if (freeOnly && !isFreeModel(model.providerId, model)) return false;
    }
    if (query && !group.name.toLowerCase().includes(query)
      && !model.name.toLowerCase().includes(query)
      && !model.id.toLowerCase().includes(query)
      && !model.fullModel.toLowerCase().includes(query)) return false;
    return true;
  };

  const categoryCounts = useMemo(() => {
    const counts = { all: 0 };
    Object.entries(groupedModels).forEach(([providerKey, group]) => {
      group.models.forEach((model) => {
        if (!baseMatches(providerKey, group, model)) return;
        const category = model.category || classifyModelCategory(model, AI_PROVIDERS[model.providerId] || {});
        counts[category] = (counts[category] || 0) + 1;
        counts.all += 1;
      });
    });
    return counts;
  }, [groupedModels, providerFilter, blockedModels, disabledModels, hiddenModels, testResults, statusFilter, freeOnly, query, comboPicker, restrictionsLoaded, restrictionsFailed]);

  const providerCounts = useMemo(() => {
    const counts = new Map();
    Object.entries(groupedModels).forEach(([providerKey, group]) => {
      const count = group.models.filter((model) => baseMatches(providerKey, group, model, false)).length;
      counts.set(providerKey, { name: group.name, count, hasConnection: group.models.some((model) => model.hasConnection) });
    });
    const allProviders = [...counts.values()].reduce((total, item) => total + item.count, 0);
    const connected = [...counts.entries()]
      .filter(([, item]) => item.hasConnection)
      .reduce((total, [, item]) => total + item.count, 0);
    return { counts, allProviders, connected };
  }, [groupedModels, blockedModels, disabledModels, hiddenModels, statusFilter, freeOnly, query, comboPicker, restrictionsLoaded, restrictionsFailed]);

  const filteredGroups = useMemo(() => {
    const filtered = {};
    Object.entries(groupedModels).forEach(([providerKey, group]) => {
      const models = group.models.filter((model) =>
        baseMatches(providerKey, group, model)
        && (!comboPicker || categoryFilter === "all" || model.category === categoryFilter)
      );
      if (models.length > 0) filtered[providerKey] = { ...group, models: sortModels(models) };
    });
    return filtered;
  }, [groupedModels, providerFilter, blockedModels, disabledModels, hiddenModels, testResults, statusFilter, freeOnly, query, comboPicker, categoryFilter, addedModelValues, restrictionsLoaded, restrictionsFailed]);

  const totalFilteredModels = Object.values(filteredGroups).reduce((total, group) => total + group.models.length, 0);
  let remainingModels = comboPicker ? visibleLimit : Number.POSITIVE_INFINITY;
  const visibleGroups = Object.fromEntries(Object.entries(filteredGroups).flatMap(([providerId, group]) => {
    const models = group.models.slice(0, remainingModels);
    remainingModels -= models.length;
    return models.length > 0 ? [[providerId, { ...group, visibleModels: models }]] : [];
  }));

  const addAllWorking = (providerKey, group) => {
    const working = group.models.filter((model) =>
      model.testStatus === "passed"
      && (providerFilter !== "connected" || model.hasConnection)
      && !model.blocked && !model.disabled && !model.hidden
      && (providerFilter === "all" || providerFilter === "connected" || model.providerKey === providerFilter)
      && (categoryFilter === "all" || model.category === categoryFilter)
      && (!freeOnly || isFreeModel(model.providerId, model))
      && (!query || `${model.providerName} ${model.fullModel} ${model.name}`.toLowerCase().includes(query))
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
              <option value="connected">All Connected ({providerCounts.connected})</option>
              <option value="all">All Providers ({providerCounts.allProviders})</option>
              {[...providerCounts.counts.entries()]
                .sort((a, b) => a[1].name.localeCompare(b[1].name))
                .map(([providerKey, provider]) => (
                  <option key={providerKey} value={providerKey}>{provider.name} ({provider.count})</option>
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
        {Object.entries(visibleGroups).map(([providerKey, group]) => (
          <div key={providerKey}>
            {/* Provider header */}
            <div className="flex items-center gap-1.5 mb-1.5 sticky top-0 bg-surface py-0.5">
              <ProviderIcon
                src={group.providerId === "codebuddy" || group.providerId === "cb" ? "/providers/codebuddy.svg" : `/providers/${group.providerId}.png`}
                alt={group.name}
                size={14}
                fallbackText={(group.name || group.providerId).slice(0, 2).toUpperCase()}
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
                  onClick={() => addAllWorking(providerKey, group)}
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
                const testRecord = comboPicker ? model.testRecord : null;
                const modelStatus = getModelStatus(testRecord);
                const free = comboPicker && isFreeModel(model.providerId, model);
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

