import { useState, useMemo } from "react";
import PropTypes from "prop-types";
import { Link } from "react-router-dom";
import { Button } from "@/shared/components";
import { ALL_MODEL_KINDS, KIND_LABELS } from "./AddCustomModelModal";

function PassthroughModelRow({ modelId, fullModel, kind, copied, onCopy, onDeleteAlias, onTest, testStatus, isTesting }) {
  const borderColor = testStatus === "ok"
    ? "border-green-500/40"
    : testStatus === "error"
    ? "border-red-500/40"
    : "border-border";

  const iconColor = testStatus === "ok"
    ? "#22c55e"
    : testStatus === "error"
    ? "#ef4444"
    : undefined;

  const testerHref = `/dashboard/model-tester?model=${encodeURIComponent(fullModel)}&kind=${encodeURIComponent(kind || "llm")}`;

  return (
    <div className={`w-full min-w-0 flex items-center gap-2.5 p-3 rounded-lg border ${borderColor} hover:bg-sidebar/50`}>
      <span
        className="material-symbols-outlined shrink-0 text-base text-text-muted"
        style={iconColor ? { color: iconColor } : undefined}
      >
        {testStatus === "ok" ? "check_circle" : testStatus === "error" ? "cancel" : "smart_toy"}
      </span>

      <div className="flex-1 min-w-0">
        <p className="text-sm font-medium truncate">{modelId}</p>

        <div className="flex items-center gap-1 mt-1 min-w-0">
          <code className="min-w-0 truncate text-xs text-text-muted font-mono bg-sidebar px-1.5 py-0.5 rounded">{fullModel}</code>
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
              title={isTesting ? "Testing..." : "Test model"}
              className="shrink-0 p-1 hover:bg-sidebar rounded text-text-muted hover:text-primary transition-colors"
            >
              <span className="material-symbols-outlined text-sm" style={isTesting ? { animation: "spin 1s linear infinite" } : undefined}>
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

PassthroughModelRow.propTypes = {
  modelId: PropTypes.string.isRequired,
  fullModel: PropTypes.string.isRequired,
  kind: PropTypes.string,
  copied: PropTypes.string,
  onCopy: PropTypes.func.isRequired,
  onDeleteAlias: PropTypes.func.isRequired,
  onTest: PropTypes.func,
  testStatus: PropTypes.oneOf(["ok", "error"]),
  isTesting: PropTypes.bool,
};

export default function PassthroughModelsSection({
  providerAlias,
  modelAliases,
  customModels = [],
  copied,
  onCopy,
  onSetAlias,
  onDeleteAlias,
  onAddCustomModel,
  onTestModel,
}) {
  const [newModel, setNewModel] = useState("");
  const [newKind, setNewKind] = useState("llm");
  const [adding, setAdding] = useState(false);
  const [addError, setAddError] = useState("");

  const allModels = useMemo(() => {
    const customMap = new Map(
      (customModels || [])
        .filter((m) => m?.providerAlias === providerAlias && m?.id)
        .map((m) => [m.id, m.type || "llm"])
    );
    const providerAliases = Object.entries(modelAliases).filter(
      ([, model]) => model.startsWith(`${providerAlias}/`)
    );
    return providerAliases.map(([alias, fullModel]) => {
      const modelId = fullModel.replace(`${providerAlias}/`, "");
      return {
        modelId,
        fullModel,
        alias,
        kind: customMap.get(modelId) || "llm",
      };
    });
  }, [modelAliases, customModels, providerAlias]);

  const generateDefaultAlias = (modelId) => {
    const parts = modelId.split("/");
    return parts[parts.length - 1];
  };

  const handleAdd = async () => {
    if (!newModel.trim() || adding) return;
    const modelId = newModel.trim();
    const defaultAlias = generateDefaultAlias(modelId);
    setAddError("");

    if (modelAliases[defaultAlias] && typeof onAddCustomModel !== "function") {
      setAddError(`Alias "${defaultAlias}" already exists. Please use a different model or edit existing alias.`);
      return;
    }

    setAdding(true);
    try {
      if (typeof onAddCustomModel === "function") {
        await onAddCustomModel(modelId, newKind);
      }
      if (!modelAliases[defaultAlias]) {
        await onSetAlias(modelId, defaultAlias);
      }
      setNewModel("");
    } catch (error) {
      setAddError(error?.message || "Failed to add model");
    } finally {
      setAdding(false);
    }
  };

  return (
    <div className="flex flex-col gap-4">
      <p className="text-sm text-text-muted">
        Add models of any type and create aliases for quick access.
      </p>

      <div className="flex flex-wrap items-end gap-2">
        <div className="flex-1 min-w-[200px]">
          <label htmlFor="new-model-input" className="text-xs text-text-muted mb-1 block">Model ID</label>
          <input
            id="new-model-input"
            type="text"
            value={newModel}
            onChange={(e) => { setNewModel(e.target.value); setAddError(""); }}
            onKeyDown={(e) => e.key === "Enter" && handleAdd()}
            placeholder="anthropic/claude-3-opus"
            className="w-full px-3 py-2 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
          />
        </div>
        <div className="w-40">
          <label htmlFor="new-passthrough-model-kind" className="text-xs text-text-muted mb-1 block">Model Type</label>
          <select
            id="new-passthrough-model-kind"
            value={newKind}
            onChange={(e) => setNewKind(e.target.value)}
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
      </div>

      {addError && <p className="text-xs text-red-500">{addError}</p>}

      {allModels.length > 0 && (
        <div className="grid grid-cols-1 md:grid-cols-2 gap-3">
          {allModels.map(({ modelId, fullModel, alias, kind }) => (
            <PassthroughModelRow
              key={fullModel}
              modelId={modelId}
              fullModel={fullModel}
              kind={kind}
              copied={copied}
              onCopy={onCopy}
              onTest={onTestModel ? () => onTestModel(modelId, kind) : undefined}
              onDeleteAlias={() => onDeleteAlias(alias)}
            />
          ))}
        </div>
      )}
    </div>
  );
}

PassthroughModelsSection.propTypes = {
  providerAlias: PropTypes.string.isRequired,
  modelAliases: PropTypes.object.isRequired,
  customModels: PropTypes.array,
  copied: PropTypes.string,
  onCopy: PropTypes.func.isRequired,
  onSetAlias: PropTypes.func.isRequired,
  onDeleteAlias: PropTypes.func.isRequired,
  onAddCustomModel: PropTypes.func,
  onTestModel: PropTypes.func,
};
