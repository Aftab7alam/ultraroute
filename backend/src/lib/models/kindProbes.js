/**
 * Kind probe registry.
 *
 * One entry per model kind describes how to exercise a model through the
 * internal /api/v1 endpoints and how to judge the response. `pingModelByKind`
 * (routes/models/test/ping.js) is a thin wrapper over this table, so adding a
 * kind means adding one entry here.
 *
 * `validate` receives the already-parsed response and returns `{ ok, error? }`.
 * HTTP-level failures are handled by the wrapper before validate is called.
 */

export const MIN_PROBE_TIMEOUT_MS = 5000;
export const MAX_PROBE_TIMEOUT_MS = 120000;

const FALLBACK_TIMEOUT_MS = 15000;

// Chat probes must cost almost nothing while still being a real turn.
export const PROBE_CHAT_MAX_TOKENS = 16;
export const PROBE_CHAT_PROMPT = "Reply with the single word: ok";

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

export function createSilentWavFile() {
  const sampleRate = 16000;
  const channels = 1;
  const bitsPerSample = 16;
  const durationMs = 250;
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

  return new Blob([buffer], { type: "audio/wav" });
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

// The chat request body and the response verdict are exported so every test
// path uses the same definition: the internal batch/single-model probe, and
// the provider connection test's chat fallback.
export function buildChatProbeBody(model, attempt = 0) {
  // Reasoning models can burn the entire budget on hidden thinking. 16
  // tokens is still cheap but leaves room for a real one-word answer.
  const content = attempt > 0 ? "ok" : PROBE_CHAT_PROMPT;
  return {
    model,
    max_tokens: PROBE_CHAT_MAX_TOKENS,
    temperature: 0,
    stream: false,
    messages: [{ role: "user", content }],
  };
}

export function validateChatProbeResponse(parsed) {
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
  if (!Array.isArray(parsed?.choices)) {
    return { ok: false, error: "Provider returned no completion choices for this model" };
  }
  // A 200 with an explicit empty choices array is a valid answer from a
  // reasoning model that hit max_tokens before emitting text — not a failure.
  return { ok: true };
}

const chatProbe = {
  timeoutMs: DEFAULT_TIMEOUT_MS_BY_KIND.llm,
  build({ model, attempt = 0 }) {
    return {
      path: "/api/v1/chat/completions",
      method: "POST",
      body: buildChatProbeBody(model, attempt),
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
    build({ model }) {
      return {
        path: "/api/v1/images/generations",
        method: "POST",
        body: { model, prompt: "test" },
      };
    },
    validate({ parsed }) {
      if (!Array.isArray(parsed?.data) || parsed.data.length === 0) {
        return { ok: false, error: "Provider returned no image data for this model" };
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
    validate({ parsed }) {
      const hasEmbedding = Array.isArray(parsed?.data)
        && parsed.data.length > 0
        && Array.isArray(parsed.data[0]?.embedding);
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
      return {
        path: "/api/v1/audio/speech",
        method: "POST",
        body: { model, input: "Test audio." },
      };
    },
    validate({ bytes }) {
      if (!bytes) {
        return { ok: false, error: "Provider returned no audio data for this model" };
      }
      return { ok: true };
    },
  },

  stt: {
    timeoutMs: DEFAULT_TIMEOUT_MS_BY_KIND.stt,
    build({ model }) {
      const form = new FormData();
      form.append("file", createSilentWavFile(), "test.wav");
      form.append("model", model);
      return { path: "/api/v1/audio/transcriptions", method: "POST", form };
    },
    // Silence legitimately transcribes to nothing, so HTTP 2xx is a pass.
    validate() {
      return { ok: true };
    },
  },

  video: {
    timeoutMs: DEFAULT_TIMEOUT_MS_BY_KIND.video,
    build({ model }) {
      return {
        path: "/api/v1/video/generations",
        method: "POST",
        body: { model, prompt: "a red dot", size: "480x480", duration: 2 },
      };
    },
    // A video job is accepted once the provider hands back a job id or URL;
    // we deliberately do not poll for completion.
    validate({ parsed }) {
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
      const raw = String(model || "");
      const providerAlias = raw.includes("/") ? raw.slice(0, raw.indexOf("/")) : raw;
      return {
        path: "/api/v1/search",
        method: "POST",
        body: { model: providerAlias, query: "test", max_results: 1 },
      };
    },
    validate({ parsed }) {
      if (!Array.isArray(parsed?.results)) {
        return { ok: false, error: "Provider returned no search results payload" };
      }
      return { ok: true };
    },
  },
};
