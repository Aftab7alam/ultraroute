// Provider health diagnostics helpers.
//
// The Provider Health page runs a four-step ladder per connection:
//   1. reachability — does the base-URL host answer any HTTP request (<3 s)?
//   2. base URL     — the normalised URL every request will actually use
//   3. auth         — provider-specific credential check (testSingleConnection)
//   4. completion   — one real 16-token call on a cheap model
//
// Static parts (URL shape, token expiry, cooldowns, cURL) live here and stay
// side-effect free so they are unit-testable without a DB or network.

import {
  AI_PROVIDERS,
  isOpenAICompatibleProvider,
  isAnthropicCompatibleProvider,
  isCustomEmbeddingProvider,
} from "../../shared/constants/providers.js";
import { PROVIDER_ENDPOINTS } from "../../shared/constants/config.js";
import { PROVIDERS } from "../../../open-sse/config/providers.js";
import { getModelsByProviderId } from "../../../open-sse/config/providerModels.js";
import {
  buildCompatibleChatUrl,
  buildCompatibleEmbeddingsUrl,
  buildCompatibleModelsUrl,
  normalizeCompatibleBaseUrl,
} from "../net/compatibleUrl.js";
import {
  buildChatProbeBody,
  PROBE_CHAT_MAX_TOKENS,
  PROBE_CHAT_PROMPT,
  validateChatProbeResponse,
} from "../models/kindProbes.js";

export const MODEL_LOCK_PREFIX = "modelLock_";
export const REACHABILITY_TIMEOUT_MS = 3000;
export const COMPLETION_TIMEOUT_MS = 15000;
export const TOKEN_EXPIRY_WARNING_MS = 10 * 60 * 1000;
export const MAX_MESSAGE_LENGTH = 300;

const SERVICE_ENDPOINT_KEYS = [
  "ttsConfig",
  "sttConfig",
  "embeddingConfig",
  "imageConfig",
  "videoConfig",
  "musicConfig",
  "searchConfig",
  "fetchConfig",
];

export function truncateMessage(value, max = MAX_MESSAGE_LENGTH) {
  if (value === undefined || value === null) return null;
  const text = typeof value === "string" ? value : String(value?.message || value);
  return text.length > max ? `${text.slice(0, max)}…` : text;
}

export function isCompatibleProviderId(providerId) {
  return isOpenAICompatibleProvider(providerId)
    || isAnthropicCompatibleProvider(providerId)
    || isCustomEmbeddingProvider(providerId);
}

/** Granular compatible type, mirroring lib/net/compatibleUrl builders. */
export function compatibleKindOf(providerId) {
  if (isAnthropicCompatibleProvider(providerId)) return "anthropic";
  if (isCustomEmbeddingProvider(providerId)) return "embedding";
  return "openai";
}

/** Active model cooldowns stored on the connection row (`modelLock_*`). */
export function getConnectionCooldowns(connection, now = Date.now()) {
  return Object.entries(connection || {})
    .filter(([key, value]) => key.startsWith(MODEL_LOCK_PREFIX) && value)
    .map(([key, value]) => ({
      model: key.slice(MODEL_LOCK_PREFIX.length) || "__all",
      until: value,
      active: Number.isFinite(new Date(value).getTime()) && new Date(value).getTime() > now,
    }))
    .filter((lock) => lock.active);
}

/** Token expiry for OAuth/cookie connections; `none` for API keys. */
export function getTokenState(connection, now = Date.now()) {
  const raw = connection?.expiresAt ?? connection?.expires_at ?? null;
  const expiresAtMs = raw ? new Date(raw).getTime() : null;
  if (!raw || !Number.isFinite(expiresAtMs)) {
    return { expiresAt: null, expiresInMs: null, status: "none", expired: false };
  }
  const expiresInMs = expiresAtMs - now;
  const expired = expiresInMs <= 0;
  const status = expired
    ? "expired"
    : expiresInMs <= TOKEN_EXPIRY_WARNING_MS ? "expiring" : "ok";
  return {
    expiresAt: new Date(expiresAtMs).toISOString(),
    expiresInMs,
    status,
    expired,
  };
}

