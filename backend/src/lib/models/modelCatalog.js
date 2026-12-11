import { makeKv } from "../db/helpers/kvStore.js";
import { PROVIDER_MODELS } from "../../../open-sse/config/providerModels.js";
import { getSyncedModels } from "./modelSync.js";
import { bulkGetMetadata, getMetadataSources, upsertModelMetadata, splitFullModel } from "./modelMetadata.js";

/**
 * Optional catalog enrichment (OpenRouter, then models.dev).
 *
 * Rules:
 * - `MODEL_CATALOG_ENRICH=off` fully disables every outbound catalog call.
 * - One fetch per source per 24h, cached in KV `modelCatalog:<source>` with
 *   ETag/If-None-Match. Offline, non-200 or malformed responses keep the
 *   previous cache instead of clearing it.
 * - Values are written with `source: "catalog"`, which can never overwrite a
 *   provider/probe/static value (see modelMetadata precedence).
 * - Exact model-id matches use confidence 1, version-suffix matches 0.8.
 * - Nothing here ever throws into the caller.
 */

const catalogKv = makeKv("modelCatalog");
const CATALOG_TTL_MS = 24 * 60 * 60 * 1000;
const SHAPE_PROBE_TIMEOUT_MS = 2000;
const FETCH_TIMEOUT_MS = 6000;

export const CATALOG_SOURCES = Object.freeze([
  { id: "openrouter", url: "https://openrouter.ai/api/v1/models", parse: parseOpenRouter },
  { id: "modelsdev", url: "https://models.dev/api.json", parse: parseModelsDev },
]);

const loggedFailures = new Set();

function logOnce(key, message) {
  if (loggedFailures.has(key)) return;
  loggedFailures.add(key);
  console.warn(`[model-catalog] ${key}: ${message}`);
}

export function catalogEnrichmentEnabled() {
  const raw = String(process.env.MODEL_CATALOG_ENRICH || "").trim().toLowerCase();
  return !(raw === "off" || raw === "0" || raw === "false" || raw === "disabled");
}

function num(value) {
  const n = Number(value);
  return Number.isFinite(n) && n >= 0 ? n : null;
}

function stringList(value) {
  if (!Array.isArray(value)) return null;
  const list = [...new Set(value
    .map((item) => String(item || "").trim().toLowerCase())
    .filter((item) => item && item.length <= 60))];
  return list.length > 0 ? list : null;
}

function perMillion(value) {
  const n = num(value);
  return n === null ? null : n * 1e6;
}

function openRouterPricing(pricing) {
  if (!pricing || typeof pricing !== "object") return null;
  const input = perMillion(pricing.prompt ?? pricing.input);
  const output = perMillion(pricing.completion ?? pricing.output);
  const cacheRead = perMillion(pricing.input_cache_read ?? pricing.cache_read);
  const cacheWrite = perMillion(pricing.input_cache_write ?? pricing.cache_write);
  if (input === null && output === null && cacheRead === null && cacheWrite === null) return null;
  return { input, output, cacheRead, cacheWrite, per: "1M", currency: "USD" };
}

function modelsDevPricing(cost) {
  if (!cost || typeof cost !== "object") return null;
  // models.dev cost values are already dollars per 1M tokens.
  const input = num(cost.input);
  const output = num(cost.output);
  const cacheRead = num(cost.cache_read ?? cost.cacheRead);
  const cacheWrite = num(cost.cache_write ?? cost.cacheWrite);
  if (input === null && output === null && cacheRead === null && cacheWrite === null) return null;
  return { input, output, cacheRead, cacheWrite, per: "1M", currency: "USD" };
}

function capabilityFlags({ toolCall, jsonSchema, reasoning, vision }) {
  const capabilities = {};
  if (typeof toolCall === "boolean") capabilities.tools = toolCall;
  if (typeof jsonSchema === "boolean") capabilities.jsonSchema = jsonSchema;
  if (typeof reasoning === "boolean") capabilities.reasoning = reasoning;
  if (typeof vision === "boolean") capabilities.vision = vision;
  return Object.keys(capabilities).length > 0 ? capabilities : null;
}

