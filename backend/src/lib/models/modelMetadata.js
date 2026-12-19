import { makeKv } from "../db/helpers/kvStore.js";

/**
 * Model metadata with provenance.
 *
 * Every field is `{ value, source, fetchedAt }` — a value without a source is
 * not allowed to exist. `source` is one of:
 *   probe    — the model itself answered and confirmed the value
 *   provider — the provider/connection discovery response declared it
 *   static   — a value hardcoded in this repository (never invented)
 *   catalog  — OpenRouter / models.dev enrichment
 *   unknown  — placeholder; lowest precedence, always rendered as "unknown"
 *
 * Values are never fabricated. `null` means "not known", and the UI renders
 * that as "unknown" rather than a default.
 */

export const METADATA_SOURCES = Object.freeze({
  probe: { rank: 5, label: "Probe" },
  provider: { rank: 4, label: "Provider" },
  static: { rank: 3, label: "Static" },
  catalog: { rank: 2, label: "Catalog" },
  unknown: { rank: 1, label: "Unknown" },
});

export const METADATA_FIELDS = Object.freeze([
  "contextLength",
  "maxOutputTokens",
  "pricing",
  "modalities",
  "params",
  "kind",
  "capabilities",
]);

export const CAPABILITY_NAMES = Object.freeze(["tools", "vision", "jsonSchema", "reasoning", "streaming"]);

const CACHE_TTL_MS = 30000;

const store = makeKv("modelMetadata");
const cache = new Map(); // key -> { record, at }
let allCache = null; // { records, at }

async function loadAllMetadataCached() {
  const now = Date.now();
  if (allCache && now - allCache.at < CACHE_TTL_MS) {
    return allCache.records;
  }
  let all = {};
  try {
    all = await store.getAll();
  } catch {
    all = {};
  }
  allCache = { records: all, at: now };
  for (const [key, record] of Object.entries(all)) {
    if (record) cache.set(key, { record, at: now });
  }
  return all;
}

export async function getAllCapabilitiesSummary() {
  const all = await loadAllMetadataCached();
  const out = {};
  for (const [id, record] of Object.entries(all)) {
    const source = record?.capabilities;
    if (!source || typeof source !== "object") continue;
    let view = null;
    for (const name of CAPABILITY_NAMES) {
      const entry = source[name];
      if (entry && typeof entry.supported === "boolean") {
        if (!view) view = {};
        view[name] = {
          supported: entry.supported,
          source: entry.source || null,
          fetchedAt: entry.fetchedAt || null,
          note: entry.note || null,
        };
      }
    }
    if (view) out[id] = view;
  }
  return out;
}

export function getCachedProbeKindSources(fullModel, kind) {
  const key = normalizeFullModel(fullModel);
  if (!key) return null;
  const cached = cache.get(key) || (allCache?.records?.[key] ? { record: allCache.records[key], at: allCache.at } : null);
  if (!cached || Date.now() - cached.at >= CACHE_TTL_MS) return null;
  const rec = cached.record;
  if (rec?.kind?.source === "probe" && rec?.kind?.value === kind) {
    return getMetadataSources(rec);
  }
  return null;
}

function sourceRank(source) {
  return METADATA_SOURCES[source]?.rank ?? 0;
}

function isKnown(source) {
  return Object.prototype.hasOwnProperty.call(METADATA_SOURCES, source);
}

function clone(value) {
  if (value === null || value === undefined) return value;
  if (typeof structuredClone === "function") {
    try { return structuredClone(value); } catch {}
  }
  return JSON.parse(JSON.stringify(value));
}

export function normalizeFullModel(fullModel) {
  const value = String(fullModel || "").trim();
  return value.slice(0, 300);
}

export function splitFullModel(fullModel) {
  const s = normalizeFullModel(fullModel);
  const slash = s.indexOf("/");
  if (slash <= 0) return { providerAlias: null, modelId: s };
  return { providerAlias: s.slice(0, slash), modelId: s.slice(slash + 1) };
}

function entry(value, source, fetchedAt, confidence) {
  if (value === null || value === undefined) return null;
  const out = { value: clone(value), source, fetchedAt };
  if (typeof confidence === "number" && Number.isFinite(confidence)) out.confidence = confidence;
  return out;
}

/**
 * Merge a patch into an existing record, field by field, honouring precedence.
 * A weaker source never overwrites a stronger one; an equal source refreshes
 * the value and timestamp. Capabilities merge per capability name.
 */