/** Health of one connection from stored state (no network). */
export function connectionHealthState(connection, now = Date.now()) {
  if (!connection) return "unknown";
  const token = getTokenState(connection, now);
  if (token.expired) return "error";
  if (connection.testStatus === "unavailable") {
    // A connection cooling down is still usable after the lock expires.
    return getConnectionCooldowns(connection, now).length > 0 ? "warning" : "error";
  }
  if (connection.testStatus === "error" || connection.testStatus === "expired") {
    return "error";
  }
  if (connection.testStatus === "active" || connection.testStatus === "success" || connection.testStatus === "ok") {
    return "ok";
  }
  if (getConnectionCooldowns(connection, now).length > 0) return "warning";
  return "unknown";
}

/** Provider-level rollup used by the badges/strip. */
export function summarizeProviderHealth(connections, now = Date.now()) {
  if (!Array.isArray(connections) || connections.length === 0) return "unknown";
  const states = connections.map((connection) => connectionHealthState(connection, now));
  if (states.every((state) => state === "ok")) return "ok";
  if (states.some((state) => state === "error")) {
    return states.some((state) => state === "ok" || state === "warning") ? "warning" : "error";
  }
  if (states.some((state) => state === "warning")) return "warning";
  return "unknown";
}

export function providerDisplayName(providerId, connections = []) {
  const customName = connections.find((connection) => connection?.providerSpecificData?.nodeName)
    ?.providerSpecificData?.nodeName;
  if (customName) return customName;
  return AI_PROVIDERS[providerId]?.name || providerId;
}

export function connectionDisplayName(connection) {
  if (!connection) return "";
  return connection.name
    || connection.email
    || connection.providerSpecificData?.nodeName
    || AI_PROVIDERS[connection.provider]?.name
    || connection.id;
}

