/**
 * Shared combo handling, ordering, and per-target runtime health.
 */

import { checkFallbackError, formatRetryAfter } from "./accountFallback.js";
import { unavailableResponse } from "../utils/error.js";

export const COMBO_COOLDOWN_MS = 30_000;
const COOLDOWN_STATUSES = new Set([429, 408, 500, 502, 503, 504]);
const comboRotationState = new Map();
const targetRuntime = new Map();
const comboTargetUsage = new Map();
let routingDataCache = { value: null, expiresAt: 0 };

function normalizeStepCount(value) {
  const parsed = Number.parseInt(value, 10);
  return Number.isFinite(parsed) && parsed > 0 ? parsed : 1;
}

function getRuntime(model) {
  let state = targetRuntime.get(model);
  if (!state) {
    state = { status: null, latencyMs: null, cooldownUntil: 0 };
    targetRuntime.set(model, state);
  }
  return state;
}

function getComboUsage(comboName, model) {
  const key = `${comboName || "__default__"}\0${model}`;
  let state = comboTargetUsage.get(key);
  if (!state) {
    state = { attempts: 0, lastSuccessAt: 0 };
    comboTargetUsage.set(key, state);
  }
  return state;
}

function rotateModelsFromIndex(models, index) {
  return [...models.slice(index), ...models.slice(0, index)];
}

export function getRotatedModels(models, comboName, strategy, stepCount = 1) {
  if (!Array.isArray(models) || models.length <= 1 || normalizeStrategy(strategy) !== "round-robin") {
    return models;
  }
  const key = comboName || "__default__";
  const state = comboRotationState.get(key) || { index: 0, useCount: 0 };
  const index = state.index % models.length;
  const nextCount = state.useCount + 1;
  comboRotationState.set(key, nextCount >= normalizeStepCount(stepCount)
    ? { index: (index + 1) % models.length, useCount: 0 }
    : { index, useCount: nextCount });
  return rotateModelsFromIndex(models, index);
}

function normalizeStrategy(strategy) {
  if (strategy === "fallback" || !strategy) return "priority";
  return strategy;
}

function testStatus(results, model) {
  const status = results?.[model]?.status;
  return status === "passed" || status === "working" ? "working"
    : status ? "error" : "untested";
}

function testLatency(results, model) {
  const value = Number(results?.[model]?.latencyMs);
  return Number.isFinite(value) && value >= 0 ? value : null;
}

function priceForModel(pricing, model) {
  const slash = model.indexOf("/");
  const provider = slash < 0 ? "" : model.slice(0, slash);
  const id = slash < 0 ? model : model.slice(slash + 1);
  const item = pricing?.[provider]?.[id];
  if (!item) return Number.POSITIVE_INFINITY;
  const input = Number(item.input);
  const output = Number(item.output);
  if (item.free === true) return 0;
  const values = [input, output].filter((value) => Number.isFinite(value) && value >= 0);
  return values.length ? values.reduce((sum, value) => sum + value, 0) : Number.POSITIVE_INFINITY;
}

export function orderComboModels(models, strategy = "priority", {
  comboName = "",
  stepCount = 1,
  testResults = {},
  pricing = {},
  random = Math.random,
} = {}) {
  if (!Array.isArray(models)) return [];
  const normalized = normalizeStrategy(strategy);
  if (normalized === "round-robin") return getRotatedModels(models, comboName, normalized, stepCount);
  const indexed = models.map((model, index) => ({ model, index }));
  const usage = (model) => comboTargetUsage.get(`${comboName || "__default__"}\0${model}`);
  if (normalized === "random") {
    for (let i = indexed.length - 1; i > 0; i--) {
      const j = Math.floor(random() * (i + 1));
      [indexed[i], indexed[j]] = [indexed[j], indexed[i]];
    }
    return indexed.map(({ model }) => model);
  }
  const runtime = (model) => targetRuntime.get(model);
  const compare = (a, b) => {
    if (normalized === "least-used") {
      return (usage(a.model)?.attempts || 0) - (usage(b.model)?.attempts || 0) || a.index - b.index;
    }
    const ar = runtime(a.model);
    const br = runtime(b.model);
    if (normalized === "fastest") {
      const al = ar?.latencyMs ?? testLatency(testResults, a.model) ?? Number.POSITIVE_INFINITY;
      const bl = br?.latencyMs ?? testLatency(testResults, b.model) ?? Number.POSITIVE_INFINITY;
      return al - bl || a.index - b.index;
    }
    if (normalized === "free-first") {
      return priceForModel(pricing, a.model) - priceForModel(pricing, b.model) || a.index - b.index;
    }
    if (normalized === "lkgp") {
      const at = usage(a.model)?.lastSuccessAt || (testStatus(testResults, a.model) === "working" ? 1 : 0);
      const bt = usage(b.model)?.lastSuccessAt || (testStatus(testResults, b.model) === "working" ? 1 : 0);
      return bt - at || a.index - b.index;
    }
    if (normalized === "fill-first") {
      const rank = (model, record) => record?.status === "working" || testStatus(testResults, model) === "working"
        ? 0
        : record?.status === "error" || testStatus(testResults, model) === "error" ? 2 : 1;
      return rank(a.model, ar) - rank(b.model, br) || a.index - b.index;
    }
    return a.index - b.index;
  };
  indexed.sort(compare);
  return indexed.map(({ model }) => model);
}

