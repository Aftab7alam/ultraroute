import { getApiKeys } from "../../../lib/localDb.js";
import { getConsistentMachineId } from "../../../shared/utils/machineId.js";
import {
  extractErrorDetail,
  getKindProbe,
  INTERNAL_PROBE_HEADER,
  normalizeProbeKind,
  parseJsonBody,
  PROBE_ATTR_HEADERS,
  PROBE_PIN_HEADER,
  resolveProbeTimeoutMs,
} from "../../../lib/models/kindProbes.js";
import { getCachedProbeKindSources, getMetadataSources, upsertModelMetadata } from "../../../lib/models/modelMetadata.js";
import { normalizeModelKind } from "../../../lib/models/modelKind.js";

const CLI_TOKEN_SALT = "9r-cli-auth";

/**
 * A passing probe is first-hand evidence: record the model's kind with
 * `source: "probe"`. Streaming is deliberately not recorded here — this probe
 * asks for a non-streamed response, so it says nothing about streaming support.
 */
async function recordProbeEvidence(model, normalizedKind) {
  const kind = normalizeModelKind(normalizedKind) || "chat";
  const cachedSources = getCachedProbeKindSources(model, kind);
  if (cachedSources) return cachedSources;
  try {
    const record = await upsertModelMetadata(model, { kind }, "probe");
    return getMetadataSources(record);
  } catch {
    return null;
  }
}

async function getInternalHeaders() {
  let apiKey = null;
  try {
    const keys = await getApiKeys();
    apiKey = keys.find((k) => k.isActive !== false)?.key || null;
  } catch {}

  const headers = { "Content-Type": "application/json" };
  if (apiKey) headers["Authorization"] = `Bearer ${apiKey}`;
  headers["x-9r-cli-token"] = await getConsistentMachineId(CLI_TOKEN_SALT);
  // Asks the gateway to run the probe untransformed (no RTK/caveman/naming
  // filters, no forced provider thinking). Ignored without the CLI token.
  headers[INTERNAL_PROBE_HEADER] = "1";
  return headers;
}

function httpError(status, parsed, rawText) {
  const detail = extractErrorDetail(parsed, rawText);
  return `HTTP ${status}${detail ? `: ${String(detail).slice(0, 240)}` : ""}`;
}

function isSizeMismatch(status, error) {
  if (status !== 400 && status !== 422) return false;
  return /size|dimension|aspect|resolution/i.test(String(error || ""));
}

function isChatParamMismatch(normalizedKind, status, error) {
  if (normalizedKind !== "llm" && normalizedKind !== "imagetotext") return false;
  if (status !== 400 && status !== 422) return false;
  return /temperature|max_tokens|max_completion_tokens/i.test(String(error || ""));
}

function joinNotes(...notes) {
  const parts = notes.filter((note) => typeof note === "string" && note.trim());
  if (parts.length === 0) return null;
  return parts.join(" · ").slice(0, 160);
}

function buildProbePreview(normalizedKind, parsed, rawText, resHeaders, bytes) {
  if (normalizedKind === "llm" || normalizedKind === "imagetotext") {
    const msg = parsed?.choices?.[0]?.message || {};
    return {
      kind: normalizedKind,
      text: typeof msg.content === "string" ? msg.content.slice(0, 500) : "",
      reasoning: typeof msg.reasoning_content === "string" ? msg.reasoning_content.slice(0, 300) : undefined,
    };
  }
  if (normalizedKind === "image") {
    const first = Array.isArray(parsed?.data) ? parsed.data[0] : null;
    return {
      kind: "image",
      url: first?.url || null,
      b64_json: first?.b64_json || null,
    };
  }
  if (normalizedKind === "video") {
    const first = Array.isArray(parsed?.data) ? parsed.data[0] : null;
    return {
      kind: "video",
      id: parsed?.id || parsed?.jobId || parsed?.job_id || parsed?.taskId || parsed?.task_id || null,
      status: parsed?.status || null,
      url: first?.url || parsed?.url || parsed?.video_url || parsed?.videoUrl || null,
    };
  }
  if (normalizedKind === "tts") {
    const ct = resHeaders?.get?.("content-type") || "audio/mpeg";
    return {
      kind: "tts",
      bytes,
      format: ct.includes("json") ? "json" : ct,
      audioUrl: parsed?.audio_url || parsed?.url || null,
    };
  }
  if (normalizedKind === "stt") {
    return {
      kind: "stt",
      text: parsed?.text ?? (typeof rawText === "string" ? rawText.slice(0, 500) : ""),
    };
  }
  if (normalizedKind === "embedding") {
    const vec = parsed?.data?.[0]?.embedding || [];
    return {
      kind: "embedding",
      dimensions: Array.isArray(vec) ? vec.length : 0,
      sample: Array.isArray(vec) ? vec.slice(0, 6) : [],
    };
  }
  if (normalizedKind === "search") {
    return {
      kind: "search",
      resultsCount: Array.isArray(parsed?.results) ? parsed.results.length : 0,
      answer: typeof parsed?.answer === "string" ? parsed.answer.slice(0, 400) : null,
    };
  }
  return null;
}

/**
 * Exercise one model of one kind through the internal /api/v1 endpoints.
 *
 * Kept signature-compatible with the previous implementation
 * `(model, kind, baseUrl, timeoutMs)`; the probe registry decides the route,
 * payload, per-kind timeout and how a response counts as a pass.
 *
 * Never throws: every failure is returned as `{ ok:false, error, status }`.
 */
