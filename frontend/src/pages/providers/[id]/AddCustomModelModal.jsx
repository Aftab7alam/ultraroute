import { useState, useEffect, useMemo } from "react";
import PropTypes from "prop-types";
import { Button, Modal } from "@/shared/components";

export const ALL_MODEL_KINDS = [
  "llm",
  "image",
  "video",
  "tts",
  "stt",
  "embedding",
  "imagetotext",
  "search",
];

export const KIND_LABELS = {
  llm:         { label: "LLM / Chat",      icon: "smart_toy",    color: "text-blue-400",    placeholder: "e.g. gpt-4o" },
  image:       { label: "Image",           icon: "brush",        color: "text-purple-400",  placeholder: "e.g. flux-1-schnell" },
  video:       { label: "Video",           icon: "movie",        color: "text-orange-400",  placeholder: "e.g. kling-ai/kling-v1-6" },
  tts:         { label: "Speech (TTS)",    icon: "record_voice_over", color: "text-emerald-400", placeholder: "e.g. tts-1-hd" },
  stt:         { label: "Speech-to-Text",  icon: "mic",          color: "text-cyan-400",    placeholder: "e.g. whisper-1" },
  embedding:   { label: "Embedding",       icon: "hub",          color: "text-indigo-400",  placeholder: "e.g. text-embedding-3-small" },
  imagetotext: { label: "Vision",          icon: "image_search", color: "text-pink-400",    placeholder: "e.g. gpt-4o-mini" },
  search:      { label: "Web Search",      icon: "travel_explore", color: "text-amber-400", placeholder: "e.g. sonar" },
};

