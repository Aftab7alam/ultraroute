/**
 * Direct per-target combo testing and safe failed-target removal.
 *
 * Key invariants:
 * - Never masks a broken target via combo fallback: every entry is probed directly.
 * - Preserves entry index so duplicate model IDs are tracked independently while
 *   reusing a single probe execution per unique target within a run (no double spend).
 * - Never runs billable image/video probes unless confirmPaidProbes === true.
 * - Reuses existing pingModelByKind, classifyTestError, NEVER_DISABLE_CODES,
 *   sanitizeErrorMessage, and makeKv (compatible with both SQLite and PostgreSQL).
 * - Removal checks expectedUpdatedAt for concurrency protection (409 on stale),
 *   modifies only the target combo, and returns an undoSnapshot.
 */

import { makeKv } from "../db/helpers/kvStore.js";
import { getComboById, getCombos, updateCombo } from "../localDb.js";
import { pingModelByKind } from "../../routes/models/test/ping.js";
import { resolveModelKindInfo } from "./modelKind.js";
import {
  classifyTestError,
  NEVER_DISABLE_CODES,
  sanitizeErrorMessage,
} from "./testBatch.js";
import { resetComboRotation } from "../../../open-sse/services/combo.js";

const comboTestStore = makeKv("comboTestResults");

export const PAID_PROBE_KINDS = Object.freeze(new Set(["image", "video"]));
export const DEFAULT_COMBO_TEST_CONCURRENCY = 4;
export const MAX_COMBO_TEST_CONCURRENCY = 8;
export const MIN_COMBO_TEST_CONCURRENCY = 1;

// Active in-memory runs for cancellation and duplicate-run guarding.
const activeRuns = new Map();

function splitModelRef(ref) {
  const s = String(ref || "").trim();
  const slash = s.indexOf("/");
  if (slash <= 0) return { provider: "", modelId: s };
  return { provider: s.slice(0, slash), modelId: s.slice(slash + 1) };
}

function clampConcurrency(value) {
  const n = Number(value);
  if (!Number.isFinite(n) || n <= 0) return DEFAULT_COMBO_TEST_CONCURRENCY;
  return Math.min(MAX_COMBO_TEST_CONCURRENCY, Math.max(MIN_COMBO_TEST_CONCURRENCY, Math.floor(n)));
}

function actionableHint(errorCode) {
  switch (errorCode) {
    case "auth":
      return "Check the provider API key or OAuth connection — this is not a model failure.";
    case "billing":
      return "Account credits, billing, or plan required — this is not a model failure.";
    case "rate_limited":
      return "Provider rate limit hit — retry later.";
    case "timeout":
      return "Request timed out — upstream may be slow or temporarily unavailable.";
    case "network":
      return "Network or DNS error contacting the provider.";
    case "not_configured":
      return "No active connection is configured for this provider.";
    case "probe_mismatch":
      return "Probe parameters did not match the provider API schema — model was not marked broken.";
    case "not_applicable":
      return "Probe is not applicable for this model/provider combination.";
    case "cycle":
      return "Nested combo reference forms a cycle and cannot be expanded.";
    case "deprecated":
      return "Provider reported this model does not exist or is deprecated.";
    case "not_found":
      return "Model or endpoint was not found on the provider.";
    default:
      return null;
  }
}

/**
 * Expand a combo's models array into concrete target entries while preserving
 * each top-level entry's index and safely detecting nested combo cycles.
 */
