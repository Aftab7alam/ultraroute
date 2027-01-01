
import { useState, useCallback, useEffect, useRef } from "react";
import PropTypes from "prop-types";
import { Link } from "react-router-dom";
import { Card } from "@/shared/components";
import { getModelsByProviderId } from "@/shared/constants/models";
import { cachedJson, invalidateCache } from "@/shared/utils/cachedJson";
import { getProviderAlias } from "@/shared/constants/providers";
import { useCopyToClipboard } from "@/shared/hooks/useCopyToClipboard";
import AddCustomModelModal, { ALL_MODEL_KINDS } from "@/pages/providers/[id]/AddCustomModelModal";
import ModelBatchTest from "./ModelBatchTest";

const KIND_BADGES = {
  image: { label: "IMAGE", cls: "text-purple-400 bg-purple-500/10" },
  video: { label: "VIDEO", cls: "text-orange-400 bg-orange-500/10" },
  tts: { label: "TTS", cls: "text-emerald-400 bg-emerald-500/10" },
  stt: { label: "STT", cls: "text-cyan-400 bg-cyan-500/10" },
  embedding: { label: "EMBED", cls: "text-indigo-400 bg-indigo-500/10" },
  search: { label: "SEARCH", cls: "text-amber-400 bg-amber-500/10" },
  imagetotext: { label: "VISION", cls: "text-pink-400 bg-pink-500/10" },
};

function toTesterKind(kind) {
  const k = String(kind || "llm").toLowerCase();
  if (k === "imagetotext" || k === "vision") return "imageToText";
  if (k === "chat") return "llm";
  return k;
}

// ── ModelRow ───────────────────────────────────────────────────
export function ModelRow({ model, fullModel, copied, onCopy, testStatus, isCustom, isFree, onDeleteAlias, onTest, isTesting }) {
  const borderColor = testStatus === "ok" ? "border-green-500/40" : testStatus === "error" ? "border-red-500/40" : "border-border";
  const iconColor = testStatus === "ok" ? "#22c55e" : testStatus === "error" ? "#ef4444" : undefined;
  const icon = testStatus === "ok" ? "check_circle" : testStatus === "error" ? "cancel" : isTesting ? "progress_activity" : "smart_toy";
  const kindKey = String(model?.type || "llm").toLowerCase();
  const kindBadge = KIND_BADGES[kindKey] || null;
  const testerHref = `/dashboard/model-tester?model=${encodeURIComponent(fullModel)}&kind=${encodeURIComponent(toTesterKind(kindKey))}`;

  return (
    <div className={`group w-full min-w-0 px-3 py-2 rounded-lg border ${borderColor} hover:bg-sidebar/50`}>
      <div className="flex min-w-0 items-center gap-2">
        <span className="material-symbols-outlined shrink-0 text-base" style={iconColor ? { color: iconColor } : isTesting ? { animation: "spin 1s linear infinite" } : undefined}>
          {icon}
        </span>
        <div className="flex min-w-0 flex-1 flex-col gap-1">
          <div className="flex min-w-0 items-center gap-1.5">
            <code className="min-w-0 flex-1 truncate text-xs text-text-muted font-mono bg-sidebar px-1.5 py-0.5 rounded" title={fullModel}>
              {fullModel}
            </code>
            {kindBadge && (
              <span className={`shrink-0 text-[9px] font-bold px-1.5 py-0.5 rounded ${kindBadge.cls}`}>{kindBadge.label}</span>
            )}
            {isFree && <span className="shrink-0 text-[10px] font-bold text-green-500 bg-green-500/10 px-1.5 py-0.5 rounded">FREE</span>}
          </div>
          {model.name && <span className="text-[9px] text-text-muted/70 italic pl-1 truncate">{model.name}</span>}
        </div>
        <div className="flex shrink-0 items-center gap-0.5">
          {onTest && (
            <button
              onClick={onTest}
              disabled={isTesting}
              title={isTesting ? "Testing..." : "Quick health check"}
              className={`p-1 hover:bg-sidebar rounded text-text-muted hover:text-primary transition-opacity ${isTesting ? "opacity-100" : "opacity-80 sm:group-hover:opacity-100"}`}
            >
              <span className="material-symbols-outlined text-sm" style={isTesting ? { animation: "spin 1s linear infinite" } : undefined}>
                {isTesting ? "progress_activity" : "science"}
              </span>
            </button>
          )}
          <Link
            to={testerHref}
            title="Test in Model Tester"
            className="p-1 hover:bg-sidebar rounded text-text-muted hover:text-primary transition-colors"
          >
            <span className="material-symbols-outlined text-sm">biotech</span>
          </Link>
          <button
            onClick={() => onCopy(fullModel, `model-${model.id}`)}
            title={copied === `model-${model.id}` ? "Copied!" : "Copy"}
            className="p-1 hover:bg-sidebar rounded text-text-muted hover:text-primary"
          >
            <span className="material-symbols-outlined text-sm">{copied === `model-${model.id}` ? "check" : "content_copy"}</span>
          </button>
          {isCustom && (
            <button onClick={onDeleteAlias} className="p-1 hover:bg-red-500/10 rounded text-text-muted hover:text-red-500 transition-colors" title="Remove custom model">
              <span className="material-symbols-outlined text-sm">close</span>
            </button>
          )}
        </div>
      </div>
    </div>
  );
}

