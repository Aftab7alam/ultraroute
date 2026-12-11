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

const CLI_TOKEN_SALT = "9r-cli-auth";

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

/**
 * Exercise one model of one kind through the internal /api/v1 endpoints.
 *
 * Kept signature-compatible with the previous implementation
 * `(model, kind, baseUrl, timeoutMs)`; the probe registry decides the route,
 * payload, per-kind timeout and how a response counts as a pass.
 */
export async function pingModelByKind(model, kind, baseUrl = `http://127.0.0.1:${process.env.PORT || 3001}`, timeoutMs, attempt = 0, options = {}) {
  const start = Date.now();
  const normalizedKind = normalizeProbeKind(kind);
  const probe = getKindProbe(normalizedKind);
  if (!probe) {
    return {
      ok: false,
      latencyMs: Date.now() - start,
      error: `Testing is not supported for model kind: ${kind}`,
      status: null,
    };
  }

  try {
    const headers = await getInternalHeaders();
    // "Test on this connection": pin account selection for this probe only.
    if (options.connectionId) headers[PROBE_PIN_HEADER] = options.connectionId;
    const request = probe.build({ model, attempt });
    const form = request.form || null;
    const fetchHeaders = form
      ? Object.fromEntries(Object.entries(headers).filter(([key]) => key.toLowerCase() !== "content-type"))
      : headers;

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
      return {
        ok: false,
        latencyMs,
        error: httpError(res.status, parsed, rawText),
        status: res.status,
        attempt,
        ...attribution,
      };
    }

    const verdict = probe.validate({ ok: true, status: res.status, parsed, rawText, bytes }) || {};
    return {
      ok: !!verdict.ok,
      latencyMs,
      error: verdict.ok ? null : (verdict.error || "Provider returned an invalid response"),
      status: res.status,
      attempt,
      ...attribution,
    };
  } catch (error) {
    return {
      ok: false,
      latencyMs: Date.now() - start,
      error: error?.message || String(error),
      status: error?.status ?? null,
      attempt,
    };
  }
}