function parseOpenRouterModel(raw) {
  const id = raw?.id;
  if (!id || typeof id !== "string") return null;
  const params = stringList(raw.supported_parameters);
  const inputModalities = stringList(raw.architecture?.input_modalities);
  const outputModalities = stringList(raw.architecture?.output_modalities);
  const capabilities = capabilityFlags({
    toolCall: params ? (params.includes("tools") || params.includes("tool_choice") ? true : undefined) : undefined,
    jsonSchema: params ? (params.includes("response_format") || params.includes("structured_outputs") ? true : undefined) : undefined,
    reasoning: params ? (params.includes("reasoning") || params.includes("include_reasoning") ? true : undefined) : undefined,
    vision: inputModalities ? inputModalities.includes("image") : undefined,
  });
  const modalities = (inputModalities || outputModalities)
    ? { input: inputModalities || [], output: outputModalities || [] }
    : null;
  const entry = {
    id,
    contextLength: num(raw.top_provider?.context_length) ?? num(raw.context_length),
    maxOutputTokens: num(raw.top_provider?.max_completion_tokens)
      ?? num(raw.max_completion_tokens)
      ?? num(raw.max_output_tokens),
    pricing: openRouterPricing(raw.pricing),
    modalities,
    params,
    capabilities,
  };
  if (entry.contextLength === null && entry.maxOutputTokens === null && !entry.pricing
    && !entry.modalities && !entry.params && !entry.capabilities) return null;
  return entry;
}

function parseOpenRouter(json) {
  const list = Array.isArray(json?.data) ? json.data : (Array.isArray(json) ? json : null);
  if (!list) return [];
  return list.map(parseOpenRouterModel).filter(Boolean);
}

function parseModelsDevModel(raw, fallbackId) {
  const id = raw?.id || fallbackId;
  if (!id || typeof id !== "string") return null;
  const inputModalities = stringList(raw.modalities?.input);
  const outputModalities = stringList(raw.modalities?.output);
  const capabilities = capabilityFlags({
    toolCall: typeof raw.tool_call === "boolean" ? raw.tool_call : undefined,
    jsonSchema: typeof raw.structured_output === "boolean" ? raw.structured_output : undefined,
    reasoning: typeof raw.reasoning === "boolean" ? raw.reasoning : undefined,
    vision: inputModalities
      ? inputModalities.includes("image")
      : (typeof raw.attachment === "boolean" ? raw.attachment : undefined),
  });
  const modalities = (inputModalities || outputModalities)
    ? { input: inputModalities || [], output: outputModalities || [] }
    : null;
  const entry = {
    id,
    contextLength: num(raw.limit?.context),
    maxOutputTokens: num(raw.limit?.output),
    pricing: modelsDevPricing(raw.cost),
    modalities,
    params: stringList(raw.supported_parameters),
    capabilities,
  };
  if (entry.contextLength === null && entry.maxOutputTokens === null && !entry.pricing
    && !entry.modalities && !entry.params && !entry.capabilities) return null;
  return entry;
}

function parseModelsDev(json) {
  if (!json || typeof json !== "object") return [];
  const out = [];
  // Single-provider document: { models: { id: model } | [model] }.
  const collectModels = (models) => {
    if (Array.isArray(models)) {
      for (const model of models) {
        const parsed = parseModelsDevModel(model, model?.id);
        if (parsed) out.push(parsed);
      }
      return;
    }
    if (models && typeof models === "object") {
      for (const [id, model] of Object.entries(models)) {
        const parsed = parseModelsDevModel(model, id);
        if (parsed) out.push(parsed);
      }
    }
  };
  if (json.models) {
    collectModels(json.models);
    return out;
  }
  // Full registry: { providerId: { models: ... } }.
  for (const provider of Object.values(json)) {
    if (provider && typeof provider === "object" && provider.models) collectModels(provider.models);
  }
  return out;
}

async function fetchWithTimeout(url, options, timeoutMs, fetchImpl) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    return await fetchImpl(url, { ...options, signal: controller.signal });
  } finally {
    clearTimeout(timer);
  }
}

async function readCached(sourceId) {
  try {
    return await catalogKv.get(sourceId, null);
  } catch {
    return null;
  }
}

/**
 * Fetch one source, honouring the 24h cache. A fast 2s attempt first keeps the
 * common case cheap; a slow network gets one 6s attempt so it is not lost.
 */