export function mergeMetadata(existing, patch = {}, source, options = {}) {
  if (!isKnown(source)) throw new Error(`Unknown metadata source: ${source}`);
  const confidence = Number.isFinite(options?.confidence) ? options.confidence : undefined;
  const now = new Date().toISOString();
  const base = existing && typeof existing === "object" ? clone(existing) : {
    fullModel: null,
    providerAlias: null,
    modelId: null,
    updatedAt: null,
    contextLength: null,
    maxOutputTokens: null,
    pricing: null,
    modalities: null,
    params: null,
    kind: null,
    capabilities: {},
  };

  for (const field of METADATA_FIELDS) {
    if (field === "capabilities") continue;
    if (!Object.prototype.hasOwnProperty.call(patch, field)) continue;
    const value = patch[field];
    if (value === null || value === undefined) continue;
    const previous = base[field];
    if (previous && sourceRank(previous.source) > sourceRank(source)) continue;
    base[field] = entry(value, source, now, confidence);
  }

  if (patch.capabilities && typeof patch.capabilities === "object") {
    for (const name of CAPABILITY_NAMES) {
      if (!Object.prototype.hasOwnProperty.call(patch.capabilities, name)) continue;
      const capability = patch.capabilities[name];
      if (capability === null || capability === undefined) continue;
      const previous = base.capabilities?.[name];
      if (previous && sourceRank(previous.source) > sourceRank(source)) continue;
      // Accept either a bare boolean or a `{ supported }` object.
      const supported = typeof capability === "boolean" ? capability : capability.supported;
      if (typeof supported !== "boolean" && supported !== null) continue;
      base.capabilities = base.capabilities || {};
      base.capabilities[name] = { supported: supported === null ? null : supported, source, fetchedAt: now };
      // Evidence: one short observation from the probe (never a guess).
      if (typeof capability === "object" && typeof capability.note === "string" && capability.note.trim()) {
        base.capabilities[name].note = capability.note.slice(0, 160);
      }
      if (confidence !== undefined) base.capabilities[name].confidence = confidence;
    }
  }

  base.updatedAt = now;
  return base;
}

export async function getModelMetadata(fullModel) {
  const key = normalizeFullModel(fullModel);
  if (!key) return null;
  const cached = cache.get(key);
  if (cached && Date.now() - cached.at < CACHE_TTL_MS) return clone(cached.record);
  let record = null;
  try {
    record = await store.get(key);
  } catch {
    record = null;
  }
  if (record) cache.set(key, { record, at: Date.now() });
  return clone(record);
}

export async function bulkGetMetadata(fullModels = []) {
  const keys = [...new Set((Array.isArray(fullModels) ? fullModels : []).map(normalizeFullModel).filter(Boolean))];
  const out = {};
  const missing = [];
  const now = Date.now();
  for (const key of keys) {
    const cached = cache.get(key);
    if (cached && now - cached.at < CACHE_TTL_MS) out[key] = clone(cached.record);
    else missing.push(key);
  }
  if (missing.length > 0) {
    const all = await loadAllMetadataCached();
    for (const key of missing) {
      const record = all[key] || null;
      if (record) {
        cache.set(key, { record, at: Date.now() });
        out[key] = clone(record);
      }
    }
  }
  for (const key of keys) if (!(key in out)) out[key] = null;
  return out;
}

/**
 * Record metadata from a declared source. Only fields present in `patch` are
 * considered; stronger existing sources are never downgraded.
 *
 * @param {string} fullModel `alias/model-id`
 * @param {object} patch subset of { contextLength, maxOutputTokens, pricing,
 *   modalities, params, kind, capabilities }
 * @param {"probe"|"provider"|"static"|"catalog"|"unknown"} source
 * @returns {Promise<object|null>} the merged record
 */
export async function upsertModelMetadata(fullModel, patch, source, options = {}) {
  const key = normalizeFullModel(fullModel);
  if (!key) return null;
  if (!isKnown(source)) throw new Error(`Unknown metadata source: ${source}`);
  let existing = null;
  try {
    existing = await store.get(key);
  } catch {
    existing = null;
  }
  const merged = mergeMetadata(existing, patch, source, options);
  merged.fullModel = key;
  const split = splitFullModel(key);
  merged.providerAlias = split.providerAlias;
  merged.modelId = split.modelId;
  await store.set(key, merged);
  cache.set(key, { record: merged, at: Date.now() });
  if (allCache?.records) allCache.records[key] = merged;
  return clone(merged);
}

/**
 * Compact `{ field: source }` view used by API responses and test results.
 */
export function getMetadataSources(record) {
  if (!record || typeof record !== "object") return {};
  const out = {};
  for (const field of METADATA_FIELDS) {
    if (field === "capabilities") continue;
    if (record[field]?.source) out[field] = record[field].source;
  }
  for (const name of CAPABILITY_NAMES) {
    if (record.capabilities?.[name]?.source) out[`capabilities.${name}`] = record.capabilities[name].source;
  }
  return out;
}

/**
 * Convenience helper: a readable value, never a guessed one.
 */
export function metadataValue(record, field) {
  return record?.[field]?.value ?? null;
}

export function clearMetadataCache() {
  cache.clear();
  allCache = null;
}
