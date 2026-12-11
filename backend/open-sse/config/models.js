// Model metadata registry.
//
// Honesty rule: a model whose context window is not declared by its provider or
// verified by a probe has `contextWindow: null` — never a made-up 200k.
// `MODEL_INFO` is seeded only from values that already exist in this repository
// (provider model entries, image parameter definitions/overrides, TTS voices).
import { PROVIDER_MODELS } from "./providerModels.js";
import { TTS_MODELS_CONFIG } from "./ttsModels.js";

const DEFAULT_MODEL_INFO = {
  type: ["chat"],
  contextWindow: null,
};

export const MODEL_INFO = {};

// Image/video parameter definitions and size/quality overrides live on the
// provider model entries; expose them unchanged rather than restating values.
for (const models of Object.values(PROVIDER_MODELS)) {
  if (!Array.isArray(models)) continue;
  for (const entry of models) {
    if (!entry?.id) continue;
    const info = MODEL_INFO[entry.id] || {};
    if (entry.type && entry.type !== "llm") info.type = [entry.type];
    if (entry.paramDefs) info.paramDefs = entry.paramDefs;
    if (Object.keys(info).length > 0) MODEL_INFO[entry.id] = info;
  }
}

// TTS models and their declared voices (per-model list, shared list, or the
// provider's hardcoded defaults for voice-only integrations).
for (const [providerId, config] of Object.entries(TTS_MODELS_CONFIG)) {
  for (const model of config.models || []) {
    if (!model?.id) continue;
    const voices = config.voices?.[model.id] || config.allVoices || config.defaults || null;
    MODEL_INFO[model.id] = {
      ...(MODEL_INFO[model.id] || {}),
      type: ["tts"],
      ...(voices ? { voices } : {}),
    };
  }
  if ((!config.models || config.models.length === 0) && Array.isArray(config.defaults)) {
    MODEL_INFO[providerId] = {
      ...(MODEL_INFO[providerId] || {}),
      type: ["tts"],
      voices: config.defaults,
    };
  }
}

export function getModelInfo(modelId) {
  return { ...DEFAULT_MODEL_INFO, ...MODEL_INFO[modelId] };
}
