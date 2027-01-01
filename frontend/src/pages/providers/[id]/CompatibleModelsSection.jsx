import { useState, useRef, useMemo } from "react";
import PropTypes from "prop-types";
import { Link } from "react-router-dom";
import { Button } from "@/shared/components";
import { classifyModelCategory } from "@/shared/utils/modelEligibility";
import { classifyModelTestState } from "@/shared/utils/modelTestStatus";
import ModelBatchTest from "@/pages/providers/components/ModelBatchTest";
import AddCustomModelModal, { ALL_MODEL_KINDS, KIND_LABELS } from "./AddCustomModelModal";

const KIND_BADGE_MAP = {
  image: { label: "IMAGE", cls: "text-purple-400 bg-purple-500/10" },
  video: { label: "VIDEO", cls: "text-orange-400 bg-orange-500/10" },
  tts: { label: "TTS", cls: "text-emerald-400 bg-emerald-500/10" },
  stt: { label: "STT", cls: "text-cyan-400 bg-cyan-500/10" },
  embedding: { label: "EMBED", cls: "text-indigo-400 bg-indigo-500/10" },
  search: { label: "SEARCH", cls: "text-amber-400 bg-amber-500/10" },
  imagetotext: { label: "VISION", cls: "text-pink-400 bg-pink-500/10" },
};

function toProbeKind(kind) {
  const k = String(kind || "llm").toLowerCase();
  if (k === "chat") return "llm";
  return k;
}

function toTesterKind(kind) {
  const k = String(kind || "llm").toLowerCase();
  if (k === "imagetotext" || k === "vision") return "imageToText";
  if (k === "chat") return "llm";
  return k;
}

function CompatibleModelRow({ modelId, fullModel, kind, copied, onCopy, onDeleteAlias, onTest, testStatus, testDetail, isTesting, isSynced }) {
  const semantic = classifyModelTestState(testDetail || testStatus, { isTesting: Boolean(isTesting) });
  const badge = KIND_BADGE_MAP[String(kind || "llm").toLowerCase()] || null;
  const testerHref = `/dashboard/model-tester?model=${encodeURIComponent(fullModel)}&kind=${encodeURIComponent(toTesterKind(kind))}`;
  const inlineError = (semantic.isConfirmedFailure || semantic.isAuthQuota || semantic.isInconclusive)
    ? (testDetail?.errorMessage || testDetail?.verdictNote || "")
    : "";
  const canRetry = !isTesting && onTest && (semantic.isConfirmedFailure || semantic.isAuthQuota || semantic.isInconclusive);

  return (
    <div className={`w-full min-w-0 flex items-center gap-2.5 p-3 rounded-lg border ${semantic.borderClass} hover:bg-sidebar/50`}>
      <span
        className={`material-symbols-outlined shrink-0 text-base ${semantic.semanticState === "untested" && !isTesting ? "text-text-muted" : semantic.textClass} ${semantic.isSpinning ? "motion-safe:animate-spin" : ""}`}
        aria-label={semantic.ariaLabel}
        title={semantic.ariaLabel}
      >
        {semantic.semanticState === "untested" && !isTesting ? "smart_toy" : semantic.icon}
      </span>
      <div className="flex-1 min-w-0">
        <div className="flex items-center gap-1.5 min-w-0">
          <p className="text-sm font-medium truncate" title={modelId}>{modelId}</p>
          {semantic.semanticState !== "untested" && (
            <span className={`shrink-0 text-[9px] font-semibold px-1.5 py-0.5 rounded ${semantic.bgClass} ${semantic.textClass}`}>
              {semantic.label}
            </span>
          )}
          {badge && (
            <span className={`shrink-0 text-[9px] font-bold px-1.5 py-0.5 rounded ${badge.cls}`}>
              {badge.label}
            </span>
          )}
          {isSynced && (
            <span className="shrink-0 text-[10px] uppercase tracking-wider text-text-muted/70 bg-sidebar px-1.5 py-0.5 rounded-full">
              synced
            </span>
          )}
        </div>
        <div className="flex items-center gap-1 mt-1 min-w-0">
          <code className="min-w-0 truncate text-xs text-text-muted font-mono bg-sidebar px-1.5 py-0.5 rounded" title={fullModel}>
            {fullModel}
          </code>
          <button
            onClick={() => onCopy(fullModel, `model-${modelId}`)}
            title={copied === `model-${modelId}` ? "Copied!" : "Copy"}
            className="shrink-0 p-1 hover:bg-sidebar rounded text-text-muted hover:text-primary"
          >
            <span className="material-symbols-outlined text-sm">
              {copied === `model-${modelId}` ? "check" : "content_copy"}
            </span>
          </button>
          {onTest && (
            <button
              onClick={onTest}
              disabled={isTesting}
              title={isTesting ? "Testing..." : `Test (${KIND_LABELS[kind]?.label || kind})`}
              className={`shrink-0 p-1 hover:bg-sidebar rounded transition-colors ${isTesting ? "text-blue-500" : "text-text-muted hover:text-primary"}`}
            >
              <span className={`material-symbols-outlined text-sm ${isTesting ? "motion-safe:animate-spin" : ""}`}>
                {isTesting ? "progress_activity" : "science"}
              </span>
            </button>
          )}
          <Link
            to={testerHref}
            title="Test in Model Tester"
            className="shrink-0 p-1 hover:bg-sidebar rounded text-text-muted hover:text-primary transition-colors"
          >
            <span className="material-symbols-outlined text-sm">biotech</span>
          </Link>
        </div>
        {inlineError && (
          <div className="mt-1 flex items-center gap-2 min-w-0">
            <span className={`truncate text-[10px] ${semantic.textClass}`} title={inlineError}>
              {inlineError}
            </span>
            {canRetry && (
              <button
                type="button"
                onClick={onTest}
                className="shrink-0 text-[10px] font-medium text-primary hover:underline"
              >
                Retry
              </button>
            )}
          </div>
        )}
      </div>
      <button
        onClick={onDeleteAlias}
        className="shrink-0 p-1 hover:bg-red-500/10 rounded text-red-500"
        title="Remove model"
      >
        <span className="material-symbols-outlined text-sm">delete</span>
      </button>
    </div>
  );
}

