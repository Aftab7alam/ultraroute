import { makeKv } from "../db/helpers/kvStore.js";

const store = makeKv("modelTestResults");

const KIND_ALIASES = { chat: "llm", websearch: "search" };

/**
 * Results are stored per model *and kind* (`alias/model::kind`) so a model
 * that exists as both `llm` and `stt` keeps two independent outcomes. The old
 * bare-model key is still written by nothing but still read, and is treated as
 * an `llm` result for backward compatibility.
 */
export function normalizeResultKind(kind) {
  const key = String(kind || "llm").trim().toLowerCase();
  return KIND_ALIASES[key] || key;
}

export function modelResultKey(fullModel, kind) {
  return `${fullModel}::${normalizeResultKind(kind)}`;
}

export async function saveModelTestResult(fullModel, result) {
  if (!fullModel || typeof fullModel !== "string") return;
  const kind = normalizeResultKind(result?.kind);
  const slash = fullModel.indexOf("/");
  await store.set(`${fullModel}::${kind}`, {
    kind,
    status: result.status,
    latencyMs: result.latencyMs ?? null,
    statusCode: result.statusCode ?? null,
    errorCode: result.errorCode ?? null,
    errorMessage: result.errorMessage ?? null,
    // Evidence, not just a verdict: one short sentence describing what the
    // probe observed, and which metadata fields it confirmed.
    verdictNote: typeof result.verdictNote === "string" ? result.verdictNote.slice(0, 160) : null,
    metadataSources: result.metadataSources && typeof result.metadataSources === "object"
      ? result.metadataSources
      : null,
    // Why the row is not a model verdict (needsConnection / deadProvider /
    // probeMismatch / notApplicable) — drives the honest skip counters.
    skipReason: result.skipReason ?? null,
    // Attribution: which connection answered and what upstream model it hit.
    providerAlias: result.providerAlias ?? (slash > 0 ? fullModel.slice(0, slash) : null),
    connectionId: result.connectionId ?? null,
    connectionName: result.connectionName ?? null,
    upstreamModel: result.upstreamModel ?? null,
    attemptCount: result.attemptCount ?? 1,
    testedAt: result.testedAt ?? new Date().toISOString(),
  });
}

function bareKeyRank(kind) {
  // New per-kind results always beat the legacy bare key; among new keys, the
  // chat-completion result is the best stand-in for the old bare value.
  if (kind === "llm") return 2;
  if (kind === "chat") return 1;
  return 0;
}

/**
 * Read results. Every stored key is returned as-is (`full::kind`), plus one
 * merged bare key per model (`full`) so existing consumers that index by the
 * bare model string keep working. The per-kind `llm` result wins over the
 * legacy bare row; legacy rows are never rewritten or deleted.
 */
export async function getModelTestResults(providerAlias) {
  const all = await store.getAll();
  const out = {};
  const bare = new Map();

  for (const [key, value] of Object.entries(all)) {
    const separator = key.indexOf("::");
    if (separator > 0) {
      out[key] = value;
      const fullModel = key.slice(0, separator);
      const rank = bareKeyRank(normalizeResultKind(key.slice(separator + 2)));
      const previous = bare.get(fullModel);
      if (!previous || rank > previous.rank) bare.set(fullModel, { value, rank });
    } else {
      const previous = bare.get(key);
      if (!previous) bare.set(key, { value, rank: -1 });
    }
  }

  for (const [fullModel, entry] of bare) out[fullModel] = entry.value;

  if (!providerAlias) return out;
  const prefix = `${providerAlias}/`;
  const filtered = {};
  for (const [key, value] of Object.entries(out)) {
    if (key.startsWith(prefix)) filtered[key] = value;
  }
  return filtered;
}

export async function getLeanModelTestResults() {
  const all = await store.getAll();
  const bare = new Map();

  for (const [key, value] of Object.entries(all)) {
    if (!value || typeof value !== "object") continue;
    const separator = key.indexOf("::");
    if (separator > 0) {
      const fullModel = key.slice(0, separator);
      const rank = bareKeyRank(normalizeResultKind(key.slice(separator + 2)));
      const previous = bare.get(fullModel);
      if (!previous || rank > previous.rank) bare.set(fullModel, { value, rank });
    } else {
      const previous = bare.get(key);
      if (!previous) bare.set(key, { value, rank: -1 });
    }
  }

  const out = {};
  for (const [fullModel, { value }] of bare) {
    out[fullModel] = {
      kind: value.kind ?? null,
      status: value.status,
      latencyMs: value.latencyMs ?? null,
      statusCode: value.statusCode ?? null,
      errorCode: value.errorCode ?? null,
      errorMessage: value.errorMessage ?? null,
      verdictNote: value.verdictNote ?? null,
      skipReason: value.skipReason ?? null,
      connectionId: value.connectionId ?? null,
      connectionName: value.connectionName ?? null,
      upstreamModel: value.upstreamModel ?? null,
      attemptCount: value.attemptCount ?? 1,
      testedAt: value.testedAt ?? null,
    };
  }
  return out;
}

export async function clearModelTestResults(providerAlias) {
  if (!providerAlias) return;
  // The prefix covers both the legacy bare keys and `model::kind` keys.
  await store.removeByPrefix(`${providerAlias}/`);
}
