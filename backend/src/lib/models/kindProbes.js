/**
 * Kind probe registry.
 *
 * One entry per model kind describes how to exercise a model through the
 * internal /api/v1 endpoints and how to judge the response. `pingModelByKind`
 * (routes/models/test/ping.js) is a thin wrapper over this table, so adding a
 * kind means adding one entry here.
 *
 * `validate` receives the already-parsed response and returns
 * `{ ok, error?, verdictNote? }`. HTTP-level failures are handled by the
 * wrapper before validate is called. A probe NEVER throws.
 */

import { getModelImageParams, PROVIDER_MODELS } from "../../../open-sse/config/providerModels.js";
import { getTtsVoicesForModel } from "../../../open-sse/config/ttsModels.js";

export const MIN_PROBE_TIMEOUT_MS = 5000;
export const MAX_PROBE_TIMEOUT_MS = 120000;

const FALLBACK_TIMEOUT_MS = 15000;

// Chat probes must cost almost nothing while still being a real turn. 16 was
// too small for reasoning models: they spent the whole budget on hidden
// thinking and were reported as failures. 32 is still cheap and leaves room
// for the one-word answer; the retry gets more headroom.
export const PROBE_CHAT_MAX_TOKENS = 32;
export const PROBE_CHAT_RETRY_MAX_TOKENS = 256;
export const PROBE_CHAT_PROMPT = "Reply with exactly: ok";
export const PROBE_CHAT_RETRY_PROMPT = "ok";
export const PROBE_IMAGE_PROMPT = "a solid red square";
export const PROBE_TTS_INPUT = "Hello, this is a test.";
export const PROBE_STT_LANGUAGE = "en";

// Header the internal probe path uses to ask the gateway to skip request
// transforms (RTK, caveman, naming filters, forced provider thinking). Only
// honoured together with a valid internal CLI token.
export const INTERNAL_PROBE_HEADER = "x-9r-internal-probe";

// Attribution headers the chat handler attaches to probe responses so a
// failure can name the exact connection and upstream model it used.
export const PROBE_ATTR_HEADERS = Object.freeze({
  connectionId: "x-9r-connection-id",
  connectionName: "x-9r-connection-name",
  upstreamModel: "x-9r-upstream-model",
});

// Optional probe request header: pin the test to one connection instead of
// letting the gateway pick. "Test on this connection" uses it to prove whether
// a specific account serves a model.
export const PROBE_PIN_HEADER = "x-9r-preferred-connection";

export const DEFAULT_TIMEOUT_MS_BY_KIND = Object.freeze({
  llm: 15000,
  chat: 15000,
  imageToText: 15000,
  image: 15000,
  embedding: 15000,
  tts: 30000,
  stt: 30000,
  search: 20000,
  video: 120000,
});

const KIND_ALIASES = Object.freeze({ chat: "llm", websearch: "search" });

export function normalizeProbeKind(kind) {
  const key = String(kind || "llm").trim().toLowerCase();
  return KIND_ALIASES[key] || key;
}

export function getKindProbe(kind) {
  return KIND_PROBES[normalizeProbeKind(kind)] || null;
}

export function getKindTimeoutMs(kind) {
  return DEFAULT_TIMEOUT_MS_BY_KIND[normalizeProbeKind(kind)] || FALLBACK_TIMEOUT_MS;
}

/**
 * Resolve the timeout for one probe. An explicit caller value wins (clamped to
 * the shared bounds); otherwise the per-kind default applies, so a mixed-kind
 * job gets a short timeout for chat and a long one for video.
 */
export function resolveProbeTimeoutMs(kind, timeoutMs) {
  const n = Number(timeoutMs);
  if (Number.isFinite(n) && n > 0) {
    return Math.min(MAX_PROBE_TIMEOUT_MS, Math.max(MIN_PROBE_TIMEOUT_MS, Math.floor(n)));
  }
  return getKindTimeoutMs(kind);
}

export function parseJsonBody(rawText) {
  if (!rawText) return null;
  try {
    return JSON.parse(rawText);
  } catch {
    return null;
  }
}

export function extractErrorDetail(parsed, rawText) {
  return parsed?.error?.message
    || parsed?.msg
    || parsed?.message
    || parsed?.error
    || rawText;
}

