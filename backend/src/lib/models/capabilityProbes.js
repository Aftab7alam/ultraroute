import { getApiKeys } from "../localDb.js";
import { getConsistentMachineId } from "../../shared/utils/machineId.js";
import { upsertModelMetadata } from "./modelMetadata.js";
import { INTERNAL_PROBE_HEADER } from "./kindProbes.js";

/**
 * Capability probes: ask the model itself whether it supports tools, JSON
 * output, images, reasoning and streaming. A capability is only ever recorded
 * from a real answer; timeouts/network errors leave it unknown (null).
 *
 * Re-running never downgrades an existing probe result: a capability that
 * already has `source: "probe"` is skipped.
 */

const CLI_TOKEN_SALT = "9r-cli-auth";

export const CAPABILITY_NAMES = Object.freeze(["tools", "jsonSchema", "vision", "reasoning", "streaming"]);
export const MAX_CAPABILITY_MODELS = 25;
export const CAPABILITY_TIMEOUT_MS = 3000;
export const CAPABILITY_GAP_MS = 250;

// 1×1 transparent PNG.
const PIXEL_PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
const REASONING_FAMILY = /(?:^|[-_/])(o1|o3|o4|reasoner|reasoning|thinking|qwq|r1|z1|deepseek-r)/i;

export async function getCapabilityHeaders() {
  let apiKey = null;
  try {
    const keys = await getApiKeys();
    apiKey = keys.find((k) => k.isActive !== false)?.key || null;
  } catch {}
  const headers = { "Content-Type": "application/json" };
  if (apiKey) headers.Authorization = `Bearer ${apiKey}`;
  headers["x-9r-cli-token"] = await getConsistentMachineId(CLI_TOKEN_SALT);
  headers[INTERNAL_PROBE_HEADER] = "1";
  return headers;
}

export function buildCapabilityRequest(name, model) {
  const base = { model, temperature: 0, max_tokens: 64 };
  switch (name) {
    case "tools":
      return {
        ...base,
        messages: [{ role: "user", content: "What is the weather in Paris? Use the get_weather tool." }],
        tools: [{
          type: "function",
          function: {
            name: "get_weather",
            description: "Get the current weather for a city",
            parameters: {
              type: "object",
              properties: { city: { type: "string", description: "City name" } },
              required: ["city"],
            },
          },
        }],
        tool_choice: "auto",
      };
    case "jsonSchema":
      return {
        ...base,
        messages: [{ role: "user", content: "Return {\"ok\":true}" }],
        response_format: { type: "json_object" },
      };
    case "vision":
      return {
        ...base,
        messages: [{
          role: "user",
          content: [
            { type: "text", text: "What color is this pixel? Answer in one word." },
            { type: "image_url", image_url: { url: `data:image/png;base64,${PIXEL_PNG}` } },
          ],
        }],
      };
    case "reasoning":
      return {
        model,
        temperature: 0,
        max_tokens: 32,
        messages: [{ role: "user", content: "What is 17 × 23? Think step by step." }],
      };
    case "streaming":
      return {
        model,
        temperature: 0,
        max_tokens: 16,
        stream: true,
        messages: [{ role: "user", content: "Reply with exactly: ok" }],
      };
    default:
      return null;
  }
}

function contentToText(content) {
  if (typeof content === "string") return content;
  if (Array.isArray(content)) {
    return content.map((part) => (typeof part === "string" ? part : part?.text || "")).join("");
  }
  return "";
}

function stripCodeFence(text) {
  const trimmed = String(text || "").trim();
  const match = trimmed.match(/^```(?:json)?\s*([\s\S]*?)\s*```$/i);
  return match ? match[1].trim() : trimmed;
}

/**
 * @returns {{ supported: boolean|null, note: string }} supported is null when
 * the answer was inconclusive (timeout, network, opaque error).
 */