export function expandComboTargets(combo, allCombos = [], resolveKind = resolveModelKindInfo) {
  const byName = new Map((allCombos || []).map((entry) => [entry.name, entry]));
  const expanded = [];

  const visit = (ref, topIndex, viaChain, seenCombos) => {
    const raw = String(ref || "").trim();
    if (!raw) return;

    const nested = !raw.includes("/") ? byName.get(raw) : null;
    if (nested) {
      if (seenCombos.has(nested.name)) {
        expanded.push({
          entryIndex: topIndex,
          model: raw,
          provider: "",
          modelId: raw,
          kind: "chat",
          kindSource: "unknown",
          kindVerified: false,
          isFallbackKind: true,
          isPaidKind: false,
          viaCombo: [...viaChain, nested.name].join(" → "),
          isNested: viaChain.length > 0 || true,
          cycleDetected: true,
        });
        return;
      }
      const nextSeen = new Set(seenCombos);
      nextSeen.add(nested.name);
      const nextVia = [...viaChain, nested.name];
      for (const child of nested.models || []) {
        visit(child, topIndex, nextVia, nextSeen);
      }
      return;
    }

    const { provider, modelId } = splitModelRef(raw);
    const kindInfo = resolveKind({ modelId, providerId: provider });
    const kind = kindInfo?.kind || "chat";
    const isPaidKind = PAID_PROBE_KINDS.has(kind);
    expanded.push({
      entryIndex: topIndex,
      model: raw,
      provider,
      modelId,
      kind,
      kindSource: kindInfo?.source || "unknown",
      kindVerified: Boolean(kindInfo?.verified),
      isFallbackKind: Boolean(kindInfo?.isFallback),
      isPaidKind,
      viaCombo: viaChain.length > 0 ? viaChain.join(" → ") : null,
      isNested: viaChain.length > 0,
      cycleDetected: false,
    });
  };

  (combo?.models || []).forEach((model, index) => {
    visit(model, index, [], new Set([combo.name]));
  });

  return expanded;
}

export function summarizeComboResults(results = []) {
  const counts = {
    total: results.length,
    tested: 0,
    working: 0,
    failed: 0,
    inconclusive: 0,
    skipped: 0,
    removableCount: 0,
  };
  for (const r of results) {
    if (r.status === "skipped" || r.status === "pending") {
      if (r.status === "skipped") counts.skipped += 1;
      continue;
    }
    counts.tested += 1;
    if (r.status === "working") counts.working += 1;
    else if (r.status === "failed") counts.failed += 1;
    else counts.inconclusive += 1;
    if (r.eligibleForAutoSelect) counts.removableCount += 1;
  }
  return counts;
}

export function classifyComboTargetOutcome(target, outcome, checkedAt = new Date().toISOString()) {
  if (target.cycleDetected) {
    return {
      ...target,
      status: "inconclusive",
      errorCode: "cycle",
      error: `Nested combo cycle detected at "${target.model}"`,
      hint: actionableHint("cycle"),
      latencyMs: 0,
      httpStatus: null,
      connectionId: null,
      connectionName: null,
      upstreamModel: null,
      checkedAt,
      eligibleForAutoSelect: false,
    };
  }

  if (outcome?.skipped) {
    return {
      ...target,
      status: "skipped",
      errorCode: "cancelled",
      error: "Test was cancelled before this target ran",
      hint: null,
      latencyMs: null,
      httpStatus: null,
      connectionId: null,
      connectionName: null,
      upstreamModel: null,
      checkedAt,
      eligibleForAutoSelect: false,
    };
  }

  const sanitizedError = sanitizeErrorMessage(outcome?.error || "");
  if (outcome?.ok) {
    return {
      ...target,
      status: "working",
      errorCode: null,
      error: null,
      verdictNote: outcome?.verdictNote || null,
      hint: null,
      latencyMs: Number.isFinite(Number(outcome?.latencyMs)) ? Number(outcome.latencyMs) : null,
      httpStatus: outcome?.status ?? 200,
      connectionId: outcome?.connectionId || null,
      connectionName: outcome?.connectionName || null,
      upstreamModel: outcome?.upstreamModel || null,
      checkedAt,
      eligibleForAutoSelect: false,
      reusedProbe: Boolean(outcome?.reusedProbe),
    };
  }

  const errorCode = outcome?.errorCode || classifyTestError({
    status: outcome?.status ?? null,
    error: sanitizedError,
  });
  const isInconclusive = NEVER_DISABLE_CODES.has(errorCode);
  const status = isInconclusive ? "inconclusive" : "failed";

  // STRICT auto-preselection rule:
  // ONLY top-level (non-nested), model-specific definitive failures (deprecated / not_found)
  // that are NOT in NEVER_DISABLE_CODES. Never auth/billing/rate_limited/network/timeout/
  // probe_mismatch/not_configured/not_applicable/unknown/skipped/pending/stale!
  const eligibleForAutoSelect = !target.isNested
    && status === "failed"
    && !NEVER_DISABLE_CODES.has(errorCode)
    && (errorCode === "deprecated" || errorCode === "not_found");

  return {
    ...target,
    status,
    errorCode,
    error: sanitizedError || `Test failed (${errorCode})`,
    verdictNote: outcome?.verdictNote || null,
    hint: actionableHint(errorCode),
    latencyMs: Number.isFinite(Number(outcome?.latencyMs)) ? Number(outcome.latencyMs) : null,
    httpStatus: outcome?.status ?? null,
    connectionId: outcome?.connectionId || null,
    connectionName: outcome?.connectionName || null,
    upstreamModel: outcome?.upstreamModel || null,
    checkedAt,
    eligibleForAutoSelect,
    reusedProbe: Boolean(outcome?.reusedProbe),
  };
}