function createWavBuffer({ durationMs, amplitude }) {
  const sampleRate = 16000;
  const channels = 1;
  const bitsPerSample = 16;
  const sampleCount = Math.max(1, Math.floor((sampleRate * durationMs) / 1000));
  const dataSize = sampleCount * channels * (bitsPerSample / 8);
  const buffer = new ArrayBuffer(44 + dataSize);
  const view = new DataView(buffer);

  const writeAscii = (offset, value) => {
    for (let i = 0; i < value.length; i += 1) {
      view.setUint8(offset + i, value.charCodeAt(i));
    }
  };

  writeAscii(0, "RIFF");
  view.setUint32(4, 36 + dataSize, true);
  writeAscii(8, "WAVE");
  writeAscii(12, "fmt ");
  view.setUint32(16, 16, true);
  view.setUint16(20, 1, true);
  view.setUint16(22, channels, true);
  view.setUint32(24, sampleRate, true);
  view.setUint32(28, sampleRate * channels * (bitsPerSample / 8), true);
  view.setUint16(32, channels * (bitsPerSample / 8), true);
  view.setUint16(34, bitsPerSample, true);
  writeAscii(36, "data");
  view.setUint32(40, dataSize, true);

  if (amplitude > 0) {
    // 200ms of silence first: some STT providers trim leading audio and would
    // report an empty transcript for an immediately-starting tone.
    const silenceSamples = Math.floor(sampleRate * 0.2);
    for (let i = silenceSamples; i < sampleCount; i += 1) {
      const t = (i - silenceSamples) / sampleRate;
      const sample = Math.sin(2 * Math.PI * 440 * t) * amplitude;
      view.setInt16(44 + i * 2, Math.round(sample * 32767), true);
    }
  }

  return buffer;
}

export function createSilentWavFile() {
  return new Blob([createWavBuffer({ durationMs: 250, amplitude: 0 })], { type: "audio/wav" });
}

// A real 440 Hz tone (0.6 s, 16 kHz mono 16-bit) with 200 ms of leading
// silence. Providers that reject silence accept this as speech; providers
// that cannot transcribe a tone reject it as "no speech", which the verdict
// table reports as not_applicable instead of a model failure.
export function createToneWavFile() {
  return new Blob([createWavBuffer({ durationMs: 600, amplitude: 0.25 })], { type: "audio/wav" });
}

function providerAliasOf(model) {
  const raw = String(model || "");
  const slash = raw.indexOf("/");
  return slash > 0 ? raw.slice(0, slash) : raw;
}

function modelIdOf(model) {
  const raw = String(model || "");
  const slash = raw.indexOf("/");
  return slash > 0 ? raw.slice(slash + 1) : raw;
}

/**
 * Pick a declared voice for a TTS probe. Never invent a voice id: use the
 * model's own declared voice list, then a declared provider TTS entry, then
 * the documented default for the provider family.
 */
export function pickProbeVoice(providerId, modelId) {
  const alias = String(providerId || "").toLowerCase();
  const providerIdLower = alias;
  const candidates = [...new Set([
    alias,
    providerIdLower,
    // `openai-compatible-x` still speaks the OpenAI voice vocabulary.
    alias.replace(/^openai-compatible-/, ""),
  ].filter(Boolean))];

  for (const candidate of candidates) {
    const voices = getTtsVoicesForModel(candidate, modelId);
    if (Array.isArray(voices) && voices.length > 0) {
      const first = voices[0];
      const id = typeof first === "string" ? first : (first?.id || first?.voiceId || first?.name);
      if (id) return String(id);
    }
    const entries = PROVIDER_MODELS[candidate];
    if (Array.isArray(entries)) {
      const ttsEntry = entries.find((entry) => entry?.type === "tts");
      const declared = ttsEntry?.voice || ttsEntry?.voices?.[0]?.id || ttsEntry?.voices?.[0];
      if (declared) return String(declared);
    }
  }

  if (/elevenlabs/.test(alias)) return "21m00Tcm4TlvDq8ikWAM";
  if (/gemini|vertex|google/.test(alias)) return "Kore";
  // OpenAI-compatible providers use the OpenAI voice vocabulary.
  return "alloy";
}