export default function AddCustomModelModal({
  isOpen,
  providerAlias,
  providerDisplayAlias,
  allowedKinds,
  defaultKindOverride,
  onSave,
  onClose,
}) {
  const orderedKinds = useMemo(() => {
    const preferred = (allowedKinds || []).filter((k) => KIND_LABELS[k]);
    return [...new Set([...preferred, ...ALL_MODEL_KINDS])];
  }, [allowedKinds]);

  const defaultKind = useMemo(() => {
    if (defaultKindOverride && KIND_LABELS[defaultKindOverride]) return defaultKindOverride;
    if (allowedKinds?.length) {
      const firstValid = allowedKinds.find((k) => KIND_LABELS[k]);
      if (firstValid) return firstValid;
    }
    return "llm";
  }, [allowedKinds, defaultKindOverride]);

  const [modelId, setModelId] = useState("");
  const [modelName, setModelName] = useState("");
  const [modelKind, setModelKind] = useState(defaultKind);
  const [testStatus, setTestStatus] = useState(null); // null | "testing" | "ok" | "error"
  const [testResult, setTestResult] = useState(null);
  const [testError, setTestError] = useState("");
  const [saveError, setSaveError] = useState("");
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    if (isOpen) {
      setModelId("");
      setModelName("");
      setTestStatus(null);
      setTestResult(null);
      setTestError("");
      setSaveError("");
      setModelKind(defaultKind);
    }
  }, [isOpen, defaultKind]);

  const stripAlias = (id) => {
    const prefix = `${providerAlias}/`;
    return id.startsWith(prefix) ? id.slice(prefix.length) : id;
  };

  const handleTest = async () => {
    const cleanId = stripAlias(modelId.trim());
    if (!cleanId) return;
    setTestStatus("testing");
    setTestResult(null);
    setTestError("");
    try {
      const res = await fetch("/api/models/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          model: `${providerAlias}/${cleanId}`,
          kind: modelKind,
          includePreview: true,
        }),
      });
      const data = await res.json();
      setTestResult(data);
      setTestStatus(data.ok ? "ok" : "error");
      setTestError(data.error || "");
    } catch (err) {
      setTestStatus("error");
      setTestError(err.message);
    }
  };

  const handleSave = async () => {
    const cleanId = stripAlias(modelId.trim());
    if (!cleanId || saving) return;
    setSaving(true);
    setSaveError("");
    try {
      await onSave(cleanId, modelKind, modelName.trim() || cleanId);
    } catch (err) {
      setSaveError(err?.message || "Failed to add model");
    } finally {
      setSaving(false);
    }
  };

  const activeKindMeta = KIND_LABELS[modelKind] || KIND_LABELS.llm;

  return (
    <Modal isOpen={isOpen} onClose={onClose} title="Add Model">
      <div className="flex flex-col gap-4">
        <div>
          <label className="text-sm font-medium mb-2 block">Model Type</label>
          <div className="grid grid-cols-2 sm:grid-cols-4 gap-1.5">
            {orderedKinds.map((k) => {
              const meta = KIND_LABELS[k];
              const active = modelKind === k;
              return (
                <button
                  key={k}
                  type="button"
                  onClick={() => { setModelKind(k); setTestStatus(null); setTestResult(null); setTestError(""); }}
                  className={`flex items-center gap-1.5 px-2.5 py-2 rounded-lg border text-xs font-medium transition-all min-w-0 ${
                    active
                      ? "border-primary bg-primary/10 text-primary shadow-xs"
                      : "border-border bg-sidebar text-text-muted hover:border-primary/40 hover:text-primary"
                  }`}
                >
                  <span className={`material-symbols-outlined text-sm shrink-0 ${active ? "text-primary" : meta.color}`}>
                    {meta.icon}
                  </span>
                  <span className="truncate">{meta.label}</span>
                </button>
              );
            })}
          </div>
        </div>

        <div>
          <label className="text-sm font-medium mb-1.5 block">Model ID</label>
          <div className="flex flex-col sm:flex-row gap-2">
            <input
              type="text"
              value={modelId}
              onChange={(e) => { setModelId(e.target.value); setTestStatus(null); setTestResult(null); setTestError(""); setSaveError(""); }}
              onKeyDown={(e) => e.key === "Enter" && handleSave()}
              placeholder={activeKindMeta.placeholder}
              className="flex-1 min-w-0 px-3 py-2 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
              autoFocus
            />
            <Button
              variant="secondary"
              icon="science"
              loading={testStatus === "testing"}
              onClick={handleTest}
              disabled={!modelId.trim() || testStatus === "testing"}
              className="shrink-0"
            >
              {testStatus === "testing" ? "Testing..." : "Test"}
            </Button>
          </div>
          <p className="text-xs text-text-muted mt-1 break-words">
            Will be registered as{" "}
            <code className="font-mono bg-sidebar px-1 rounded break-all">
              {providerDisplayAlias}/{stripAlias(modelId.trim()) || "model-id"}
            </code>{" "}
            ({activeKindMeta.label})
          </p>
        </div>

        <div>
          <label className="text-xs text-text-muted mb-1 block">Display Name (optional)</label>
          <input
            type="text"
            value={modelName}
            onChange={(e) => setModelName(e.target.value)}
            placeholder="Leave blank to use Model ID"
            className="w-full px-3 py-2 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
          />
        </div>

        {testStatus === "ok" && (
          <div className="rounded-lg border border-green-500/30 bg-green-500/5 p-2.5 text-xs text-green-500 flex flex-col gap-1.5">
            <div className="flex items-center gap-2 font-medium">
              <span className="material-symbols-outlined text-base">check_circle</span>
              <span>Model is reachable{testResult?.latencyMs != null ? ` (${testResult.latencyMs}ms)` : ""}</span>
            </div>
            {testResult?.verdictNote && <p className="text-text-muted">{testResult.verdictNote}</p>}
            {testResult?.preview?.imageUrl || testResult?.preview?.url ? (
              <img
                src={testResult.preview.url || testResult.preview.imageUrl}
                alt="Test output"
                className="max-h-28 rounded border border-border object-contain bg-black/20"
              />
            ) : testResult?.preview?.b64_json ? (
              <img
                src={`data:image/png;base64,${testResult.preview.b64_json}`}
                alt="Test output"
                className="max-h-28 rounded border border-border object-contain bg-black/20"
              />
            ) : null}
          </div>
        )}
        {testStatus === "error" && (
          <div className="flex items-start gap-2 rounded-lg border border-red-500/30 bg-red-500/5 p-2.5 text-xs text-red-500">
            <span className="material-symbols-outlined text-base shrink-0">cancel</span>
            <span className="break-words">{testError || "Model not reachable"}</span>
          </div>
        )}
        {saveError && (
          <div className="flex items-start gap-2 rounded-lg border border-red-500/30 bg-red-500/5 p-2.5 text-xs text-red-500">
            <span className="material-symbols-outlined text-base shrink-0">error</span>
            <span className="break-words">{saveError}</span>
          </div>
        )}

        <div className="flex gap-2 pt-1">
          <Button onClick={onClose} variant="ghost" fullWidth size="sm">Cancel</Button>
          <Button
            onClick={handleSave}
            fullWidth
            size="sm"
            disabled={!modelId.trim() || saving}
          >
            {saving ? "Adding..." : "Add Model"}
          </Button>
        </div>
      </div>
    </Modal>
  );
}

AddCustomModelModal.propTypes = {
  isOpen: PropTypes.bool.isRequired,
  providerAlias: PropTypes.string.isRequired,
  providerDisplayAlias: PropTypes.string.isRequired,
  allowedKinds: PropTypes.arrayOf(PropTypes.string),
  defaultKindOverride: PropTypes.string,
  onSave: PropTypes.func.isRequired,
  onClose: PropTypes.func.isRequired,
};