export async function getComboTestResult(comboId) {
  const saved = await comboTestStore.get(comboId);
  if (!saved) return null;
  const combo = await getComboById(comboId);
  const isStale = Boolean(combo && saved.comboUpdatedAt && combo.updatedAt !== saved.comboUpdatedAt);
  const results = Array.isArray(saved.results)
    ? saved.results.map((r) => (isStale ? { ...r, eligibleForAutoSelect: false } : r))
    : [];
  return {
    ...saved,
    isStale,
    currentUpdatedAt: combo?.updatedAt || null,
    results,
    summary: summarizeComboResults(results),
  };
}

export function cancelComboTest(comboId) {
  const run = activeRuns.get(comboId);
  if (!run) return false;
  run.cancelled = true;
  return true;
}

export function isComboTestRunning(comboId) {
  return activeRuns.has(comboId);
}

/**
 * Test every target of a combo directly (no fallback masking).
 * Accepts optional dependency injection for deterministic unit tests.
 */
export async function runComboTest(comboId, options = {}, deps = {}) {
  const loadCombo = deps.getComboById || getComboById;
  const loadCombos = deps.getCombos || getCombos;
  const ping = deps.pingModelByKind || pingModelByKind;
  const saveResult = deps.saveResult || ((id, data) => comboTestStore.set(id, data));
  const resolveKind = deps.resolveModelKindInfo || resolveModelKindInfo;

  const combo = await loadCombo(comboId);
  if (!combo) {
    const err = new Error("Combo not found");
    err.statusCode = 404;
    throw err;
  }

  const allCombos = await loadCombos();
  const expanded = expandComboTargets(combo, allCombos, resolveKind);

  // Paid probe confirmation gate: NEVER run image/video probes without explicit consent.
  const paidTargets = expanded.filter((t) => !t.cycleDetected && t.isPaidKind);
  if (paidTargets.length > 0 && options.confirmPaidProbes !== true) {
    const uniquePaid = [...new Set(paidTargets.map((t) => t.model))];
    return {
      requiresPaidConfirmation: true,
      comboId: combo.id,
      comboName: combo.name,
      paidTargets: uniquePaid,
      paidKinds: [...new Set(paidTargets.map((t) => t.kind))],
      message: `This combo contains ${uniquePaid.length} potentially billable image/video model${uniquePaid.length === 1 ? "" : "s"}. Confirm before running live probes.`,
    };
  }

  if (activeRuns.has(comboId)) {
    const err = new Error("A test is already running for this combo");
    err.statusCode = 409;
    throw err;
  }

  const runState = { cancelled: false, startedAt: new Date().toISOString() };
  activeRuns.set(comboId, runState);

  const concurrency = clampConcurrency(options.concurrency);
  const timeoutMs = Number.isFinite(Number(options.timeoutMs)) && Number(options.timeoutMs) > 0
    ? Number(options.timeoutMs)
    : undefined;
  const baseUrl = options.baseUrl || `http://127.0.0.1:${process.env.PORT || 3000}`;

  const results = new Array(expanded.length);
  const probeCache = new Map(); // model+kind -> Promise<outcome> so duplicates don't double-spend

  try {
    let cursor = 0;
    const worker = async () => {
      while (cursor < expanded.length) {
        const idx = cursor++;
        const target = expanded[idx];
        const checkedAt = new Date().toISOString();

        if (target.cycleDetected) {
          results[idx] = classifyComboTargetOutcome(target, null, checkedAt);
          continue;
        }
        if (runState.cancelled) {
          results[idx] = classifyComboTargetOutcome(target, { skipped: true }, checkedAt);
          continue;
        }

        const cacheKey = `${target.model}::${target.kind}`;
        const isReused = probeCache.has(cacheKey);
        if (!isReused) {
          const probePromise = Promise.resolve()
            .then(() => ping(target.model, target.kind, baseUrl, timeoutMs, 0, {
              ...(options.connectionId ? { connectionId: options.connectionId } : {}),
            }))
            .catch((err) => ({
              ok: false,
              error: err?.message || String(err),
              status: err?.status ?? null,
              latencyMs: 0,
            }));
          probeCache.set(cacheKey, probePromise);
        }

        const outcome = await probeCache.get(cacheKey);
        results[idx] = classifyComboTargetOutcome(
          target,
          isReused ? { ...outcome, reusedProbe: true } : outcome,
          checkedAt
        );
      }
    };

    const workerCount = Math.min(concurrency, Math.max(1, expanded.length));
    await Promise.all(Array.from({ length: workerCount }, () => worker()));

    const finishedAt = new Date().toISOString();
    const record = {
      comboId: combo.id,
      comboName: combo.name,
      comboUpdatedAt: combo.updatedAt,
      startedAt: runState.startedAt,
      finishedAt,
      cancelled: runState.cancelled,
      isStale: false,
      summary: summarizeComboResults(results),
      results,
    };

    await saveResult(combo.id, record);
    return record;
  } finally {
    activeRuns.delete(comboId);
  }
}

