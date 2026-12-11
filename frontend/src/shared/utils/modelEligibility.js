// Centralized client-side model eligibility.
// Single source of truth for Models page, Playground, Combos/ModelSelectModal.
// Mirrors the server rules in backend/src/lib/models/eligibility.js:
//
// - hidden  (local Models-page preference): hidden from the normal view.
// - disabled (/api/models/disabled, keyed {aliasOrId: [modelId]}):
//   excluded from model selectors and combo execution.
// - blocked (/api/models/blocks, keyed {aliasOrId: [modelId]}):
//   removed from normal lists AND rejected at request time (HTTP 403).
// - test status (/api/models/test-results, keyed "alias/model"):
//   "ok" (passed) | "error" (failed/timeout) | "deprecated" (404 model not
//   found upstream) | "not_configured" (provider has no usable connection,
//   never a model failure) | "untested" (no record).

const MODEL_CATEGORY_ALIASES = {
  chat: "chat",
  llm: "chat",
  image: "image",
  text2img: "image",
  texttoimage: "image",
  tts: "tts",
  texttospeech: "tts",
  stt: "stt",
  asr: "stt",
  speechtotext: "stt",
  embedding: "embedding",
  embeddings: "embedding",
  video: "video",
  websearch: "search",
  webfetch: "search",
  webfetchsearch: "search",
  search: "search",
};

function normalizeModelCategory(value) {
  const key = String(value || "").replace(/[^a-z0-9]/gi, "").toLowerCase();
  return MODEL_CATEGORY_ALIASES[key] || null;
}

export function classifyModelCategory(model, provider = {}) {
  const providerCategory = normalizeModelCategory(
    provider.mediaType || provider.mediaKind || provider.category
  );
  if (providerCategory) return providerCategory;

  const modelId = String(model?.id || model?.model || "");
  for (const [category, configKey] of [
    ["tts", "ttsConfig"],
    ["stt", "sttConfig"],
    ["image", "imageConfig"],
    ["embedding", "embeddingConfig"],
    ["video", "videoConfig"],
  ]) {
    const configModels = provider[configKey]?.models;
    if (Array.isArray(configModels) && configModels.some((entry) => entry?.id === modelId)) {
      return category;
    }
  }

  const serviceKinds = Array.isArray(provider.serviceKinds) ? provider.serviceKinds : [];
  const mappedKinds = [...new Set(serviceKinds.map(normalizeModelCategory).filter((kind) => kind && kind !== "chat"))];
  if (!serviceKinds.some((kind) => normalizeModelCategory(kind) === "chat") && mappedKinds.length === 1) {
    return mappedKinds[0];
  }

  const providerText = [provider.id, provider.alias, provider.name].filter(Boolean).join(" ").toLowerCase();
  if (/\b(?:google[-\s]?tts|edge[-\s]?tts|elevenlabs|aws[-\s]?polly|polly|local[-\s]?device|tortoise|coqui|playht|inworld[-\s]?tts)\b/.test(providerText)) {
    return "tts";
  }

  const explicitModelCategory = normalizeModelCategory(
    model?.mediaType || model?.category || model?.type || model?.kind || model?.kinds?.[0]
  );
  if (explicitModelCategory && explicitModelCategory !== "chat") return explicitModelCategory;

  const metadataValues = [
    model?.id,
    model?.model,
    model?.name,
    model?.displayName,
    model?.description,
    ...(Array.isArray(model?.capabilities) ? model.capabilities : []),
    ...(Array.isArray(model?.modalities) ? model.modalities : []),
    ...(Array.isArray(model?.tags) ? model.tags : []),
  ];
  const metadata = metadataValues.filter(Boolean).join(" ").toLowerCase();

  if (/\b(?:whisper|stt|asr|speech[-_\s]?to[-_\s]?text|transcription)\b/.test(metadata)) return "stt";
  if (/\b(?:tts|text[-_\s]?to[-_\s]?speech|speech|voice[-_\s]?synthesis)\b/.test(metadata)) return "tts";
  if (/\b(?:flux|dall-?e|imagen|stable[-_\s]?diffusion|sdxl|text[-_\s]?to[-_\s]?image|image[-_\s]?generation)\b/.test(metadata)) return "image";
  if (/\b(?:embed|bge|e5|embedding|vector)\b/.test(metadata)) return "embedding";
  if (/\b(?:sora|veo|kling|video|runway|seedance|hailuo)\b/.test(metadata)) return "video";
  if (/\b(?:sonar|search|perplexity|web[-_\s]?(?:fetch|search))\b/.test(metadata)) return "search";

  return "chat";
}

export function splitFullModel(fullModel) {
  const s = String(fullModel || "");
  const slash = s.indexOf("/");
  if (slash <= 0) return { alias: "", id: s };
  return { alias: s.slice(0, slash), id: s.slice(slash + 1) };
}

function idsIn(map, keys) {
  const out = new Set();
  for (const key of keys) {
    if (!key) continue;
    const list = map?.[key];
    if (Array.isArray(list)) for (const id of list) out.add(id);
  }
  return out;
}

export function isModelHidden(providerId, providerAlias, modelId, hiddenMap) {
  if (!hiddenMap) return false;
  return idsIn(hiddenMap, [providerId, providerAlias]).has(modelId);
}

export function isModelBlocked(providerId, providerAlias, modelId, blocksMap) {
  if (!blocksMap) return false;
  return idsIn(blocksMap, [providerId, providerAlias]).has(modelId);
}

// testResults: { "alias/model": "ok" | "error" | "deprecated" | "not_configured" | "not_applicable" }
export function getTestStatus(fullModel, testResults) {
  const s = testResults?.[fullModel];
  if (s === "ok") return "ok";
  if (s === "error") return "error";
  if (s === "deprecated") return "deprecated";
  if (s === "not_configured") return "not_configured";
  if (s === "not_applicable") return "not_applicable";
  return "untested";
}

export function isWorkingModel(fullModel, testResults, blocksMap, hiddenMap) {
  if (getTestStatus(fullModel, testResults) !== "ok") return false;
  const { alias, id } = splitFullModel(fullModel);
  if (isModelBlocked(alias, alias, id, blocksMap)) return false;
  if (isModelHidden(alias, alias, id, hiddenMap)) return false;
  return true;
}

// Disabled/blocked models are only returned by the explicit Disabled filter.
// The Models page additionally applies its local hidden preference.
export function matchesStatusFilter({ testStatus, hidden, disabled, blocked }, statusFilter) {
  const unavailable = !!disabled || !!blocked;
  switch (statusFilter) {
    case "working":
      return testStatus === "ok" && !hidden && !unavailable;
    case "error":
      return (testStatus === "error" || testStatus === "deprecated") && !unavailable;
    case "deprecated":
      return testStatus === "deprecated" && !unavailable;
    case "not_configured":
      return testStatus === "not_configured" && !unavailable;
    case "not_applicable":
      return testStatus === "not_applicable" && !unavailable;
    case "hidden":
      return !!hidden && !unavailable;
    case "disabled":
      return unavailable;
    default:
      return !unavailable;
  }
}

// Eligibility for selection lists (Playground, Combos, ModelSelectModal):
// locally hidden, disabled, and blocked models are excluded.
export function isSelectable({ hidden, disabled, blocked }) {
  return !hidden && !disabled && !blocked;
}