async function fetchCatalogSource(source, { force = false, fetchImpl = fetch } = {}) {
  const cached = await readCached(source.id);
  const fresh = cached && (Date.now() - (cached.fetchedAt || 0) < CATALOG_TTL_MS);
  if (fresh && !force) return { ...cached, cached: true };

  const headers = { Accept: "application/json", "User-Agent": "9router-model-catalog/1.0" };
  if (cached?.etag) headers["If-None-Match"] = cached.etag;

  let res = null;
  let error = null;
  try {
    res = await fetchWithTimeout(source.url, { headers }, SHAPE_PROBE_TIMEOUT_MS, fetchImpl);
  } catch (err) {
    try {
      res = await fetchWithTimeout(source.url, { headers }, FETCH_TIMEOUT_MS, fetchImpl);
    } catch (retryErr) {
      error = retryErr?.name === "AbortError" ? "timeout" : (retryErr?.message || "network error");
    }
  }

  if (!res) {
    if (!cached) logOnce(`${source.id}:unreachable`, String(error || "unreachable").slice(0, 200));
    return cached ? { ...cached, cached: true, error } : { source: source.id, entries: [], fetchedAt: null, error };
  }

  if (res.status === 304 && cached) {
    const next = { ...cached, fetchedAt: Date.now(), checkedAt: new Date().toISOString() };
    await catalogKv.set(source.id, next).catch(() => {});
    return { ...next, cached: true };
  }

  if (!res.ok) {
    if (!cached) logOnce(`${source.id}:http`, `HTTP ${res.status}`);
    return cached ? { ...cached, cached: true, error: `HTTP ${res.status}` } : { source: source.id, entries: [], fetchedAt: null, error: `HTTP ${res.status}` };
  }

  let json = null;
  try {
    const text = await res.text();
    json = text ? JSON.parse(text) : null;
  } catch (err) {
    if (!cached) logOnce(`${source.id}:json`, String(err?.message || "invalid JSON").slice(0, 200));
    return cached ? { ...cached, cached: true, error: "invalid JSON" } : { source: source.id, entries: [], fetchedAt: null, error: "invalid JSON" };
  }

  const entries = source.parse(json);
  if (!Array.isArray(entries) || entries.length === 0) {
    if (!cached) logOnce(`${source.id}:shape`, "unexpected response shape");
    return cached ? { ...cached, cached: true, error: "unexpected response shape" } : { source: source.id, entries: [], fetchedAt: null, error: "unexpected response shape" };
  }

  const record = {
    source: source.id,
    entries,
    etag: res.headers?.get?.("etag") || cached?.etag || null,
    fetchedAt: Date.now(),
    checkedAt: new Date().toISOString(),
  };
  await catalogKv.set(source.id, record).catch(() => {});
  return { ...record, cached: false };
}

/**
 * Lowercase, drop the vendor prefix, drop free/preview markers. This is used
 * only for matching — stored values keep their original precision.
 */
export function normalizeCatalogKey(modelId) {
  let s = String(modelId || "").trim().toLowerCase();
  if (!s) return "";
  const slash = s.lastIndexOf("/");
  if (slash >= 0) s = s.slice(slash + 1);
  s = s.replace(/:(free|preview)$/i, "");
  s = s.replace(/-(free|preview)$/i, "");
  return s;
}

function mergeCatalogEntry(target, extra) {
  for (const key of ["contextLength", "maxOutputTokens", "pricing", "modalities", "params", "capabilities"]) {
    if (target[key] === null || target[key] === undefined) {
      if (extra[key] !== null && extra[key] !== undefined) target[key] = extra[key];
    } else if (key === "capabilities" && extra.capabilities) {
      target.capabilities = { ...extra.capabilities, ...target.capabilities };
    }
  }
  return target;
}

export async function loadCatalogIndex({ force = false, fetchImpl } = {}) {
  const index = new Map();
  const sources = [];
  if (!catalogEnrichmentEnabled()) return { index, sources };
  for (const source of CATALOG_SOURCES) {
    const result = await fetchCatalogSource(source, { force, fetchImpl });
    sources.push({
      id: source.id,
      entries: Array.isArray(result.entries) ? result.entries.length : 0,
      fetchedAt: result.fetchedAt || null,
      cached: !!result.cached,
      error: result.error || null,
    });
    for (const entry of result.entries || []) {
      const key = normalizeCatalogKey(entry.id);
      if (!key) continue;
      const existing = index.get(key);
      if (existing) mergeCatalogEntry(existing, entry);
      else index.set(key, { ...entry });
    }
  }
  return { index, sources };
}

/**
 * Exact match wins; otherwise a version/date suffix on either side is accepted
 * at confidence 0.8. Tokens like "gpt-4" never fuzzy-match "gpt-4o" because the
 * remainder must start with a separator and a digit.
 */