export function getComboTargetHealth(combos = [], testResults = {}, now = Date.now()) {
  const targets = {};
  const byName = new Map((combos || []).map((combo) => [combo.name, combo]));
  const addTarget = (model, seen = new Set()) => {
    if (typeof model !== "string" || !model) return;
    const nested = !model.includes("/") ? byName.get(model) : null;
    if (nested) {
      if (seen.has(model)) return;
      const nextSeen = new Set(seen);
      nextSeen.add(model);
      for (const member of nested.models || []) addTarget(member, nextSeen);
      return;
    }
    const runtime = targetRuntime.get(model);
    const cooldownMs = Math.max(0, (runtime?.cooldownUntil || 0) - now);
    const status = cooldownMs > 0
      ? "cooldown"
      : runtime?.status || testStatus(testResults, model);
    targets[model] = {
      status,
      latencyMs: runtime?.latencyMs ?? testLatency(testResults, model),
      cooldownMs,
    };
  };
  for (const combo of combos || []) {
    for (const model of combo.models || []) addTarget(model, new Set([combo.name]));
  }
  return { targets };
}

export function resetComboRotation(comboName) {
  if (comboName) comboRotationState.delete(comboName);
  else comboRotationState.clear();
}

export function resetComboRuntime() {
  targetRuntime.clear();
  comboTargetUsage.clear();
  routingDataCache = { value: null, expiresAt: 0 };
}

export function getComboModelsFromData(modelStr, combosData) {
  if (modelStr.includes("/")) return null;
  const combos = Array.isArray(combosData) ? combosData : (combosData?.combos || []);
  const combo = combos.find((entry) => entry.name === modelStr);
  return combo?.models?.length ? combo.models : null;
}

async function loadOrderingData(strategy, provided, log) {
  if (provided) return provided;
  if (!["fastest", "free-first", "lkgp", "fill-first"].includes(strategy)) return {};
  if (routingDataCache.value && routingDataCache.expiresAt > Date.now()) return routingDataCache.value;
  const pending = (async () => {
    const [{ getModelTestResults }, { getPricing }] = await Promise.all([
      import("../../src/lib/models/modelTestRepo.js"),
      import("../../src/lib/db/repos/pricingRepo.js"),
    ]);
    const [testResults, pricing] = await Promise.all([getModelTestResults(), getPricing()]);
    return { testResults, pricing };
  })();
  routingDataCache = { value: pending, expiresAt: Date.now() + 5_000 };
  try {
    const value = await pending;
    routingDataCache = { value, expiresAt: Date.now() + 5_000 };
    return value;
  } catch (error) {
    routingDataCache = { value: null, expiresAt: 0 };
    log?.warn("COMBO", "Could not load strategy metadata; using model order and available runtime health", {
      error: error?.message || String(error),
    });
    return {};
  }
}

function responseWithComboHeaders(response, model, comboName) {
  const headers = new Headers(response.headers);
  if (!headers.has("X-Routed-Model")) headers.set("X-Routed-Model", model);
  headers.set("X-Combo-Target", comboName || model);
  return new Response(response.body, {
    status: response.status,
    statusText: response.statusText,
    headers,
  });
}

