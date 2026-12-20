import { getApiKeys } from "../localDb.js";
import { getConsistentMachineId } from "../../shared/utils/machineId.js";
import { isOpenAICompatibleProvider, isAnthropicCompatibleProvider } from "../../shared/constants/providers.js";
import { PROVIDERS } from "../../../open-sse/config/providers.js";

const CLI_TOKEN_SALT = "9r-cli-auth";
const DISCOVERY_TIMEOUT_MS = 45000;

async function getInternalHeaders() {
  let apiKey = null;
  try {
    const keys = await getApiKeys();
    apiKey = keys.find((k) => k.isActive !== false)?.key || null;
  } catch {}
  const headers = { "Content-Type": "application/json" };
  if (apiKey) headers["Authorization"] = `Bearer ${apiKey}`;
  headers["x-9r-cli-token"] = await getConsistentMachineId(CLI_TOKEN_SALT);
  return headers;
}

function baseUrl() {
  return `http://127.0.0.1:${process.env.PORT || 3000}`;
}

function inferType(id) {
  const lower = String(id || "").toLowerCase();
  if (lower.includes("embed")) return "embedding";
  // Speech-to-text before text-to-speech: "whisper", "transcribe" and
  // "speech-to-text" are all transcription models.
  if (lower.includes("whisper") || lower.includes("transcri") || lower.includes("speech-to-text") || lower.includes("speechtotext") || /\bstt\b/.test(lower)) return "stt";
  if (lower.includes("tts") || lower.includes("text-to-speech") || lower.includes("texttospeech") || lower.includes("voice") || lower.includes("polly")) return "tts";
  if (lower.includes("image") || lower.includes("dall-e") || lower.includes("flux") || lower.includes("t2i") || lower.includes("i2i")) return "image";
  if (lower.includes("video") || lower.includes("veo") || lower.includes("kling") || lower.includes("sora")) return "video";
  return "llm";
}

function positiveNumber(value) {
  const n = Number(value);
  return Number.isFinite(n) && n >= 0 ? n : null;
}

/**
 * Pricing as declared by the upstream discovery response, normalised int
 * dollars per 1M tokens. Two conventions exist and are told apart by key name,
 * never by guessing a magnitude:
 *   - `prompt` / `completion` are per-token (OpenRouter convention) → ×1e6
 *   - `input` / `output` are already per-1M (models.dev convention)
 * Returns null when the upstream declared nothing numeric.
 */
export function normalizeDiscoveredPricing(pricing) {
  if (!pricing || typeof pricing !== "object") return null;
  const perToken = Object.prototype.hasOwnProperty.call(pricing, "prompt")
    || Object.prototype.hasOwnProperty.call(pricing, "completion");
  const scale = perToken ? 1e6 : 1;
  const pick = (...keys) => {
    for (const key of keys) {
      const n = positiveNumber(pricing[key]);
      if (n !== null) return n * scale;
    }
    return null;
  };
  const input = pick("prompt", "input");
  const output = pick("completion", "output");
  const cacheRead = pick("input_cache_read", "cache_read", "cacheRead");
  const cacheWrite = pick("input_cache_write", "cache_write", "cacheWrite");
  if (input === null && output === null && cacheRead === null && cacheWrite === null) return null;
  return { input, output, cacheRead, cacheWrite, per: "1M", currency: "USD" };
}

function normalizeStringList(value) {
  if (!Array.isArray(value)) return null;
  const list = [...new Set(value
    .map((item) => String(item || "").trim().toLowerCase())
    .filter((item) => item && item.length <= 40))];
  return list.length > 0 ? list : null;
}

/**
 * Declared modalities only. `architecture.input_modalities` is the OpenRouter
 * shape; `input_modalities` / `modalities` cover OpenAI-compatible extras.
 */
export function normalizeDiscoveredModalities(entry) {
  const input = normalizeStringList(entry?.architecture?.input_modalities)
    || normalizeStringList(entry?.input_modalities)
    || normalizeStringList(entry?.modalities?.input)
    || normalizeStringList(Array.isArray(entry?.modalities) ? entry.modalities : null);
  const output = normalizeStringList(entry?.architecture?.output_modalities)
    || normalizeStringList(entry?.output_modalities)
    || normalizeStringList(entry?.modalities?.output);
  if (!input && !output) return null;
  return { input: input || [], output: output || [] };
}

function inferApiFormat(provider) {
  if (isAnthropicCompatibleProvider(provider)) return "anthropic";
  if (isOpenAICompatibleProvider(provider)) return "openai-compatible";
  return "native";
}

function toNumberOrNull(value) {
  const n = Number(value);
  return Number.isFinite(n) ? n : null;
}