/**
 * Remove explicitly selected model indices from a single combo.
 * Never modifies global models, providers, or API keys.
 * Enforces expectedUpdatedAt optimistic concurrency check (409 on mismatch).
 */
export async function removeComboTargets(comboId, { expectedUpdatedAt, targetIndices } = {}, deps = {}) {
  const loadCombo = deps.getComboById || getComboById;
  const saveCombo = deps.updateCombo || updateCombo;
  const resetRotation = deps.resetComboRotation || resetComboRotation;
  const loadTestResult = deps.getRawTestResult || ((id) => comboTestStore.get(id));
  const saveTestResult = deps.saveResult || ((id, data) => comboTestStore.set(id, data));

  const combo = await loadCombo(comboId);
  if (!combo) {
    const err = new Error("Combo not found");
    err.statusCode = 404;
    throw err;
  }

  if (expectedUpdatedAt && combo.updatedAt && expectedUpdatedAt !== combo.updatedAt) {
    const err = new Error("Combo was modified after the test run. Re-run the test before removing models.");
    err.statusCode = 409;
    throw err;
  }

  if (!Array.isArray(targetIndices) || targetIndices.length === 0) {
    const err = new Error("Select at least one target to remove");
    err.statusCode = 400;
    throw err;
  }

  const currentModels = Array.isArray(combo.models) ? combo.models : [];
  const removeSet = new Set();
  for (const rawIndex of targetIndices) {
    const idx = Number(rawIndex);
    if (!Number.isInteger(idx) || idx < 0 || idx >= currentModels.length) {
      const err = new Error(`Invalid target index: ${rawIndex}`);
      err.statusCode = 400;
      throw err;
    }
    removeSet.add(idx);
  }

  const removed = [];
  const remaining = [];
  currentModels.forEach((model, index) => {
    if (removeSet.has(index)) {
      removed.push({ index, model });
    } else {
      remaining.push(model);
    }
  });

  const undoSnapshot = {
    comboId: combo.id,
    models: [...currentModels],
    strategy: combo.strategy,
    stepCount: combo.stepCount,
    kind: combo.kind,
    name: combo.name,
  };

  const updated = await saveCombo(comboId, { models: remaining });
  if (!updated) {
    const err = new Error("Combo not found");
    err.statusCode = 404;
    throw err;
  }

  resetRotation(combo.name);

  // Mark existing test record stale so reviewers must re-test before another removal.
  try {
    const existing = await loadTestResult(comboId);
    if (existing) {
      await saveTestResult(comboId, { ...existing, isStale: true });
    }
  } catch { /* non-fatal */ }

  const warning = remaining.length === 0
    ? "This combo now has no models left. Requests sent to it will fail until you add a model or undo."
    : null;

  return {
    combo: updated,
    removed,
    warning,
    undoSnapshot,
  };
}
