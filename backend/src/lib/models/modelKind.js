/**
 * Single source of truth for resolving a model id to a model kind.
 *
 * Precedence (first match wins, per the product spec):
 *   1. an explicit `type` / `kinds[0]` on the model entry
 *   2. the provider's per-kind config lists (ttsConfig.models, ...)
 *   3. `serviceKinds` when it contains exactly one non-chat kind and no chat
 *   4. strict id keywords (whisper, flux, veo, ...)
 *   5. chat
 *
 * The client mirrors this precedence in
 * frontend/src/shared/utils/modelEligibility.js. Keep the two in sync.
 */

const KIND_ALIASES = {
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

export function normalizeModelKind(value) {
  const key = String(value || "").replace(/[^a-z0-9]/gi, "").toLowerCase();
  return KIND_ALIASES[key] || null;
}

// Provider config lists that declare a model's kind.
const PROVIDER_CONFIG_LISTS = [
  ["tts", "ttsConfig"],
  ["stt", "sttConfig"],
  ["image", "imageConfig"],
  ["embedding", "embeddingConfig"],
  ["video", "videoConfig"],
  ["search", "searchConfig"],
];

// Strict id keywords. Order matters: stt before tts ("speech-to-text"),
// image before video ("sora" only for video), etc.
const ID_KIND_PATTERNS = [
  ["stt", /(?:whisper|transcribe|\bstt\b|\basr\b)/i],
  ["tts", /(?:\btts\b|text[-_\s]?to[-_\s]?speech|speech|voice|polly)/i],
  ["image", /(?:flux|dall[-_\s]?e|imagen|sdxl|seedream|gpt[-_\s]?image)/i],
  ["embedding", /(?:embed|bge[-_]|gte[-_]|e5[-_]|text[-_\s]?embedding)/i],
  ["video", /(?:veo|kling|sora|runway|seedance|hailuo)/i],
  ["search", /(?:sonar|tavily|serper|brave[-_\s]?search|\bexa\b|jina|search)/i],
];

function explicitKindFrom(value) {
  if (Array.isArray(value)) return normalizeModelKind(value[0]);
  return normalizeModelKind(value);
}

/**
 * Resolve model kind with provenance metadata so callers can distinguish
 * declared/verified kinds from inferred keyword matches or unknown fallbacks.
 *
 * @returns {{ kind: string, source: "declared"|"provider-config"|"provider-service-kind"|"inferred"|"unknown", verified: boolean, isFallback: boolean }}
 */
export function resolveModelKindInfo({ modelId, providerId, provider = {}, providerModels = [], model = null } = {}) {
  const id = String(modelId ?? model?.id ?? model?.model ?? "").trim();
  if (!id && !model) {
    return { kind: "chat", source: "unknown", verified: false, isFallback: true };
  }

  // 1. Explicit declaration on the model entry.
  const staticEntry = Array.isArray(providerModels)
    ? providerModels.find((entry) => entry?.id === id)
    : null;
  const explicit = explicitKindFrom(model?.type)
    || explicitKindFrom(model?.kinds)
    || explicitKindFrom(model?.kind)
    || explicitKindFrom(model?.category)
    || explicitKindFrom(staticEntry?.type)
    || explicitKindFrom(staticEntry?.kinds)
    || explicitKindFrom(staticEntry?.kind)
    || explicitKindFrom(staticEntry?.category);
  if (explicit) {
    return { kind: explicit, source: "declared", verified: true, isFallback: false };
  }

  // 2. Provider per-kind config lists.
  for (const [kind, configKey] of PROVIDER_CONFIG_LISTS) {
    const models = provider?.[configKey]?.models;
    if (Array.isArray(models) && models.some((entry) => String(entry?.id || entry) === id)) {
      return { kind, source: "provider-config", verified: true, isFallback: false };
    }
  }

  // 3. serviceKinds, but only when unambiguous: exactly one non-chat kind
  // and no chat kind declared.
  const serviceKinds = Array.isArray(provider?.serviceKinds) ? provider.serviceKinds : [];
  if (serviceKinds.length > 0) {
    const mapped = [...new Set(serviceKinds.map(normalizeModelKind).filter(Boolean))];
    const nonChat = mapped.filter((kind) => kind !== "chat");
    if (!mapped.includes("chat") && nonChat.length === 1) {
      return { kind: nonChat[0], source: "provider-service-kind", verified: true, isFallback: false };
    }
  }

  // 4. Strict id keywords (heuristic inference — not verified metadata).
  const haystack = String(id || model?.name || "");
  for (const [kind, pattern] of ID_KIND_PATTERNS) {
    if (pattern.test(haystack)) {
      return { kind, source: "inferred", verified: false, isFallback: false };
    }
  }

  // 5. Unknown metadata: preserve "chat" fallback for legacy routing, explicitly flagged unverified.
  return { kind: "chat", source: "unknown", verified: false, isFallback: true };
}

/**
 * @param {object} input
 * @param {string} input.modelId
 * @param {string} [input.providerId]
 * @param {object} [input.provider] - provider registry entry (config lists,
 *   serviceKinds). Optional.
 * @param {object[]} [input.providerModels] - static entries for this provider.
 * @param {object} [input.model] - the model record itself (may carry type).
 * @returns {"chat"|"image"|"tts"|"stt"|"embedding"|"video"|"search"}
 */
export function resolveModelKind(input = {}) {
  return resolveModelKindInfo(input).kind;
}