CompatibleModelRow.propTypes = {
  modelId: PropTypes.string.isRequired,
  fullModel: PropTypes.string.isRequired,
  kind: PropTypes.string,
  copied: PropTypes.string,
  onCopy: PropTypes.func.isRequired,
  onDeleteAlias: PropTypes.func,
  onTest: PropTypes.func,
  testStatus: PropTypes.string,
  testDetail: PropTypes.object,
  isTesting: PropTypes.bool,
  isSynced: PropTypes.bool,
};

export default function CompatibleModelsSection({
  providerStorageAlias, providerDisplayAlias, modelAliases, customModels = [], copied, onCopy,
  onSetAlias, onDeleteAlias, onAddCustomModel, onDeleteCustomModel, connections, isAnthropic,
  syncedModels = [], testResults = {}, testDetails = {}, onTestModel, batchTestingIds = [],
  isFreeNoAuth = false,
}) {
  const [newModel, setNewModel] = useState("");
  const [newModelKind, setNewModelKind] = useState("llm");
  const [adding, setAdding] = useState(false);
  const [addError, setAddError] = useState("");
  const [showAddModal, setShowAddModal] = useState(false);
  const [testingModelIds, setTestingModelIds] = useState([]);
  const inflightTestRef = useRef(null);
  if (inflightTestRef.current === null) inflightTestRef.current = new Set();
  const [modelTestResults, setModelTestResults] = useState({});
  const [localTestDetails, setLocalTestDetails] = useState({});

  const statusFor = (modelId) =>
    testResults[`${providerStorageAlias}/${modelId}`]
    || testResults[modelId]
    || modelTestResults[modelId];
  const detailFor = (modelId) =>
    testDetails[`${providerStorageAlias}/${modelId}`]
    || testDetails[modelId]
    || localTestDetails[modelId]
    || null;
  const isTesting = (modelId) =>
    testingModelIds.includes(modelId) || batchTestingIds.includes(modelId);

  const handleTestModel = async (modelId, kind = "llm") => {
    const probeKind = toProbeKind(kind);
    if (typeof onTestModel === "function") {
      try {
        await onTestModel(modelId, probeKind);
      } catch {
        setModelTestResults((prev) => ({ ...prev, [modelId]: "error" }));
      }
      return;
    }
    if (inflightTestRef.current.has(modelId)) return;
    inflightTestRef.current.add(modelId);
    setTestingModelIds((prev) => (prev.includes(modelId) ? prev : [...prev, modelId]));
    try {
      const res = await fetch("/api/models/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ model: `${providerStorageAlias}/${modelId}`, kind: probeKind }),
      });
      const data = await res.json().catch(() => ({}));
      setModelTestResults((prev) => ({ ...prev, [modelId]: data.ok ? "ok" : "error" }));
      setLocalTestDetails((prev) => ({
        ...prev,
        [modelId]: {
          status: data.ok ? "passed" : "failed",
          errorCode: data.errorCode || null,
          statusCode: data.status ?? data.statusCode ?? null,
          errorMessage: data.ok ? null : (data.error || "Probe failed"),
        },
      }));
    } catch {
      setModelTestResults((prev) => ({ ...prev, [modelId]: "error" }));
      setLocalTestDetails((prev) => ({
        ...prev,
        [modelId]: { status: "failed", errorCode: "network_error", inconclusive: true, errorMessage: "Network error" },
      }));
    } finally {
      inflightTestRef.current.delete(modelId);
      setTestingModelIds((prev) => prev.filter((id) => id !== modelId));
    }
  };

  const allRows = useMemo(() => {
    const syncedMap = new Map(
      (syncedModels || []).filter((m) => m && m.id && !m.stale).map((m) => [m.id, m])
    );
    const customMap = new Map(
      (customModels || [])
        .filter((m) => m?.providerAlias === providerStorageAlias && m?.id)
        .map((m) => [m.id, m])
    );
    const aliasByModelId = new Map();
    for (const [alias, fullModel] of Object.entries(modelAliases || {})) {
      if (typeof fullModel === "string" && fullModel.startsWith(`${providerStorageAlias}/`)) {
        const modelId = fullModel.slice(`${providerStorageAlias}/`.length);
        if (!aliasByModelId.has(modelId)) aliasByModelId.set(modelId, alias);
      }
    }

    const combinedIds = new Set([...aliasByModelId.keys(), ...customMap.keys()]);
    const rows = [];
    for (const modelId of combinedIds) {
      const customEntry = customMap.get(modelId);
      const syncedEntry = syncedMap.get(modelId);
      const explicitType = customEntry?.type || syncedEntry?.type;
      const inferred = explicitType || classifyModelCategory({ id: modelId, type: explicitType });
      const kind = inferred === "chat" ? "llm" : inferred;
      rows.push({
        modelId,
        fullModel: `${providerDisplayAlias}/${modelId}`,
        alias: aliasByModelId.get(modelId) || null,
        kind,
        customType: customEntry?.type || null,
        isSynced: syncedMap.has(modelId),
      });
    }
    return rows;
  }, [modelAliases, customModels, syncedModels, providerStorageAlias, providerDisplayAlias]);

  const testableModels = allRows.map(({ modelId, kind }) => ({
    id: modelId,
    fullModel: `${providerStorageAlias}/${modelId}`,
    kind: toProbeKind(kind),
    isFree: false,
  }));

  const canTest = connections.length > 0 || isFreeNoAuth;

  const generateDefaultAlias = (modelId) => {
    const parts = modelId.split("/");
    return parts[parts.length - 1];
  };

  const resolveAlias = (modelId) => {
    const fullModel = `${providerStorageAlias}/${modelId}`;
    if (Object.values(modelAliases).includes(fullModel)) return null;
    const baseAlias = generateDefaultAlias(modelId);
    if (!modelAliases[baseAlias]) return baseAlias;
    const prefixedAlias = `${providerDisplayAlias}-${baseAlias}`;
    if (!modelAliases[prefixedAlias]) return prefixedAlias;
    return null;
  };

  const addModelWithType = async (modelId, kind, displayName) => {
    const cleanId = modelId.trim();
    if (!cleanId) return;
    setAddError("");
    if (typeof onAddCustomModel === "function") {
      await onAddCustomModel(cleanId, kind, displayName);
    }
    const resolvedAlias = resolveAlias(cleanId);
    if (resolvedAlias) {
      await onSetAlias(cleanId, resolvedAlias, providerStorageAlias);
    } else if (typeof onAddCustomModel !== "function") {
      throw new Error("All suggested aliases already exist. Please choose a different model or remove conflicting aliases.");
    }
  };

  const handleAdd = async () => {
    if (!newModel.trim() || adding) return;
    setAdding(true);
    setAddError("");
    try {
      await addModelWithType(newModel, newModelKind);
      setNewModel("");
    } catch (error) {
      setAddError(error?.message || "Failed to add model");
    } finally {
      setAdding(false);
    }
  };

  const handleRemove = async (row) => {
    if (row.alias) {
      await onDeleteAlias(row.alias);
    }
    if (row.customType && typeof onDeleteCustomModel === "function") {
      await onDeleteCustomModel(row.modelId, row.customType);
    }
  };

  return (
    <div className="flex flex-col gap-4">
      <p className="text-sm text-text-muted">
        Models added to {providerDisplayAlias}. Pick the model type when adding image, video, speech, STT, embedding, or LLM models, or use Sync above.
      </p>

      <div className="flex items-end gap-2 flex-wrap">
        <div className="flex-1 min-w-[200px]">
          <label htmlFor="new-compatible-model-input" className="text-xs text-text-muted mb-1 block">Model ID</label>
          <input
            id="new-compatible-model-input"
            type="text"
            value={newModel}
            onChange={(e) => { setNewModel(e.target.value); setAddError(""); }}
            onKeyDown={(e) => e.key === "Enter" && handleAdd()}
            placeholder={KIND_LABELS[newModelKind]?.placeholder || (isAnthropic ? "claude-3-opus-20240229" : "gpt-4o")}
            className="w-full px-3 py-2 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
          />
        </div>
        <div className="w-40">
          <label htmlFor="new-compatible-model-kind" className="text-xs text-text-muted mb-1 block">Model Type</label>
          <select
            id="new-compatible-model-kind"
            value={newModelKind}
            onChange={(e) => setNewModelKind(e.target.value)}
            className="w-full px-2.5 py-2 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
          >
            {ALL_MODEL_KINDS.map((k) => (
              <option key={k} value={k}>{KIND_LABELS[k]?.label || k}</option>
            ))}
          </select>
        </div>
        <Button size="sm" icon="add" onClick={handleAdd} disabled={!newModel.trim() || adding}>
          {adding ? "Adding..." : "Add Model"}
        </Button>
        <Button size="sm" variant="secondary" icon="tune" onClick={() => setShowAddModal(true)}>
          Test &amp; Add
        </Button>
      </div>

      {addError && (
        <p className="text-xs text-red-500">{addError}</p>
      )}

      {allRows.length > 0 && (
        <div className="flex flex-col gap-3">
          {canTest && testableModels.length > 0 && (
            <ModelBatchTest
              models={testableModels}
              disabled={false}
              testResults={(() => {
                const merged = {
                  ...testResults,
                  ...Object.fromEntries(
                    Object.entries(modelTestResults).map(([id, v]) => [`${providerStorageAlias}/${id}`, v])
                  ),
                };
                const byBare = {};
                for (const [k, v] of Object.entries(merged)) {
                  byBare[k] = v;
                  const bare = String(k).startsWith(`${providerStorageAlias}/`)
                    ? String(k).slice(providerStorageAlias.length + 1)
                    : k;
                  byBare[bare] = v;
                }
                return byBare;
              })()}
              testDetails={{ ...testDetails, ...localTestDetails }}
              scopeLabel={`Scope: ${providerDisplayAlias} added (${testableModels.length})`}
              onResult={(fullModel, status, rec) => {
                const bare = fullModel.split("/").slice(1).join("/");
                if (status === "testing") {
                  setTestingModelIds((prev) => (prev.includes(bare) ? prev : [...prev, bare]));
                  return;
                }
                setTestingModelIds((prev) => prev.filter((id) => id !== bare));
                setModelTestResults((prev) => ({ ...prev, [bare]: status }));
                if (rec) setLocalTestDetails((prev) => ({ ...prev, [bare]: rec }));
              }}
              onBatchEnd={() => setTestingModelIds([])}
              scopeLocked
            />
          )}
          <div className="grid grid-cols-1 md:grid-cols-2 xl:grid-cols-3 gap-3">
            {allRows.map((row) => (
              <CompatibleModelRow
                key={row.modelId}
                modelId={row.modelId}
                fullModel={row.fullModel}
                kind={row.kind}
                copied={copied}
                onCopy={onCopy}
                onDeleteAlias={() => handleRemove(row)}
                onTest={canTest ? () => handleTestModel(row.modelId, row.kind) : undefined}
                testStatus={statusFor(row.modelId)}
                testDetail={detailFor(row.modelId)}
                isTesting={isTesting(row.modelId)}
                isSynced={row.isSynced}
              />
            ))}
          </div>
        </div>
      )}
      {allRows.length === 0 && (
        <p className="text-xs text-text-muted">
          No models added yet. Add one manually above, or use Sync in the panel above
          to discover this provider&apos;s catalog and add the models you need.
        </p>
      )}

      <AddCustomModelModal
        isOpen={showAddModal}
        providerAlias={providerStorageAlias}
        providerDisplayAlias={providerDisplayAlias}
        allowedKinds={ALL_MODEL_KINDS}
        onSave={async (modelId, kind, name) => {
          await addModelWithType(modelId, kind, name);
          setShowAddModal(false);
        }}
        onClose={() => setShowAddModal(false)}
      />
    </div>
  );
}

CompatibleModelsSection.propTypes = {
  providerStorageAlias: PropTypes.string.isRequired,
  providerDisplayAlias: PropTypes.string.isRequired,
  modelAliases: PropTypes.object.isRequired,
  customModels: PropTypes.array,
  copied: PropTypes.string,
  onCopy: PropTypes.func.isRequired,
  onSetAlias: PropTypes.func.isRequired,
  onDeleteAlias: PropTypes.func.isRequired,
  onAddCustomModel: PropTypes.func,
  onDeleteCustomModel: PropTypes.func,
  connections: PropTypes.arrayOf(PropTypes.shape({
    id: PropTypes.string,
    isActive: PropTypes.bool,
  })).isRequired,
  isAnthropic: PropTypes.bool,
  syncedModels: PropTypes.array,
  testResults: PropTypes.object,
  testDetails: PropTypes.object,
  onTestModel: PropTypes.func,
  batchTestingIds: PropTypes.array,
  isFreeNoAuth: PropTypes.bool,
};