function allCoolingResponse(models) {
  const remaining = models
    .map((model) => Math.max(0, (targetRuntime.get(model)?.cooldownUntil || 0) - Date.now()))
    .filter((value) => value > 0);
  const seconds = remaining.length ? Math.max(1, Math.ceil(Math.min(...remaining) / 1000)) : 30;
  return new Response(JSON.stringify({ error: { message: "All combo targets are cooling down" } }), {
    status: 503,
    headers: { "Content-Type": "application/json", "Retry-After": String(seconds) },
  });
}

export async function handleComboChat({
  body,
  models,
  handleSingleModel,
  log,
  comboName,
  comboStrategy,
  comboStickyLimit,
  stepCount,
  routingData,
}) {
  const strategy = normalizeStrategy(comboStrategy);
  const readyModels = (models || []).filter((model) => {
    const runtime = targetRuntime.get(model);
    return !runtime || runtime.cooldownUntil <= Date.now();
  });
  if (readyModels.length === 0) return allCoolingResponse(models || []);

  const data = await loadOrderingData(strategy, routingData, log);
  const orderedModels = strategy === "round-robin"
    ? getRotatedModels(readyModels, comboName, strategy, stepCount ?? comboStickyLimit)
    : orderComboModels(readyModels, strategy, { comboName, stepCount, ...data });

  let lastError = null;
  let earliestRetryAfter = null;
  let lastStatus = null;
  for (let i = 0; i < orderedModels.length; i++) {
    const model = orderedModels[i];
    const runtime = getRuntime(model);
    const usage = getComboUsage(comboName, model);
    usage.attempts++;
    const startedAt = Date.now();
    log.info("COMBO", `Trying model ${i + 1}/${orderedModels.length}: ${model}`);

    try {
      const result = await handleSingleModel(body, model);
      const elapsed = Math.max(0, Date.now() - startedAt);
      runtime.latencyMs = runtime.latencyMs === null ? elapsed : Math.round(runtime.latencyMs * 0.7 + elapsed * 0.3);
      if (result.ok) {
        runtime.status = "working";
        usage.lastSuccessAt = Date.now();
        runtime.cooldownUntil = 0;
        log.info("COMBO", `Model ${model} succeeded`);
        return responseWithComboHeaders(result, model, comboName);
      }

      let errorText = result.statusText || "";
      let retryAfter = null;
      try {
        const errorBody = await result.clone().json();
        errorText = errorBody?.error?.message || errorBody?.error || errorBody?.message || errorText;
        retryAfter = errorBody?.retryAfter || null;
      } catch {
        // The upstream error body is optional.
      }
      if (retryAfter && (!earliestRetryAfter || new Date(retryAfter) < new Date(earliestRetryAfter))) {
        earliestRetryAfter = retryAfter;
      }
      if (typeof errorText !== "string") {
        try { errorText = JSON.stringify(errorText); } catch { errorText = String(errorText); }
      }
      runtime.status = "error";
      if (COOLDOWN_STATUSES.has(result.status)) runtime.cooldownUntil = Date.now() + COMBO_COOLDOWN_MS;
      const { shouldFallback } = checkFallbackError(result.status, errorText);
      if (!shouldFallback) {
        log.warn("COMBO", `Model ${model} failed (no fallback)`, { status: result.status });
        return result;
      }
      lastError = errorText || String(result.status);
      if (!lastStatus) lastStatus = result.status;
      log.warn("COMBO", `Model ${model} failed, trying next`, { status: result.status });
    } catch (error) {
      const elapsed = Math.max(0, Date.now() - startedAt);
      runtime.latencyMs = runtime.latencyMs === null ? elapsed : Math.round(runtime.latencyMs * 0.7 + elapsed * 0.3);
      runtime.status = "error";
      runtime.cooldownUntil = Date.now() + COMBO_COOLDOWN_MS;
      lastError = error?.message || String(error);
      if (!lastStatus) lastStatus = 500;
      log.warn("COMBO", `Model ${model} threw error, trying next`, { error: lastError });
    }
  }

  const allDisabled = lastError && lastError.toLowerCase().includes("no credentials");
  const status = allDisabled ? 503 : (lastStatus || 503);
  const msg = lastError || "All combo models unavailable";
  if (earliestRetryAfter) {
    const retryHuman = formatRetryAfter(earliestRetryAfter);
    log.warn("COMBO", `All models failed | ${msg} (${retryHuman})`);
    return unavailableResponse(status, msg, earliestRetryAfter, retryHuman);
  }
  log.warn("COMBO", `All models failed | ${msg}`);
  return new Response(JSON.stringify({ error: { message: msg } }), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}