function inferFree(entry) {
  const pricing = entry?.pricing;
  if (pricing && typeof pricing === "object") {
    const prompt = toNumberOrNull(pricing.prompt ?? pricing.input);
    const completion = toNumberOrNull(pricing.completion ?? pricing.output);
    if (prompt !== null && completion !== null) return prompt === 0 && completion === 0;
  }
  if (typeof entry?.isFree === "boolean") return entry.isFree;
  return null;
}

function explicitDiscoveredType(entry, modalities) {
  const declared = entry?.type || entry?.media_type;
  if (typeof declared === "string" && declared.trim()) {
    return declared.trim().toLowerCase();
  }
  const outputMods = modalities?.output;
  if (Array.isArray(outputMods) && outputMods.length > 0) {
    if (outputMods.includes("image") && !outputMods.includes("text")) return "image";
    if (outputMods.includes("video") && !outputMods.includes("text")) return "video";
    if (outputMods.includes("audio") && !outputMods.includes("text")) return "tts";
    if (outputMods.includes("text")) return "llm";
  }
  return null;
}

export function normalizeDiscoveredModel(entry, { provider, connectionId }) {
  // Only explicit identifier fields — never invent an id from a display name.
  const id = entry?.id || entry?.model || entry?.slug;
  if (!id || typeof id !== "string") return null;
  const trimmedId = id.trim().slice(0, 200);
  if (!trimmedId) return null;
  // Never treat a provider ID itself as a real model entry.
  if (provider && trimmedId === provider) return null;
  const modalities = normalizeDiscoveredModalities(entry);
  const preserveUnknown = PROVIDERS[provider]?.unknownKindDefault === "unknown";
  const resolvedType = explicitDiscoveredType(entry, modalities)
    || (preserveUnknown ? "unknown" : inferType(trimmedId));
  return {
    id: trimmedId,
    name: String(entry?.name || entry?.display_name || entry?.displayName || trimmedId).slice(0, 200),
    provider,
    connectionId,
    source: "upstream",
    apiFormat: inferApiFormat(provider),
    type: resolvedType,
    contextLength: toNumberOrNull(entry?.context_length ?? entry?.contextLength ?? entry?.context_window),
    maxOutputTokens: toNumberOrNull(entry?.max_output_tokens ?? entry?.maxOutputTokens),
    pricing: normalizeDiscoveredPricing(entry?.pricing),
    modalities,
    isFree: inferFree(entry),
    upstreamModelId: entry?.upstreamModelId || null,
    quotaFamily: entry?.quotaFamily || null,
  };
}

// Fetch upstream models for ONE connection via the existing discovery route.
// Never throws: returns { models, error, status }.
export async function fetchConnectionModels(connectionId, { fetchImpl } = {}) {
  const doFetch = fetchImpl || fetch;
  const headers = await getInternalHeaders();
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), DISCOVERY_TIMEOUT_MS);
  try {
    const res = await doFetch(
      `${baseUrl()}/api/providers/${encodeURIComponent(connectionId)}/models`,
      { headers, signal: controller.signal }
    );
    const text = await res.text().catch(() => "");
    let data = null;
    try { data = text ? JSON.parse(text) : null; } catch {
      return { models: [], error: "Upstream returned invalid JSON", status: res.status };
    }
    if (!res.ok) {
      const detail = data?.error;
      const message = typeof detail === "string" ? detail : `HTTP ${res.status}`;
      return { models: [], error: message.slice(0, 240), status: res.status };
    }
    const raw = Array.isArray(data) ? data : (data?.models || data?.data || []);
    if (!Array.isArray(raw)) return { models: [], error: "Upstream returned an unexpected shape", status: res.status };
    const provider = data?.provider || null;
    const models = [];
    for (const entry of raw) {
      const normalized = normalizeDiscoveredModel(entry, { provider, connectionId });
      if (normalized) models.push(normalized);
    }
    return { models, provider, error: data?.warning || null, status: res.status };
  } catch (err) {
    const message = err?.name === "AbortError" ? "Discovery timed out" : (err?.message || "Network error");
    return { models: [], error: String(message).slice(0, 240), status: null };
  } finally {
    clearTimeout(timer);
  }
}

// Multi-connection policy (documented):
// - Only active connections are eligible.
// - Union of models across connections, deduped by model id (first-seen wins,
//   all contributing connectionIds recorded). Never rely on array order.
// - Per-model connectionIds preserved for routing visibility.
export function mergeConnectionModels(perConnection) {
  const byId = new Map();
  for (const { connectionId, models } of perConnection) {
    for (const m of models || []) {
      if (!m?.id) continue;
      const existing = byId.get(m.id);
      if (existing) {
        if (!existing.connectionIds.includes(connectionId)) existing.connectionIds.push(connectionId);
      } else {
        byId.set(m.id, { ...m, connectionIds: [connectionId] });
      }
    }
  }
  return [...byId.values()];
}