ModelRow.propTypes = {
  model: PropTypes.shape({
    id: PropTypes.string.isRequired,
    name: PropTypes.string,
    type: PropTypes.string,
  }).isRequired,
  fullModel: PropTypes.string.isRequired,
  copied: PropTypes.string,
  onCopy: PropTypes.func.isRequired,
  testStatus: PropTypes.oneOf(["ok", "error", "testing"]),
  isCustom: PropTypes.bool,
  isFree: PropTypes.bool,
  onDeleteAlias: PropTypes.func,
  onTest: PropTypes.func,
  isTesting: PropTypes.bool,
};

// ── ModelsCard ─────────────────────────────────────────────────
// Self-contained card: shows models for a provider, filtered by optional `kindFilter`.
// kindFilter: if provided, only shows models with matching type/kinds field.
export default function ModelsCard({ providerId, kindFilter, providerAliasOverride }) {
  const { copied, copy } = useCopyToClipboard();
  const [modelAliases, setModelAliases] = useState({});
  const [customModels, setCustomModels] = useState([]);
  const [modelTestResults, setModelTestResults] = useState({});
  const [testingModelIds, setTestingModelIds] = useState([]);
  const inflightTestRef = useRef(null);
  if (inflightTestRef.current === null) inflightTestRef.current = new Set();
  const [batchTestingIds, setBatchTestingIds] = useState([]);
  const [testError, setTestError] = useState("");
  const [showAddCustomModel, setShowAddCustomModel] = useState(false);
  const [connections, setConnections] = useState([]);

  const providerAlias = providerAliasOverride || getProviderAlias(providerId);
  const effectiveType = kindFilter || "llm";

  const fetchData = useCallback(async () => {
    try {
      const [aliasRes, connRes, customRes] = await Promise.all([
        cachedJson("/api/models/alias"),
        cachedJson("/api/providers"),
        cachedJson("/api/models/custom"),
      ]);
      const aliasData = aliasRes.data || {};
      const connData = connRes.data || {};
      const customData = customRes.data || {};
      if (aliasRes.ok) setModelAliases(aliasData.aliases || {});
      if (connRes.ok) setConnections((connData.connections || []).filter((c) => c.provider === providerId));
      if (customRes.ok) setCustomModels(customData.models || []);
    } catch (e) { console.log("ModelsCard fetch error:", e); }
  }, [providerId]);

  useEffect(() => { fetchData(); }, [fetchData]);

  // Load last persisted batch results (survive reloads)
  useEffect(() => {
    let cancelled = false;
    (async () => {
      try {
        const res = await cachedJson(`/api/models/test-results?providerAlias=${encodeURIComponent(providerAlias)}`);
        if (!res.ok || cancelled) return;
        const data = res.data || {};
        const mapped = {};
        for (const [fullModel, r] of Object.entries(data.results || {})) {
          const id = fullModel.includes("/") ? fullModel.split("/").pop() : fullModel;
          if (r?.status === "passed") mapped[id] = "ok";
          else if (r?.status === "failed" || r?.status === "timeout") mapped[id] = "error";
        }
        if (!cancelled) setModelTestResults((prev) => ({ ...mapped, ...prev }));
      } catch { /* ignore */ }
    })();
    return () => { cancelled = true; };
  }, [providerAlias]);

  const handleSetAlias = async (modelId, alias) => {
    const fullModel = `${providerAlias}/${modelId}`;
    try {
      const res = await fetch("/api/models/alias", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ model: fullModel, alias }),
      });
      if (res.ok) { invalidateCache("/api/models/alias"); await fetchData(); }
    } catch (e) { console.log("set alias error:", e); }
  };

  const handleDeleteAlias = async (alias) => {
    try {
      const res = await fetch(`/api/models/alias?alias=${encodeURIComponent(alias)}`, { method: "DELETE" });
      if (res.ok) { invalidateCache("/api/models/alias"); await fetchData(); }
    } catch (e) { console.log("delete alias error:", e); }
  };

  const handleAddCustomModel = async (modelId, modelKind, modelName) => {
    const res = await fetch("/api/models/custom", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        providerAlias,
        id: modelId,
        type: modelKind || effectiveType,
        name: modelName || modelId,
      }),
    });
    const data = await res.json().catch(() => ({}));
    if (!res.ok) throw new Error(data.error || "Failed to add custom model");
    invalidateCache("/api/models/custom");
    await fetchData();
    window.dispatchEvent(new CustomEvent("customModelChanged"));
  };

  const handleDeleteCustomModel = async (modelId, modelKind) => {
    try {
      const params = new URLSearchParams({ providerAlias, id: modelId, type: modelKind || effectiveType });
      const res = await fetch(`/api/models/custom?${params}`, { method: "DELETE" });
      if (res.ok) {
        invalidateCache("/api/models/custom");
        await fetchData();
        window.dispatchEvent(new CustomEvent("customModelChanged"));
      }
    } catch (e) { console.log("delete custom model error:", e); }
  };

  const handleBatchResult = useCallback((fullModelId, status) => {
    const prefix = `${providerAlias}/`;
    const modelId = fullModelId.startsWith(prefix)
      ? fullModelId.slice(prefix.length)
      : fullModelId;
    if (status === "testing") {
      setBatchTestingIds((prev) => (prev.includes(modelId) ? prev : [...prev, modelId]));
      return;
    }
    setBatchTestingIds((prev) => prev.filter((id) => id !== modelId));
    setModelTestResults((prev) => ({ ...prev, [modelId]: status }));
  }, [providerAlias]);

  const handleTestModel = async (modelId, modelKind) => {
    if (inflightTestRef.current.has(modelId)) return;
    inflightTestRef.current.add(modelId);
    setTestingModelIds((prev) => (prev.includes(modelId) ? prev : [...prev, modelId]));
    try {
      const res = await fetch("/api/models/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ model: `${providerAlias}/${modelId}`, kind: modelKind || effectiveType }),
      });
      const data = await res.json();
      setModelTestResults((prev) => ({ ...prev, [modelId]: data.ok ? "ok" : "error" }));
      setTestError(data.ok ? "" : (data.error || "Model not reachable"));
    } catch {
      setModelTestResults((prev) => ({ ...prev, [modelId]: "error" }));
      setTestError("Network error");
    } finally {
      inflightTestRef.current.delete(modelId);
      setTestingModelIds((prev) => prev.filter((id) => id !== modelId));
    }
  };

  // Built-in models — filter by kindFilter if provided
  const allBuiltIn = getModelsByProviderId(providerId);
  const builtInModels = kindFilter
    ? allBuiltIn.filter((m) => {
        if (m.kinds) return m.kinds.includes(kindFilter);
        return (m.type || "llm") === kindFilter;
      })
    : allBuiltIn;

  // Custom models for this provider (filtered by kindFilter when set)
  const myCustomModels = customModels.filter(
    (m) => m.providerAlias === providerAlias
      && (!kindFilter || (m.type || "llm") === kindFilter)
      && !builtInModels.some((b) => b.id === m.id)
  );

  const displayModels = builtInModels;
  const batchModels = [
    ...displayModels.map((m) => ({ id: m.id, fullModel: `${providerAlias}/${m.id}`, kind: m.type || effectiveType, isFree: !!m.isFree })),
    ...myCustomModels.map((m) => ({ id: m.id, fullModel: `${providerAlias}/${m.id}`, kind: m.type || effectiveType, isFree: false })),
  ];

  return (
    <>
      <Card>
        <div className="flex items-center justify-between mb-4">
          <h2 className="text-lg font-semibold">Models{kindFilter ? ` — ${kindFilter.toUpperCase()}` : ""}</h2>
        </div>
        {testError && <p className="text-xs text-red-500 mb-3 break-words">{testError}</p>}

        <ModelBatchTest
          models={batchModels}
          disabled={connections.length === 0}
          testResults={modelTestResults}
          onResult={handleBatchResult}
          onActiveModelsChange={(activeFullIds) => {
            const prefix = `${providerAlias}/`;
            setBatchTestingIds((activeFullIds || []).map((fid) => (
              typeof fid === "string" && fid.startsWith(prefix) ? fid.slice(prefix.length) : fid
            )));
          }}
          onBatchEnd={() => setBatchTestingIds([])}
        />

        <div className="grid grid-cols-1 md:grid-cols-2 xl:grid-cols-3 gap-3">
          {displayModels.map((model) => {
            const fullModel = `${providerAlias}/${model.id}`;
            const existingAlias = Object.entries(modelAliases).find(([, m]) => m === fullModel)?.[0];
            return (
              <ModelRow
                key={model.id}
                model={model}
                fullModel={`${providerAlias}/${model.id}`}
                alias={existingAlias}
                copied={copied}
                onCopy={copy}
                onSetAlias={(alias) => handleSetAlias(model.id, alias)}
                onDeleteAlias={() => handleDeleteAlias(existingAlias)}
                testStatus={modelTestResults[model.id]}
                onTest={connections.length > 0 ? () => handleTestModel(model.id, model.type || effectiveType) : undefined}
                isTesting={testingModelIds.includes(model.id) || batchTestingIds.includes(model.id)}
                isFree={model.isFree}
              />
            );
          })}

          {myCustomModels.map((model) => (
            <ModelRow
              key={`${model.id}-${model.type}`}
              model={{ id: model.id, name: model.name, type: model.type || effectiveType }}
              fullModel={`${providerAlias}/${model.id}`}
              copied={copied}
              onCopy={copy}
              onSetAlias={() => {}}
              onDeleteAlias={() => handleDeleteCustomModel(model.id, model.type)}
              testStatus={modelTestResults[model.id]}
              onTest={connections.length > 0 ? () => handleTestModel(model.id, model.type || effectiveType) : undefined}
              isTesting={testingModelIds.includes(model.id) || batchTestingIds.includes(model.id)}
              isCustom
            />
          ))}

          <button
            onClick={() => setShowAddCustomModel(true)}
            className="flex w-full items-center justify-center gap-1.5 px-3 py-2 rounded-lg border border-dashed border-primary/40 text-xs text-primary hover:border-primary hover:bg-primary/5 transition-colors"
          >
            <span className="material-symbols-outlined text-sm">add</span>
            Add Model
          </button>
        </div>
      </Card>

      <AddCustomModelModal
        isOpen={showAddCustomModel}
        providerAlias={providerAlias}
        providerDisplayAlias={providerAlias}
        allowedKinds={kindFilter ? [kindFilter, ...ALL_MODEL_KINDS.filter((k) => k !== kindFilter)] : ALL_MODEL_KINDS}
        defaultKindOverride={kindFilter || undefined}
        onSave={async (modelId, modelKind, modelName) => {
          await handleAddCustomModel(modelId, modelKind, modelName);
          setShowAddCustomModel(false);
        }}
        onClose={() => setShowAddCustomModel(false)}
      />
    </>
  );
}

ModelsCard.propTypes = {
  providerId: PropTypes.string.isRequired,
  kindFilter: PropTypes.string,
  providerAliasOverride: PropTypes.string,
};