export async function pingModelByKind(model, kind, baseUrl = `http://127.0.0.1:${process.env.PORT || 3000}`, timeoutMs, attempt = 0, options = {}) {
  const start = Date.now();
  const normalizedKind = normalizeProbeKind(kind);
  const probe = getKindProbe(normalizedKind);
  if (!probe) {
    return {
      ok: false,
      latencyMs: Date.now() - start,
      error: `probe unsupported for ${kind}: no probe registered for this kind`,
      errorCode: "not_applicable",
      status: null,
      attempt,
    };
  }

  let headers;
  try {
    headers = await getInternalHeaders();
  } catch (error) {
    return {
      ok: false,
      latencyMs: Date.now() - start,
      error: error?.message || String(error),
      status: null,
      attempt,
    };
  }
  // "Test on this connection": pin account selection for this probe only.
  if (options.connectionId) headers[PROBE_PIN_HEADER] = options.connectionId;

  const variants = Number.isFinite(probe.requestVariants) ? probe.requestVariants : 1;
  let lastFailure = null;

  for (let variant = 0; variant < variants; variant += 1) {
    let request;
    try {
      request = await probe.build({ model, attempt, variant, options });
    } catch (error) {
      return {
        ok: false,
        latencyMs: Date.now() - start,
        error: `probe unsupported for ${kind}: ${error?.message || String(error)}`,
        errorCode: "not_applicable",
        status: null,
        attempt,
      };
    }
    if (!request?.path) {
      return {
        ok: false,
        latencyMs: Date.now() - start,
        error: `probe unsupported for ${kind}: probe produced no request`,
        errorCode: "not_applicable",
        status: null,
        attempt,
      };
    }

    const form = request.form || null;
    const fetchHeaders = form
      ? Object.fromEntries(Object.entries(headers).filter(([key]) => key.toLowerCase() !== "content-type"))
      : headers;

    try {
      const res = await fetch(`${baseUrl}${request.path}`, {
        method: request.method || "POST",
        headers: fetchHeaders,
        body: form || JSON.stringify(request.body),
        signal: AbortSignal.timeout(resolveProbeTimeoutMs(normalizedKind, timeoutMs)),
      });
      const latencyMs = Date.now() - start;
      const attribution = {
        connectionId: res.headers.get(PROBE_ATTR_HEADERS.connectionId) || null,
        connectionName: res.headers.get(PROBE_ATTR_HEADERS.connectionName) || null,
        upstreamModel: res.headers.get(PROBE_ATTR_HEADERS.upstreamModel) || null,
      };

      let parsed = null;
      let rawText = "";
      let bytes = 0;
      if (probe.readAs === "arrayBuffer") {
        const buffer = await res.arrayBuffer().catch(() => new ArrayBuffer(0));
        bytes = buffer.byteLength;
        rawText = new TextDecoder().decode(buffer);
        parsed = parseJsonBody(rawText);
      } else {
        rawText = await res.text().catch(() => "");
        parsed = parseJsonBody(rawText);
      }

      if (!res.ok) {
        const error = httpError(res.status, parsed, rawText);
        lastFailure = {
          ok: false,
          latencyMs,
          error,
          status: res.status,
          attempt,
          requestVariant: variant,
          verdictNote: request.verdictNote ?? null,
          ...attribution,
        };
        // Image size or chat parameter rejections are a probe-shape mismatch, not a model failure.
        if (variant + 1 < variants && (isSizeMismatch(res.status, error) || isChatParamMismatch(normalizedKind, res.status, error))) continue;
        return lastFailure;
      }

      const contentType = res.headers.get("content-type") || "";
      const verdict = probe.validate({ ok: true, status: res.status, parsed, rawText, bytes, contentType }) || {};
      const metadataSources = verdict.ok ? await recordProbeEvidence(model, normalizedKind) : null;
      const preview = verdict.ok && options.includePreview
        ? buildProbePreview(normalizedKind, parsed, rawText, res.headers, bytes)
        : undefined;
      return {
        ok: !!verdict.ok,
        latencyMs,
        error: verdict.ok ? null : (verdict.error || "Provider returned an invalid response"),
        errorCode: verdict.ok ? undefined : (verdict.errorCode || undefined),
        status: res.status,
        attempt,
        requestVariant: variant,
        verdictNote: joinNotes(request.verdictNote, verdict.verdictNote),
        metadataSources,
        ...(preview ? { preview } : {}),
        ...attribution,
      };
    } catch (error) {
      const failure = {
        ok: false,
        latencyMs: Date.now() - start,
        error: error?.message || String(error),
        status: error?.status ?? null,
        attempt,
        requestVariant: variant,
        verdictNote: request.verdictNote ?? null,
      };
      lastFailure = failure;
      // Timeout/network on one variant means retrying another size will not
      // help; only a provider rejection is a shape problem.
      if (failure.status && variant + 1 < variants && isSizeMismatch(failure.status, failure.error)) continue;
      return failure;
    }
  }

  return lastFailure || {
    ok: false,
    latencyMs: Date.now() - start,
    error: `probe unsupported for ${kind}: no request was sent`,
    errorCode: "not_applicable",
    status: null,
    attempt,
  };
}