export function findCatalogMatch(index, modelId) {
  const key = normalizeCatalogKey(modelId);
  if (!key || !(index instanceof Map)) return null;
  const exact = index.get(key);
  if (exact) return { entry: exact, confidence: 1 };
  if (key.length < 5) return null;
  let best = null;
  for (const [catalogKey, entry] of index) {
    if (catalogKey.length <= key.length) continue;
    if (!catalogKey.startsWith(key)) continue;
    if (!/^[-.:]v?\d/.test(catalogKey.slice(key.length))) continue;
    if (!best || catalogKey.length < best.key.length) best = { key: catalogKey, entry };
  }
  if (!best) {
    for (const [catalogKey, entry] of index) {
      if (catalogKey.length >= key.length) continue;
      if (!key.startsWith(catalogKey)) continue;
      if (!/^[-.:]v?\d/.test(key.slice(catalogKey.length))) continue;
      if (!best || catalogKey.length > best.key.length) best = { key: catalogKey, entry };
    }
  }
  return best ? { entry: best.entry, confidence: 0.8 } : null;
}

function catalogPatch(entry) {
  const patch = {};
  if (entry?.contextLength !== null && entry?.contextLength !== undefined) patch.contextLength = entry.contextLength;
  if (entry?.maxOutputTokens !== null && entry?.maxOutputTokens !== undefined) patch.maxOutputTokens = entry.maxOutputTokens;
  if (entry?.pricing) patch.pricing = entry.pricing;
  if (entry?.modalities) patch.modalities = entry.modalities;
  if (Array.isArray(entry?.params) && entry.params.length > 0) patch.params = entry.params;
  if (entry?.capabilities && Object.keys(entry.capabilities).length > 0) patch.capabilities = entry.capabilities;
  return patch;
}

async function collectKnownFullModels() {
  const out = new Set();
  try {
    const synced = await getSyncedModels(null);
    for (const record of Object.values(synced || {})) {
      const alias = record?.storageAlias || record?.providerAlias;
      if (alias && record?.id) out.add(`${alias}/${record.id}`);
    }
  } catch {}
  for (const [alias, models] of Object.entries(PROVIDER_MODELS)) {
    if (!Array.isArray(models)) continue;
    for (const model of models) {
      if (model?.id) out.add(`${alias}/${model.id}`);
    }
  }
  return [...out];
}

/**
 * Apply catalog data to every known model. Never throws and never overwrites a
 * stronger source. Returns model counts per source for the refresh endpoint.
 */
export async function enrichModelsWithCatalog({ force = false, fetchImpl } = {}) {
  const empty = { enabled: catalogEnrichmentEnabled(), enriched: 0, fromProvider: 0, fromCatalog: 0, unknown: 0, total: 0, sources: [] };
  if (!empty.enabled) return empty;
  let index;
  let sources;
  try {
    ({ index, sources } = await loadCatalogIndex({ force, fetchImpl }));
  } catch (err) {
    logOnce("load", String(err?.message || "catalog load failed").slice(0, 200));
    return { ...empty, sources: [] };
  }
  const fullModels = await collectKnownFullModels();
  let enriched = 0;
  for (const fullModel of fullModels) {
    try {
      const { modelId } = splitFullModel(fullModel);
      const match = findCatalogMatch(index, modelId);
      if (!match) continue;
      const patch = catalogPatch(match.entry);
      if (Object.keys(patch).length === 0) continue;
      await upsertModelMetadata(fullModel, patch, "catalog", { confidence: match.confidence });
      enriched += 1;
    } catch {}
  }

  let fromProvider = 0;
  let fromCatalog = 0;
  let unknown = 0;
  try {
    const records = await bulkGetMetadata(fullModels);
    for (const fullModel of fullModels) {
      const sourcesForModel = getMetadataSources(records[fullModel]);
      const values = Object.values(sourcesForModel);
      if (values.includes("probe") || values.includes("provider") || values.includes("static")) fromProvider += 1;
      else if (values.includes("catalog")) fromCatalog += 1;
      else unknown += 1;
    }
  } catch {
    unknown = fullModels.length;
  }

  return {
    enabled: true,
    enriched,
    fromProvider,
    fromCatalog,
    unknown,
    total: fullModels.length,
    catalogSize: index.size,
    sources,
  };
}

export async function getCatalogStatus() {
  const out = [];
  for (const source of CATALOG_SOURCES) {
    const cached = await readCached(source.id);
    out.push({
      id: source.id,
      entries: Array.isArray(cached?.entries) ? cached.entries.length : 0,
      fetchedAt: cached?.fetchedAt || null,
      checkedAt: cached?.checkedAt || null,
      enabled: catalogEnrichmentEnabled(),
    });
  }
  return out;
}