/** Built-in base URL, honouring a per-connection override when present. */
export function builtinBaseUrl(providerId, providerSpecificData = {}) {
  const override = String(providerSpecificData?.baseUrl || "").trim();
  if (override) return override;
  const fromConfig = PROVIDERS[providerId]?.baseUrl;
  if (fromConfig) return fromConfig;
  const fromEndpoints = PROVIDER_ENDPOINTS[providerId];
  if (fromEndpoints) return fromEndpoints;
  const entry = AI_PROVIDERS[providerId];
  for (const key of SERVICE_ENDPOINT_KEYS) {
    const url = entry?.[key]?.baseUrl;
    if (url && /^https?:\/\//i.test(url)) return url;
  }
  return "";
}

/** `<base>/models` for a provider endpoint, used by auth curl snippets. */
export function modelsUrlForBuiltin(rawUrl) {
  const value = String(rawUrl || "").trim().replace(/\/+$/, "");
  if (!value) return "";
  if (/\/models$/i.test(value)) return value;
  const stripped = value.replace(/\/(chat\/completions|completions|messages|responses|embeddings)$/i, "");
  return stripped === value ? value : `${stripped}/models`;
}

/**
 * Everything needed to print and reuse the exact URL for a connection.
 * Compatible nodes are normalised; built-ins carry fixed catalog URLs.
 */
export function describeConnectionBaseUrl(connection) {
  const providerId = connection?.provider || "";
  const providerSpecificData = connection?.providerSpecificData || {};

  if (isCompatibleProviderId(providerId)) {
    const configured = String(providerSpecificData.baseUrl || "").trim();
    const normalized = normalizeCompatibleBaseUrl(configured);
    const kind = compatibleKindOf(providerId);
    return {
      kind,
      compatible: true,
      configured,
      normalized,
      changed: !!normalized && normalized !== configured,
      valid: !!normalized,
      modelsUrl: buildCompatibleModelsUrl(configured, providerId),
      chatUrl: kind === "embedding"
        ? buildCompatibleEmbeddingsUrl(configured)
        : buildCompatibleChatUrl(configured, providerId),
    };
  }

  const configured = builtinBaseUrl(providerId, providerSpecificData);
  return {
    kind: "builtin",
    compatible: false,
    configured,
    normalized: configured,
    changed: false,
    valid: !!configured,
    modelsUrl: modelsUrlForBuiltin(configured),
    chatUrl: configured,
  };
}

export function originOf(rawUrl) {
  try {
    return new URL(rawUrl).origin;
  } catch {
    return "";
  }
}

function fetchErrorCode(error) {
  return error?.cause?.code || error?.cause?.errno || error?.code || error?.name || null;
}

const NETWORK_HINTS = {
  ENOTFOUND: "DNS lookup failed",
  EAI_AGAIN: "DNS lookup failed",
  ECONNREFUSED: "Connection refused",
  ECONNRESET: "Connection reset",
  EHOSTUNREACH: "Host unreachable",
  ETIMEDOUT: "Connection timed out",
  CERT_HAS_EXPIRED: "TLS certificate expired",
  DEPTH_ZERO_SELF_SIGNED_CERT: "Self-signed TLS certificate",
  UNABLE_TO_VERIFY_LEAF_SIGNATURE: "TLS certificate could not be verified",
};

export function describeFetchFailure(error, timeoutMs) {
  if (error?.name === "TimeoutError" || error?.name === "AbortError") {
    return `Timed out after ${timeoutMs} ms`;
  }
  const code = fetchErrorCode(error);
  const hint = NETWORK_HINTS[code];
  if (hint) return `${hint}${code ? ` (${code})` : ""}`;
  return truncateMessage(error?.cause?.message || error?.message || "Network request failed");
}

/**
 * Step 1: any HTTP answer from the base-URL origin proves DNS/TCP/TLS work.
 * A 401/403/404 still counts — the credential check is step 3.
 */
export async function checkReachability(rawUrl, {
  timeoutMs = REACHABILITY_TIMEOUT_MS,
  fetchImpl = fetch,
} = {}) {
  const url = originOf(rawUrl);
  if (!url) {
    return { ok: false, url: null, httpStatus: null, latencyMs: 0, error: "No reachable host in the base URL" };
  }
  const started = Date.now();
  try {
    const res = await fetchImpl(url, {
      method: "HEAD",
      redirect: "follow",
      signal: AbortSignal.timeout(timeoutMs),
    });
    return {
      ok: true,
      url,
      httpStatus: res.status,
      latencyMs: Date.now() - started,
      error: null,
    };
  } catch (error) {
    return {
      ok: false,
      url,
      httpStatus: null,
      latencyMs: Date.now() - started,
      error: describeFetchFailure(error, timeoutMs),
      errorCode: fetchErrorCode(error),
    };
  }
}

/**
 * Cheapest known model for a connection: explicit default first, then the
 * provider catalog (first model is the cheapest by convention).
 */
export function pickProbeModel(connection, providerId = connection?.provider) {
  const explicit = String(connection?.defaultModel || "").trim();
  if (explicit) return explicit;
  const models = getModelsByProviderId(providerId);
  return models?.[0]?.id || null;
}

async function readJsonResponse(res) {
  const text = await res.text().catch(() => "");
  if (!text) return { parsed: null, text: "" };
  try {
    return { parsed: JSON.parse(text), text };
  } catch {
    return { parsed: null, text };
  }
}

function errorFromBody(parsed, rawText) {
  const detail = parsed?.error?.message
    || parsed?.error
    || parsed?.message
    || parsed?.msg
    || rawText;
  return truncateMessage(detail || "Provider returned an error");
}

function authHeadersFor(connection, kind) {
  const key = connection?.apiKey || connection?.accessToken || "";
  const headers = { "Content-Type": "application/json" };
  if (!key) return headers;
  if (kind === "anthropic") {
    headers["x-api-key"] = key;
    headers["anthropic-version"] = "2023-06-01";
    headers["Authorization"] = `Bearer ${key}`;
  } else {
    headers["Authorization"] = `Bearer ${key}`;
  }
  return headers;
}

/**
 * Step 4 for custom (compatible) providers: a direct, minimal call.
 * `fetchImpl` lets the caller reuse the connection's proxy configuration.
 */
export async function probeCompatibleCompletion({
  connection,
  descriptor = describeConnectionBaseUrl(connection),
  model,
  fetchImpl = fetch,
  timeoutMs = COMPLETION_TIMEOUT_MS,
} = {}) {
  if (!descriptor?.valid) {
    return { status: "skipped", error: "Base URL is not valid", model: model || null };
  }
  if (!model) {
    return { status: "skipped", error: "No model configured for this connection", model: null };
  }

  const started = Date.now();
  const kind = descriptor.kind;
  try {
    let url;
    let body;
    let headers = authHeadersFor(connection, kind);

    if (kind === "embedding") {
      url = descriptor.chatUrl;
      body = { model, input: "test" };
    } else if (kind === "anthropic") {
      url = descriptor.chatUrl;
      body = {
        model,
        max_tokens: PROBE_CHAT_MAX_TOKENS,
        messages: [{ role: "user", content: PROBE_CHAT_PROMPT }],
      };
    } else {
      url = descriptor.chatUrl;
      body = buildChatProbeBody(model);
    }

    if (!url) {
      return { status: "failed", error: "Base URL is not valid", model, latencyMs: 0 };
    }

    const res = await fetchImpl(url, {
      method: "POST",
      headers,
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(timeoutMs),
    });
    const { parsed, text } = await readJsonResponse(res);
    const latencyMs = Date.now() - started;

    if (!res.ok) {
      return {
        status: "failed",
        httpStatus: res.status,
        error: `HTTP ${res.status}: ${errorFromBody(parsed, text)}`,
        model,
        latencyMs,
      };
    }

    if (kind === "embedding") {
      const hasEmbedding = Array.isArray(parsed?.data)
        && parsed.data.length > 0
        && Array.isArray(parsed.data[0]?.embedding);
      return {
        status: hasEmbedding ? "ok" : "failed",
        httpStatus: res.status,
        error: hasEmbedding ? null : "Provider returned no embedding data",
        model,
        latencyMs,
      };
    }

    if (kind === "anthropic") {
      const hasContent = Array.isArray(parsed?.content);
      return {
        status: hasContent ? "ok" : "failed",
        httpStatus: res.status,
        error: hasContent ? null : errorFromBody(parsed, text) || "Provider returned no message content",
        model,
        latencyMs,
      };
    }

    const verdict = validateChatProbeResponse(parsed);
    return {
      status: verdict.ok ? "ok" : "failed",
      httpStatus: res.status,
      error: verdict.ok ? null : verdict.error,
      model,
      latencyMs,
    };
  } catch (error) {
    return {
      status: "failed",
      httpStatus: null,
      error: describeFetchFailure(error, timeoutMs),
      model,
      latencyMs: Date.now() - started,
    };
  }
}

/**
 * Copy-safe cURL for a bug report. Secrets are always placeholders.
 */
export function buildConnectionCurl(connection, descriptor = describeConnectionBaseUrl(connection)) {
  if (!descriptor?.valid) return null;
  const model = pickProbeModel(connection) || "<model>";

  if (descriptor.kind === "embedding") {
    return `curl -sS '${descriptor.chatUrl}' \\\n  -H 'Authorization: Bearer $API_KEY' \\\n  -H 'Content-Type: application/json' \\\n  -d '${JSON.stringify({ model, input: "test" })}'`;
  }

  if (descriptor.kind === "anthropic") {
    return `curl -sS '${descriptor.chatUrl}' \\\n  -H 'x-api-key: $ANTHROPIC_API_KEY' \\\n  -H 'anthropic-version: 2023-06-01' \\\n  -H 'Content-Type: application/json' \\\n  -d '${JSON.stringify({ model, max_tokens: PROBE_CHAT_MAX_TOKENS, messages: [{ role: "user", content: PROBE_CHAT_PROMPT }] })}'`;
  }

  if (descriptor.kind === "openai") {
    return `curl -sS '${descriptor.chatUrl}' \\\n  -H 'Authorization: Bearer $API_KEY' \\\n  -H 'Content-Type: application/json' \\\n  -d '${JSON.stringify(buildChatProbeBody(model))}'`;
  }

  const modelsUrl = descriptor.modelsUrl || descriptor.normalized;
  return `curl -sS '${modelsUrl}' -H 'Authorization: Bearer $YOUR_TOKEN'`;
}