/**
 * Image probe size. Declared options win; otherwise a cheap known-good size
 * for the model family. The probe never sends a size the provider did not
 * declare unless it has to retry, and it records which variant was used.
 */
export function resolveImageProbeSize(providerId, modelId) {
  const alias = String(providerId || "").toLowerCase();
  const defs = getModelImageParams(alias, modelId);
  const sizeDef = Array.isArray(defs) ? defs.find((def) => def?.name === "size") : null;
  if (sizeDef) {
    if (Array.isArray(sizeDef.validValues) && sizeDef.validValues.length > 0) {
      return String(sizeDef.validValues[0]);
    }
    if (typeof sizeDef.default === "string" && sizeDef.default) return sizeDef.default;
  }
  const text = `${alias} ${String(modelId || "")}`.toLowerCase();
  if (/dall-?e/.test(text)) return "256x256";
  // FLUX / Qwen and most OpenAI-compatible image providers accept 512x512.
  return "512x512";
}

const VIDEO_HANDLE_KEYS = [
  "id",
  "jobId",
  "job_id",
  "taskId",
  "task_id",
  "url",
  "video_url",
  "videoUrl",
  "status",
];

function hasVideoHandle(parsed) {
  if (!parsed || typeof parsed !== "object") return false;
  const candidates = [
    parsed,
    parsed.data,
    parsed.output,
    Array.isArray(parsed.data) ? parsed.data[0] : null,
  ];
  return candidates.some((candidate) => candidate
    && typeof candidate === "object"
    && VIDEO_HANDLE_KEYS.some((key) => candidate[key] !== undefined
      && candidate[key] !== null
      && candidate[key] !== ""));
}

function hasProviderErrorStatus(parsed) {
  const providerStatus = parsed?.status;
  if (providerStatus === undefined || providerStatus === null) return false;
  const normalized = String(providerStatus).toLowerCase();
  if (["failed", "error", "cancelled", "canceled", "rejected"].includes(normalized)) return true;
  if (normalized !== "200" && normalized !== "0" && /^\d+$/.test(normalized) && Number(normalized) >= 400) {
    return true;
  }
  return false;
}

function isNonEmptyString(value) {
  return typeof value === "string" && value.trim().length > 0;
}

function looksLikeHtml(rawText, contentType = "") {
  if (/text\/html/i.test(String(contentType || ""))) return true;
  const trimmed = String(rawText || "").trimStart().slice(0, 80).toLowerCase();
  return trimmed.startsWith("<!doctype html") || trimmed.startsWith("<html");
}

// The chat request body and the response verdict are exported so every test
// path uses the same definition: the internal batch/single-model probe, and
// the provider connection test's chat fallback.
export function buildChatProbeBody(model, attempt = 0, options = {}) {
  const retry = attempt > 0;
  const maxTokens = retry ? PROBE_CHAT_RETRY_MAX_TOKENS : PROBE_CHAT_MAX_TOKENS;
  const useFallbackShape = Number(options.variant || 0) > 0;
  const body = {
    model,
    ...(useFallbackShape ? { max_completion_tokens: maxTokens } : { max_tokens: maxTokens, temperature: 0 }),
    stream: false,
    messages: [{ role: "user", content: retry ? PROBE_CHAT_RETRY_PROMPT : PROBE_CHAT_PROMPT }],
  };
  // Only when the model declares reasoning support. Sending reasoning_effort
  // to a non-reasoning model is a real 400 on several providers.
  if (options.reasoningDeclared === true) body.reasoning_effort = "low";
  return body;
}

function textOf(value) {
  if (typeof value === "string") return value;
  if (Array.isArray(value)) {
    return value.map((part) => (typeof part === "string" ? part : part?.text || "")).join("");
  }
  return "";
}