export function evaluateCapabilityResponse(name, { ok, status, parsed, rawText, model }) {
  if (!ok) {
    return { supported: null, note: `HTTP ${status} without a usable answer` };
  }
  const choice = parsed?.choices?.[0] || null;
  const message = choice?.message || {};
  switch (name) {
    case "tools": {
      const calls = Array.isArray(message.tool_calls) ? message.tool_calls : [];
      if (calls.length > 0) return { supported: true, note: `Called ${calls.length} tool(s)` };
      return { supported: false, note: "Answered without a tool call" };
    }
    case "jsonSchema": {
      const text = stripCodeFence(contentToText(message.content));
      try {
        const value = JSON.parse(text);
        if (value && typeof value === "object") return { supported: true, note: "Returned a JSON object" };
      } catch {}
      return { supported: false, note: "Did not return a JSON object" };
    }
    case "vision": {
      const text = contentToText(message.content).trim();
      if (text) return { supported: true, note: `Described the image: ${text.slice(0, 40)}` };
      return { supported: false, note: "No description of the image" };
    }
    case "reasoning": {
      const reasoning = message.reasoning_content || message.reasoning;
      if (typeof reasoning === "string" && reasoning.trim()) {
        return { supported: true, note: "Returned reasoning content" };
      }
      if (choice?.finish_reason === "length" && REASONING_FAMILY.test(String(model || ""))) {
        return { supported: true, note: "Reasoning family exhausted its token budget" };
      }
      return { supported: false, note: "No reasoning content observed" };
    }
    case "streaming": {
      const lines = String(rawText || "").split(/\r?\n/);
      for (const line of lines) {
        if (!line.startsWith("data:")) continue;
        const payload = line.slice(5).trim();
        if (!payload || payload === "[DONE]") continue;
        try {
          const event = JSON.parse(payload);
          if (event?.choices?.length) return { supported: true, note: "Received a streamed chunk" };
        } catch {
          // A non-JSON data line is not evidence of streaming chat chunks.
        }
      }
      // The reasoning probe response may itself have been streamed, but only
      // this explicit stream request counts as evidence.
      return { supported: false, note: "No streamed chunk received" };
    }
    default:
      return { supported: null, note: "Unknown capability" };
  }
}

async function runOne(baseUrl, headers, name, model, fetchImpl, timeoutMs) {
  const body = buildCapabilityRequest(name, model);
  if (!body) return { supported: null, note: "Unknown capability" };
  try {
    const res = await fetchImpl(`${baseUrl}/api/v1/chat/completions`, {
      method: "POST",
      headers,
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(timeoutMs),
    });
    const rawText = await res.text().catch(() => "");
    let parsed = null;
    try { parsed = rawText ? JSON.parse(rawText) : null; } catch {}
    return evaluateCapabilityResponse(name, { ok: res.ok, status: res.status, parsed, rawText, model });
  } catch (error) {
    return {
      supported: null,
      note: error?.name === "TimeoutError" || error?.name === "AbortError"
        ? "Probe timed out"
        : (error?.message || "Network error"),
    };
  }
}

function wait(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/**
 * Probe up to MAX_CAPABILITY_MODELS chat models. Calls are sequential within a
 * provider and providers run in parallel, with a short gap between capabilities.
 *
 * @returns {Promise<Array<{model:string, capabilities:object, skipped:string[]}>>}
 */
export async function probeModelCapabilities(models, {
  baseUrl,
  fetchImpl = fetch,
  timeoutMs = CAPABILITY_TIMEOUT_MS,
  gapMs = CAPABILITY_GAP_MS,
  existing = {},
  headers,
} = {}) {
  if (!baseUrl) throw new Error("baseUrl is required");
  const list = [...new Set((models || []).map((m) => String(m || "").trim()).filter(Boolean))]
    .slice(0, MAX_CAPABILITY_MODELS);
  const requestHeaders = headers || await getCapabilityHeaders();

  const byProvider = new Map();
  for (const model of list) {
    const slash = model.indexOf("/");
    const provider = slash > 0 ? model.slice(0, slash) : "";
    if (!byProvider.has(provider)) byProvider.set(provider, []);
    byProvider.get(provider).push(model);
  }

  const groups = await Promise.all([...byProvider.values()].map(async (providerModels) => {
    const results = [];
    for (const model of providerModels) {
      const capabilities = {};
      const skipped = [];
      const known = existing[model] || {};
      for (const name of CAPABILITY_NAMES) {
        const previous = known[name];
        if (previous && previous.source === "probe" && typeof previous.supported === "boolean") {
          skipped.push(name);
          continue;
        }
        const verdict = await runOne(baseUrl, requestHeaders, name, model, fetchImpl, timeoutMs);
        if (typeof verdict.supported === "boolean") {
          capabilities[name] = verdict;
        }
        await wait(gapMs);
      }
      if (Object.keys(capabilities).length > 0) {
        await upsertModelMetadata(model, { capabilities }, "probe").catch(() => null);
      }
      results.push({ model, capabilities, skipped });
    }
    return results;
  }));

  return groups.flat();
}
