import { classifyTestError } from "./testBatch.js";

/**
 * Compatibility readiness and secret-safe probe helpers.
 *
 * Rules:
 * - Readiness has exactly one reason sentence and an ordered check list; the
 *   first blocking fact wins.
 * - A missing key/connection is not a model failure, so those states are
 *   distinct from "blocked"/"disabled"/"cooldown".
 * - A secret is never returned in full: shorter values are fully masked,
 *   longer values keep the first 6 and last 4 characters.
 */

export const MODEL_LOCK_PREFIX = "modelLock_";

export function maskSecret(secret) {
  const value = String(secret || "");
  if (!value) return null;
  if (value.length <= 12) return "••••••••";
  return `${value.slice(0, 6)}…${value.slice(-4)}`;
}

export function activeLocks(connection, modelId) {
  const now = Date.now();
  const out = [];
  for (const [key, value] of Object.entries(connection || {})) {
    if (!key.startsWith(MODEL_LOCK_PREFIX) || !value) continue;
    const lockedModel = key.slice(MODEL_LOCK_PREFIX.length);
    if (lockedModel !== modelId && lockedModel !== "__all") continue;
    const until = new Date(value).getTime();
    if (Number.isFinite(until) && until > now) out.push({ model: lockedModel, until: value });
  }
  return out;
}

function connectionUnavailable(connection) {
  if (connection?.testStatus !== "unavailable") return null;
  const code = classifyTestError({ status: connection.lastErrorStatus ?? null, error: connection.lastError });
  if (code === "auth") return "auth";
  if (code === "billing") return "billing";
  return "unavailable";
}

export function buildReadiness({ hidden, blocked, disabled, connections, modelId, provider, providerId }) {
  const checks = [];
  const add = (name, ok, detail) => checks.push({ name, ok, detail });

  add("Not blocked", !blocked, blocked ? "This model is blocked and rejected at request time." : "Not blocked.");
  add("Not disabled", !disabled, disabled ? "This model is disabled in settings." : "Not disabled.");
  if (blocked) {
    return { status: "blocked", reason: "This model is blocked: requests to it are rejected.", checks };
  }
  if (disabled) {
    return { status: "disabled", reason: "This model is disabled: it is excluded from selectors and tests.", checks };
  }

  const unusable = connections
    .map((connection) => ({ connection, failure: connectionUnavailable(connection) }))
    .filter((entry) => entry.failure !== null);
  const usable = connections.length - unusable.length;
  add(
    "Connection usable",
    connections.length === 0 ? true : usable > 0,
    connections.length === 0
      ? "No connection is configured."
      : usable > 0
        ? `${usable} connection(s) can serve requests.`
        : `${unusable.length} connection(s) are unavailable.`
  );
  if (connections.length > 0 && usable === 0) {
    const codes = new Set(unusable.map((entry) => entry.failure));
    if (codes.has("auth") || codes.has("billing")) {
      return {
        status: "needs_connection",
        reason: codes.has("billing")
          ? "Every connection for this provider is out of credit or on an unsupported plan; reconnect or upgrade it."
          : "Every connection for this provider failed authentication; reconnect an account.",
        checks,
      };
    }
    return {
      status: "needs_connection",
      reason: "Every connection for this provider is currently unavailable; reconnect it.",
      checks,
    };
  }

  const locks = connections.flatMap((connection) => activeLocks(connection, modelId));
  add("No active cooldown", locks.length === 0, locks.length === 0
    ? "No cooldown is active."
    : `Cooldown active until ${locks[0].until}.`);
  if (locks.length > 0) {
    return {
      status: "cooldown",
      reason: `This model is cooling down after repeated provider errors (until ${locks[0].until}).`,
      checks,
    };
  }

  const noAuth = !!provider?.noAuth;
  const noticeBlock = !!(provider?.notice && (provider.notice.text || provider.notice.signupUrl));
  const hasConnections = connections.length > 0;
  add("Connection available", noAuth || hasConnections, noAuth
    ? "This provider works without a connection."
    : hasConnections
      ? "A connection is configured."
      : "No connection is configured.");
  if (noAuth && noticeBlock && !hasConnections) {
    return {
      status: "needs_key",
      reason: `${provider?.name || providerId} needs a free API key: ${provider.notice.text || "anonymous access is blocked upstream."}`,
      checks,
    };
  }
  if (!noAuth && !hasConnections) {
    return {
      status: "needs_connection",
      reason: `No connection is configured for ${provider?.name || providerId}; add one to use this model.`,
      checks,
    };
  }

  add("Visible", !hidden, hidden ? "This model is hidden in your local view." : "Visible in the model list.");
  if (hidden) {
    return { status: "hidden", reason: "This model is hidden locally; unhide it to use it in selectors.", checks };
  }
  return { status: "ready", reason: "This model is connected and ready to use.", checks };
}

export function probeCurl(baseUrl, kind, fullModel, secret) {
  const origin = String(baseUrl || "").replace(/\/+$/, "");
  const auth = secret ? `Bearer ${maskSecret(secret)}` : "Bearer $NINE_ROUTER_API_KEY";
  const headers = `-H 'Content-Type: application/json' -H 'Authorization: ${auth}'`;
  const body = (payload) => `-d '${JSON.stringify(payload)}'`;
  switch (kind) {
    case "image":
      return `curl -s ${origin}/api/v1/images/generations ${headers} ${body({ model: fullModel, prompt: "a solid red square", n: 1, response_format: "url" })}`;
    case "tts":
      return `curl -s ${origin}/api/v1/audio/speech ${headers} ${body({ model: fullModel, input: "Hello, this is a test.", voice: "alloy", response_format: "mp3" })} --output speech.mp3`;
    case "stt":
      return `curl -s ${origin}/api/v1/audio/transcriptions -H 'Authorization: ${auth}' -F 'file=@tone.wav' -F 'model=${fullModel}' -F 'language=en' -F 'response_format=json'`;
    case "embedding":
      return `curl -s ${origin}/api/v1/embeddings ${headers} ${body({ model: fullModel, input: "hello" })}`;
    case "video":
      return `curl -s ${origin}/api/v1/video/generations ${headers} ${body({ model: fullModel, prompt: "a red dot", size: "512x512" })}`;
    case "search":
      return `curl -s ${origin}/api/v1/search ${headers} ${body({ model: fullModel, query: "test", max_results: 3 })}`;
    default:
      return `curl -s ${origin}/api/v1/chat/completions ${headers} ${body({ model: fullModel, messages: [{ role: "user", content: "Reply with exactly: ok" }], max_tokens: 32, temperature: 0 })}`;
  }
}