export function validateChatProbeResponse(parsed) {
  if (!parsed || typeof parsed !== "object") {
    return { ok: false, error: "Provider returned no completion choices for this model" };
  }
  const providerStatus = parsed?.status;
  const hasProviderErrorStatus = providerStatus !== undefined
    && providerStatus !== null
    && String(providerStatus) !== "200"
    && String(providerStatus) !== "0";
  if (hasProviderErrorStatus && (parsed?.msg || parsed?.message)) {
    return {
      ok: false,
      error: `Provider status ${providerStatus}: ${String(parsed.msg || parsed.message).slice(0, 240)}`,
    };
  }
  if (parsed?.error) {
    const providerError = parsed.error?.message || parsed.error || "Provider returned an error";
    return { ok: false, error: String(providerError).slice(0, 240) };
  }

  // Fallback support if an upstream returned raw Anthropic or Gemini shapes
  if (!Array.isArray(parsed?.choices)) {
    if (Array.isArray(parsed?.content)) {
      const text = textOf(parsed.content).trim();
      if (text) return { ok: true, verdictNote: `Answered: ${text.slice(0, 60)}` };
      const thinking = parsed.content.filter((b) => b?.type === "thinking").map((b) => b?.thinking || "").join("").trim();
      if (thinking) return { ok: true, verdictNote: "Returned reasoning content (model is reasoning-capable)" };
      if (parsed.stop_reason === "max_tokens") {
        return { ok: true, verdictNote: "Hit the token budget before emitting text (finish_reason: length)" };
      }
    }
    const candidateText = parsed?.candidates?.[0]?.content?.parts?.map((p) => p?.text || "").join("").trim();
    if (candidateText) return { ok: true, verdictNote: `Answered: ${candidateText.slice(0, 60)}` };
    return { ok: false, error: "Provider returned no completion choices for this model" };
  }

  if (parsed.choices.length === 0) {
    return { ok: false, error: "Provider returned no completion choices for this model" };
  }

  const choice = parsed.choices[0] || {};
  const message = choice.message || choice.delta || {};
  const content = textOf(message.content).trim();
  if (content) {
    return { ok: true, verdictNote: `Answered: ${content.slice(0, 60)}` };
  }

  const reasoning = textOf(
    message.reasoning_content
    || message.reasoning
    || choice.reasoning_content
    || choice.reasoning
  ).trim();
  if (reasoning) {
    return { ok: true, verdictNote: "Returned reasoning content (model is reasoning-capable)" };
  }

  if (Array.isArray(message.tool_calls) && message.tool_calls.length > 0) {
    return { ok: true, verdictNote: "Returned tool call response" };
  }

  // A reasoning model can spend the whole budget before emitting text. It
  // still answered the request, so the provider is reachable and working.
  if (choice.finish_reason === "length") {
    return { ok: true, verdictNote: "Hit the token budget before emitting text (finish_reason: length)" };
  }

  return {
    ok: false,
    error: "Provider answered with no content, no reasoning and no length finish_reason",
  };
}

const chatProbe = {
  timeoutMs: DEFAULT_TIMEOUT_MS_BY_KIND.llm,
  requestVariants: 2,
  async build({ model, attempt = 0, variant = 0, options = {} }) {
    return {
      path: "/api/v1/chat/completions",
      method: "POST",
      body: buildChatProbeBody(model, attempt, { ...options, variant }),
    };
  },
  validate({ parsed }) {
    return validateChatProbeResponse(parsed);
  },
};

