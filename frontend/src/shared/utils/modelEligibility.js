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
  completion: "chat",
  completions: "chat",
  generation: "chat",
  image: "image",
  images: "image",
  text2img: "image",
  texttoimage: "image",
  imagegeneration: "image",
  imagetotext: "chat",
  vision: "chat",
  tts: "tts",
  texttospeech: "tts",
  speechsynthesis: "tts",
  stt: "stt",
  asr: "stt",
  speechtotext: "stt",
  transcription: "stt",
  embedding: "embedding",
  embeddings: "embedding",
  video: "video",
  text2video: "video",
  websearch: "search",
  webfetch: "search",
  webfetchsearch: "search",
  search: "search",
};

function normalizeModelCategory(value) {
  const key = String(value || "").replace(/[^a-z0-9]/gi, "").toLowerCase();
  return MODEL_CATEGORY_ALIASES[key] || null;
}

function explicitKind(value) {
  if (Array.isArray(value)) return normalizeModelCategory(value[0]);
  return normalizeModelCategory(value);
}

// Mirrors backend/src/lib/models/modelKind.js. Keep the precedence identical:
// explicit model type → provider config lists → single serviceKind → strict id
// keywords → chat.
const PROVIDER_CONFIG_LISTS = [
  ["tts", "ttsConfig"],
  ["stt", "sttConfig"],
  ["image", "imageConfig"],
  ["embedding", "embeddingConfig"],
  ["video", "videoConfig"],
  ["search", "searchConfig"],
];

const ID_KIND_PATTERNS = [
  ["stt", /(?:whisper|transcribe|\bstt\b|\basr\b)/i],
  ["tts", /(?:\btts\b|text[-_\s]?to[-_\s]?speech|speech|voice|polly)/i],
  ["image", /(?:flux|dall[-_\s]?e|imagen|sdxl|seedream|gpt[-_\s]?image)/i],
  ["embedding", /(?:embed|bge[-_]|gte[-_]|e5[-_]|text[-_\s]?embedding)/i],
  ["video", /(?:veo|kling|sora|runway|seedance|hailuo)/i],
  ["search", /(?:sonar|tavily|serper|brave[-_\s]?search|\bexa\b|jina|search)/i],
];

export function classifyModelKindInfo(model, provider = {}) {
  const modelId = String(model?.id || model?.model || "").trim();
  if (!modelId && !model) {
    return { kind: "chat", source: "unknown", verified: false, isFallback: true };
  }

  const explicit = explicitKind(model?.type)
    || explicitKind(model?.kinds)
    || explicitKind(model?.kind)
    || explicitKind(model?.category);
  if (explicit) {
    return { kind: explicit, source: "declared", verified: true, isFallback: false };
  }

  for (const [category, configKey] of PROVIDER_CONFIG_LISTS) {
    const configModels = provider?.[configKey]?.models;
    if (Array.isArray(configModels) && configModels.some((entry) => String(entry?.id || entry) === modelId)) {
      return { kind: category, source: "provider-config", verified: true, isFallback: false };
    }
  }

  const serviceKinds = Array.isArray(provider?.serviceKinds) ? provider.serviceKinds : [];
  if (serviceKinds.length > 0) {
    const mapped = [...new Set(serviceKinds.map(normalizeModelCategory).filter(Boolean))];
    const nonChat = mapped.filter((kind) => kind !== "chat");
    if (!mapped.includes("chat") && nonChat.length === 1) {
      return { kind: nonChat[0], source: "provider-service-kind", verified: true, isFallback: false };
    }
  }

  const haystack = String(modelId || model?.name || "");
  for (const [category, pattern] of ID_KIND_PATTERNS) {
    if (pattern.test(haystack)) {
      return { kind: category, source: "inferred", verified: false, isFallback: false };
    }
  }

  return { kind: "chat", source: "unknown", verified: false, isFallback: true };
}

export function classifyModelCategory(model, provider = {}) {
  return classifyModelKindInfo(model, provider).kind;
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