export const KIND_PROBES = {
  // `chat` is a documented alias of `llm`; normalizeProbeKind maps it here.
  llm: chatProbe,
  // Image-to-text models run on the chat route; unchanged behaviour.
  imagetotext: chatProbe,

  image: {
    timeoutMs: DEFAULT_TIMEOUT_MS_BY_KIND.image,
    // Variant 0: declared/fallback size. Variant 1: 512x512. Variant 2: no
    // size. The wrapper only advances on a 400/422 that names size/dimension/
    // aspect, so a genuine provider failure is never retried three times.
    requestVariants: 3,
    build({ model, variant = 0 }) {
      const provider = providerAliasOf(model);
      const id = modelIdOf(model);
      const body = { model, prompt: PROBE_IMAGE_PROMPT, n: 1, response_format: "url" };
      let size = null;
      if (variant === 0) size = resolveImageProbeSize(provider, id);
      else if (variant === 1) size = "512x512";
      if (size) body.size = size;
      return {
        path: "/api/v1/images/generations",
        method: "POST",
        body,
        verdictNote: size ? `Requested ${size}` : "Requested without a size parameter",
      };
    },
    validate({ parsed, rawText = "", contentType = "" }) {
      if (looksLikeHtml(rawText, contentType)) {
        return { ok: false, error: "Provider returned HTML instead of an image payload" };
      }
      if (parsed?.error) {
        return { ok: false, error: String(parsed.error?.message || parsed.error).slice(0, 240) };
      }
      if (hasProviderErrorStatus(parsed)) {
        return { ok: false, error: `Provider returned error status: ${String(parsed.status).slice(0, 60)}` };
      }
      if (Array.isArray(parsed?.choices)) {
        return { ok: false, error: "Provider returned a chat completion instead of an image payload" };
      }
      const first = Array.isArray(parsed?.data) ? parsed.data[0] : null;
      const hasUrl = isNonEmptyString(first?.url);
      const hasB64 = isNonEmptyString(first?.b64_json);
      if (!first || (!hasUrl && !hasB64)) {
        if (parsed?.id || parsed?.jobId || parsed?.job_id || parsed?.taskId || parsed?.task_id) {
          return { ok: false, error: "Provider returned an async job id without image output" };
        }
        return { ok: false, error: "Provider returned no image URL or base64 data for this model" };
      }
      return { ok: true };
    },
  },

  embedding: {
    timeoutMs: DEFAULT_TIMEOUT_MS_BY_KIND.embedding,
    build({ model }) {
      return {
        path: "/api/v1/embeddings",
        method: "POST",
        body: { model, input: "test" },
      };
    },
    validate({ parsed, rawText = "", contentType = "" }) {
      if (looksLikeHtml(rawText, contentType)) {
        return { ok: false, error: "Provider returned HTML instead of embedding data" };
      }
      if (parsed?.error) {
        return { ok: false, error: String(parsed.error?.message || parsed.error).slice(0, 240) };
      }
      if (hasProviderErrorStatus(parsed)) {
        return { ok: false, error: `Provider returned error status: ${String(parsed.status).slice(0, 60)}` };
      }
      const firstVector = parsed?.data?.[0]?.embedding;
      const hasEmbedding = Array.isArray(parsed?.data)
        && parsed.data.length > 0
        && Array.isArray(firstVector)
        && firstVector.length > 0;
      if (!hasEmbedding) {
        return { ok: false, error: "Provider returned no embedding data" };
      }
      return { ok: true };
    },
  },

  tts: {
    timeoutMs: DEFAULT_TIMEOUT_MS_BY_KIND.tts,
    readAs: "arrayBuffer",
    build({ model }) {
      const provider = providerAliasOf(model);
      return {
        path: "/api/v1/audio/speech",
        method: "POST",
        body: {
          model,
          input: PROBE_TTS_INPUT,
          voice: pickProbeVoice(provider, modelIdOf(model)),
          response_format: "mp3",
        },
      };
    },
    validate({ bytes, parsed, rawText = "", contentType = "" }) {
      if (looksLikeHtml(rawText, contentType)) {
        return { ok: false, error: "Provider returned HTML instead of audio data" };
      }
      if (parsed && typeof parsed === "object") {
        if (parsed.error) {
          return { ok: false, error: String(parsed.error?.message || parsed.error).slice(0, 240) };
        }
        if (hasProviderErrorStatus(parsed)) {
          return { ok: false, error: `Provider returned error status: ${String(parsed.status).slice(0, 60)}` };
        }
        const hasJsonAudio = isNonEmptyString(parsed.audio)
          || isNonEmptyString(parsed.audio_url)
          || isNonEmptyString(parsed.url)
          || isNonEmptyString(parsed.b64_json);
        if (!hasJsonAudio) {
          const detail = parsed.message || parsed.msg;
          return {
            ok: false,
            error: detail
              ? `Provider returned JSON instead of audio: ${String(detail).slice(0, 200)}`
              : "Provider returned JSON with no audio data for this model",
          };
        }
        return { ok: true };
      }
      if (bytes <= 0) {
        return { ok: false, error: "Provider returned no audio data for this model" };
      }
      if (/text\/plain/i.test(String(contentType || ""))) {
        return { ok: false, error: "Provider returned plain text instead of audio data" };
      }
      return { ok: true };
    },
  },

  stt: {
    timeoutMs: DEFAULT_TIMEOUT_MS_BY_KIND.stt,
    build({ model }) {
      const form = new FormData();
      form.append("file", createToneWavFile(), "test.wav");
      form.append("model", model);
      form.append("language", PROBE_STT_LANGUAGE);
      form.append("response_format", "json");
      return { path: "/api/v1/audio/transcriptions", method: "POST", form };
    },
    // A 2xx means the provider accepted real audio and answered with a
    // transcript shape. An empty transcript string is valid for a tone.
    validate({ parsed, rawText = "", contentType = "" }) {
      if (looksLikeHtml(rawText, contentType)) {
        return { ok: false, error: "Provider returned HTML instead of a transcription payload" };
      }
      if (parsed && typeof parsed === "object") {
        if (parsed.error) {
          return { ok: false, error: String(parsed.error?.message || parsed.error).slice(0, 240) };
        }
        if (hasProviderErrorStatus(parsed)) {
          return { ok: false, error: `Provider returned error status: ${String(parsed.status).slice(0, 60)}` };
        }
        if (typeof parsed.text === "string" || typeof parsed.transcript === "string") {
          return { ok: true };
        }
        if (Array.isArray(parsed.segments)) {
          return { ok: true };
        }
        return { ok: false, error: "Provider returned no transcription text field for this model" };
      }
      if (/text\/plain/i.test(String(contentType || ""))) {
        return { ok: true };
      }
      return { ok: false, error: "Provider returned an invalid transcription response" };
    },
  },

  video: {
    timeoutMs: DEFAULT_TIMEOUT_MS_BY_KIND.video,
    build({ model }) {
      return {
        path: "/api/v1/video/generations",
        method: "POST",
        // `duration` is sent only when the provider declares duration options.
        // None do today, so omitting it avoids a guaranteed 400.
        body: { model, prompt: "a red dot", size: "512x512" },
      };
    },
    // A video job is accepted once the provider hands back a job id or URL;
    // we deliberately do not poll for completion.
    validate({ parsed, rawText = "", contentType = "" }) {
      if (looksLikeHtml(rawText, contentType)) {
        return { ok: false, error: "Provider returned HTML instead of a video payload" };
      }
      if (parsed?.error) {
        return { ok: false, error: String(parsed.error?.message || parsed.error).slice(0, 240) };
      }
      if (hasProviderErrorStatus(parsed)) {
        return { ok: false, error: `Provider returned failed video status: ${String(parsed.status).slice(0, 60)}` };
      }
      if (!hasVideoHandle(parsed)) {
        return { ok: false, error: "Provider returned no video job id or URL" };
      }
      return { ok: true };
    },
  },

  search: {
    timeoutMs: DEFAULT_TIMEOUT_MS_BY_KIND.search,
    build({ model }) {
      // For search providers the provider itself is the model: the endpoint
      // resolves `body.model` (or `body.provider`) to a provider alias.
      const providerAlias = providerAliasOf(model);
      return {
        path: "/api/v1/search",
        method: "POST",
        body: { model: providerAlias, query: "test", max_results: 3 },
      };
    },
    validate({ parsed, rawText = "", contentType = "" }) {
      if (looksLikeHtml(rawText, contentType)) {
        return { ok: false, error: "Provider returned HTML instead of search results" };
      }
      if (parsed?.error) {
        return { ok: false, error: String(parsed.error?.message || parsed.error).slice(0, 240) };
      }
      if (hasProviderErrorStatus(parsed)) {
        return { ok: false, error: `Provider returned error status: ${String(parsed.status).slice(0, 60)}` };
      }
      // Some providers answer in prose instead of a results array.
      if (Array.isArray(parsed?.results)) return { ok: true };
      if (typeof parsed?.answer === "string" && parsed.answer.trim()) return { ok: true, verdictNote: "Answered with an answer text" };
      if (typeof parsed?.text === "string" && parsed.text.trim()) return { ok: true, verdictNote: "Answered with a text payload" };
      return { ok: false, error: "Provider returned no search results or answer payload" };
    },
  },
};
