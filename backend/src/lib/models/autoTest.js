import {
  getSettings,
  updateSettings,
  getProviderConnections,
  getCustomModels,
  getModelAliases,
  getDisabledModels,
  disableModels,
  enableModels,
  getBlockedModels,
  getPricing,
} from "../db/index.js";
import { getSyncedModels } from "./modelSync.js";
import { PROVIDER_MODELS } from "../../../open-sse/config/providerModels.js";
import {
  AI_PROVIDERS,
  FREE_PROVIDERS,
  ALIAS_TO_ID,
  getProviderAlias,
} from "../../shared/constants/providers.js";
import {
  classifyModelCategory,
  isModelBlocked,
  isModelHidden,
  splitModelRef,
} from "./eligibility.js";
import {
  createTestJob,
  getActiveTestJob,
  cancelTestJob,
  clampConcurrency,
  DEFAULT_CONCURRENCY,
} from "./testBatch.js";

// The auto-test worker reuses the exact batch probe every other test path uses,
// then applies conservative enable/disable rules. All state lives in one
// `autoTest` settings object so the scheduler survives restarts and the sheet
// can restore itself from the server.

const AUTO_TEST_CACHE_KEY = "autoTest";
const TICK_INTERVAL_MS = 30 * 1000;

export const DEFAULT_AUTO_TEST_SETTINGS = {
  enabled: false,
  runAt: "13:30",
  timezone: null,
  scope: "all",
  selectedProviders: [],
  concurrency: DEFAULT_CONCURRENCY,
  maxRunMinutes: 360,
  // Two independent switches, as shown in the sheet. `disableFailed` is the
  // one that mutates the catalog; `testDisabled` opts disabled models into the
  // run and re-enables the ones that answer again.
  disableFailed: true,
  testDisabled: false,
  onlyFree: false,
  freeOnlyMedia: true,
  disableAfterFailures: 2,
  nextRunAt: null,
  lastRun: null,
  failureStreaks: {},
};

// Never a model verdict: transient/provider-side problems, missing credentials
// and unsupported routes must never cost a model its place in the catalog.
const NEVER_DISABLE_CODES = new Set([
  "timeout",
  "rate_limited",
  "network",
  "not_configured",
  "not_applicable",
  // Connection/account problems and probe-payload mismatches say nothing
  // about whether the model works.
  "auth",
  "billing",
  "probe_mismatch",
]);

const NEVER_DISABLE_STATUSES = new Set(["timeout", "not_configured", "not_applicable"]);

const TESTABLE_KINDS = new Set(["llm", "image", "tts", "stt", "embedding", "video", "search"]);

// ── schedule math ─────────────────────────────────────────────

export function parseRunAt(value) {
  const match = /^([01]\d|2[0-3]):([0-5]\d)$/.exec(String(value || "").trim());
  if (!match) return null;
  return { hour: Number(match[1]), minute: Number(match[2]) };
}

function isValidTimeZone(value) {
  if (!value || typeof value !== "string") return false;
  try {
    new Intl.DateTimeFormat("en-US", { timeZone: value });
    return true;
  } catch {
    return false;
  }
}

function wallClockParts(date, timeZone) {
  if (!timeZone) {
    return {
      year: date.getFullYear(),
      month: date.getMonth() + 1,
      day: date.getDate(),
      hour: date.getHours(),
      minute: date.getMinutes(),
      second: date.getSeconds(),
    };
  }
  const parts = {};
  const formatter = new Intl.DateTimeFormat("en-US", {
    timeZone,
    hourCycle: "h23",
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
  for (const part of formatter.formatToParts(date)) parts[part.type] = part.value;
  return {
    year: Number(parts.year),
    month: Number(parts.month),
    day: Number(parts.day),
    hour: Number(parts.hour),
    minute: Number(parts.minute),
    second: Number(parts.second),
  };
}

/**
 * Next instant at which the wall clock in `timeZone` reads `runAt`.
 * Uses wall-clock parts (not UTC) so "13:30" means the user's local 13:30;
 * a DST transition can shift the result by an hour, which is acceptable for a
 * daily maintenance job.
 */
export function computeNextRunAt(runAt, timeZone, from = new Date()) {
  const target = parseRunAt(runAt);
  if (!target) return null;
  const tz = isValidTimeZone(timeZone) ? timeZone : null;
  const now = wallClockParts(from, tz);
  const wallNow = Date.UTC(now.year, now.month - 1, now.day, now.hour, now.minute, now.second);
  const wallTarget = Date.UTC(now.year, now.month - 1, now.day, target.hour, target.minute, 0);
  let delta = wallTarget - wallNow;
  if (delta <= 0) delta += 24 * 60 * 60 * 1000;
  return new Date(from.getTime() + delta).toISOString();
}

// ── settings persistence ──────────────────────────────────────

function clampInt(value, min, max, fallback) {
  const n = Number(value);
  if (!Number.isFinite(n)) return fallback;
  return Math.min(max, Math.max(min, Math.floor(n)));
}

function normalizeIso(value) {
  if (typeof value !== "string") return null;
  const ms = Date.parse(value);
  return Number.isFinite(ms) ? new Date(ms).toISOString() : null;
}

function sanitizeLastRun(value) {
  if (!value || typeof value !== "object" || Array.isArray(value)) return null;
  const out = {};
  for (const key of ["startedAt", "finishedAt", "trigger", "status", "jobId"]) {
    if (typeof value[key] === "string") out[key] = value[key].slice(0, 64);
  }
  for (const key of ["total", "passed", "failed", "timeout", "notConfigured", "notApplicable", "disabled", "reEnabled"]) {
    if (Number.isFinite(value[key])) out[key] = Number(value[key]);
  }
  if (Array.isArray(value.circuitBrokenProviders)) {
    out.circuitBrokenProviders = [...new Set(value.circuitBrokenProviders.map(String))].slice(0, 50);
  }
  if (typeof value.error === "string") out.error = value.error.slice(0, 240);
  return out;
}

function sanitizeFailureStreaks(value) {
  if (!value || typeof value !== "object" || Array.isArray(value)) return {};
  const out = {};
  let count = 0;
  for (const [key, raw] of Object.entries(value)) {
    if (count >= 10000) break;
    if (typeof key !== "string" || key.length > 300) continue;
    const n = Number(raw);
    if (!Number.isFinite(n) || n <= 0) continue;
    out[key] = Math.min(1000, Math.floor(n));
    count += 1;
  }
  return out;
}

export function sanitizeAutoTestSettings(input) {
  const raw = input && typeof input === "object" ? input : {};
  return {
    enabled: raw.enabled === true,
    runAt: parseRunAt(raw.runAt) ? raw.runAt : DEFAULT_AUTO_TEST_SETTINGS.runAt,
    timezone: isValidTimeZone(raw.timezone) ? raw.timezone : null,
    scope: raw.scope === "selected" ? "selected" : "all",
    selectedProviders: Array.isArray(raw.selectedProviders)
      ? [...new Set(raw.selectedProviders.map(String).filter(Boolean))].slice(0, 200)
      : [],
    concurrency: clampConcurrency(raw.concurrency),
    maxRunMinutes: clampInt(raw.maxRunMinutes, 5, 720, DEFAULT_AUTO_TEST_SETTINGS.maxRunMinutes),
    disableFailed: raw.disableFailed !== false,
    testDisabled: raw.testDisabled === true,
    onlyFree: raw.onlyFree === true,
    freeOnlyMedia: raw.freeOnlyMedia !== false,
    disableAfterFailures: clampInt(raw.disableAfterFailures, 1, 10, DEFAULT_AUTO_TEST_SETTINGS.disableAfterFailures),
    nextRunAt: normalizeIso(raw.nextRunAt),
    lastRun: sanitizeLastRun(raw.lastRun),
    failureStreaks: sanitizeFailureStreaks(raw.failureStreaks),
  };
}

export async function getAutoTestSettings() {
  const settings = await getSettings();
  const merged = sanitizeAutoTestSettings(settings[AUTO_TEST_CACHE_KEY]);
  if (merged.enabled && !merged.nextRunAt) {
    merged.nextRunAt = computeNextRunAt(merged.runAt, merged.timezone);
  }
  return merged;
}

/**
 * Builds the settings updater around a settings store so the merge and
 * schedule-anchor rules can be tested with an in-memory store (no database).
 */
export function createAutoTestSettingsUpdater({ read, write }) {
  return async (patch = {}) => {
    const current = sanitizeAutoTestSettings(await read());
    if (current.enabled && !current.nextRunAt) {
      current.nextRunAt = computeNextRunAt(current.runAt, current.timezone);
    }
    const merged = sanitizeAutoTestSettings({ ...current, ...(patch || {}) });
    if (!merged.enabled) {
      merged.nextRunAt = null;
    } else if (
      patch.enabled === true
      || patch.runAt !== undefined
      || patch.timezone !== undefined
      || !merged.nextRunAt
    ) {
      merged.nextRunAt = computeNextRunAt(merged.runAt, merged.timezone);
    }
    await write({ [AUTO_TEST_CACHE_KEY]: merged });
    return merged;
  };
}

export const updateAutoTestSettings = createAutoTestSettingsUpdater({
  read: async () => (await getSettings())[AUTO_TEST_CACHE_KEY],
  write: (patch) => updateSettings(patch),
});

export function publicAutoTestSettings(settings) {
  const { failureStreaks, ...rest } = settings || {};
  return rest;
}

// ── catalog enumeration ───────────────────────────────────────

function pricingValue(entry, keys) {
  for (const key of keys) {
    const value = entry?.[key];
    if (typeof value === "number") return value;
  }
  return null;
}

function isFreeModel(pricing, alias, providerId, modelId, meta) {
  if (meta?.isFree === true) return true;
  const entry = pricing?.[alias]?.[modelId]
    || pricing?.[providerId]?.[modelId]
    || null;
  if (!entry) return false;
  const input = pricingValue(entry, ["input", "prompt", "inputCost", "input_cost"]);
  const output = pricingValue(entry, ["output", "completion", "outputCost", "output_cost"]);
  return input === 0 && (output === 0 || output === null);
}

/**
 * The server-side equivalent of the Models page "connected providers" scope:
 * static catalog + custom models + sync-discovered models + user aliases, with
 * blocked models removed, disabled models skipped unless opted in, and the
 * same category classifier the page uses to pick a per-kind probe.
 */
export async function collectAutoTestModels(settings) {
  const [connections, customModels, modelAliases, disabled, blocks, synced, pricing] = await Promise.all([
    getProviderConnections().catch(() => []),
    getCustomModels().catch(() => []),
    getModelAliases().catch(() => ({})),
    getDisabledModels().catch(() => ({})),
    getBlockedModels().catch(() => ({})),
    getSyncedModels(null).catch(() => ({})),
    getPricing().catch(() => ({})),
  ]);

  const connected = new Set(
    (connections || []).filter((c) => c?.isActive !== false).map((c) => c.provider || c.id),
  );
  const eligibleProvider = (pid) => connected.has(pid) || FREE_PROVIDERS[pid]?.noAuth;
  const selected = new Set(settings.scope === "selected" ? settings.selectedProviders : []);
  const inScope = (providerId, alias) => (
    settings.scope !== "selected"
    || selected.has(providerId)
    || selected.has(alias)
  );

  const out = new Map(); // fullModel -> entry (deduped across sources)
  const consider = (providerId, modelId, name, modelMeta) => {
    if (!modelId || typeof modelId !== "string") return;
    const alias = getProviderAlias(providerId) || providerId;
    if (!eligibleProvider(providerId)) return;
    if (!inScope(providerId, alias)) return;
    const fullModel = `${alias}/${modelId}`;
    if (out.has(fullModel)) return;
    if (isModelBlocked(providerId, modelId, alias, blocks)) return;
    const wasDisabled = isModelHidden(providerId, modelId, alias, disabled);
    if (wasDisabled && !settings.testDisabled) return;

    const category = classifyModelCategory(modelMeta || { id: modelId }, AI_PROVIDERS[providerId]);
    const kind = category === "chat" ? "llm" : category;
    if (!TESTABLE_KINDS.has(kind)) return;

    const isFree = isFreeModel(pricing, alias, providerId, modelId, modelMeta);
    if (settings.onlyFree && !isFree) return;
    // Media probes are the expensive ones; default to models we know are free
    // unless the user explicitly turns that guard off.
    if (kind !== "llm" && settings.freeOnlyMedia && !isFree) return;

    out.set(fullModel, {
      model: fullModel,
      kind,
      providerId,
      providerAlias: alias,
      modelId,
      name: name || modelId,
      isFree,
      wasDisabled,
    });
  };

  for (const pid of Object.keys(AI_PROVIDERS)) {
    if (!eligibleProvider(pid)) continue;
    const alias = getProviderAlias(pid) || pid;
    for (const model of PROVIDER_MODELS[alias] || PROVIDER_MODELS[pid] || []) {
      consider(pid, model.id, model.name, model);
    }
  }
  for (const model of customModels || []) {
    if (!model?.id) continue;
    const pid = Object.keys(AI_PROVIDERS).find((id) => (getProviderAlias(id) || id) === model.providerAlias)
      || model.providerAlias;
    consider(pid, model.id, model.name, model);
  }
  for (const record of Object.values(synced || {})) {
    if (!record || !record.id || record.stale) continue;
    const storageAlias = record.storageAlias || record.providerAlias;
    if (!storageAlias) continue;
    const pid = Object.keys(AI_PROVIDERS).find((id) => (getProviderAlias(id) || id) === storageAlias)
      || storageAlias;
    consider(pid, record.id, record.name, record);
  }
  for (const [aliasName, fullModel] of Object.entries(modelAliases || {})) {
    if (typeof fullModel !== "string" || !fullModel.includes("/")) continue;
    const { alias, id } = splitModelRef(fullModel);
    if (!id) continue;
    if (out.has(fullModel)) continue;
    const pid = Object.keys(AI_PROVIDERS).find((key) => (getProviderAlias(key) || key) === alias) || alias;
    consider(pid, id, aliasName, { id });
  }

  return [...out.values()].sort((a, b) => a.model.localeCompare(b.model));
}

// ── outcome application ──────────────────────────────────────

function disabledKeySet(disabledMap) {
  const set = new Set();
  for (const [key, ids] of Object.entries(disabledMap || {})) {
    if (!Array.isArray(ids)) continue;
    for (const id of ids) set.add(`${key}/${id}`);
  }
  return set;
}

function addToGroup(groups, key, id) {
  if (!key || !id) return;
  if (!groups.has(key)) groups.set(key, new Set());
  groups.get(key).add(id);
}

async function applyAutoTestOutcome({ settings, report, job, disabledBefore, startedAt, trigger }) {
  const disabledAfter = await getDisabledModels().catch(() => ({}));
  const beforeSet = disabledKeySet(disabledBefore);
  const afterSet = disabledKeySet(disabledAfter);
  const streaks = { ...(settings.failureStreaks || {}) };
  const toDisable = new Map();
  const toEnable = new Map();

  // Circuit breaker: if a provider answered nothing at all and at least one
  // connection reported auth/network trouble, its failures are configuration,
  // not model verdicts — no model of that provider is disabled this run.
  const providerStats = new Map();
  for (const result of job.results || []) {
    const alias = result.providerAlias || splitModelRef(result.modelId).alias;
    if (!alias) continue;
    if (!providerStats.has(alias)) providerStats.set(alias, { passed: 0, fatal: 0 });
    const stat = providerStats.get(alias);
    if (result.status === "passed") stat.passed += 1;
    if (result.errorCode === "auth" || result.errorCode === "billing" || result.errorCode === "network") stat.fatal += 1;
  }
  const circuitBroken = new Set(
    [...providerStats.entries()]
      .filter(([, stat]) => stat.passed === 0 && stat.fatal > 0)
      .map(([alias]) => alias),
  );

  // A cancelled run saw only part of the catalog: record it, mutate nothing.
  const cancelled = job.status === "cancelled";

  for (const result of job.results || []) {
    const fullModel = result.modelId;
    const { alias, id } = splitModelRef(fullModel);
    if (!alias || !id) continue;
    const providerId = ALIAS_TO_ID[alias] || alias;
    const streakKey = `${fullModel}::${result.kind || "llm"}`;

    if (result.status === "passed") {
      delete streaks[streakKey];
      if (!cancelled && settings.testDisabled) {
        const stillDisabled = afterSet.has(`${alias}/${id}`) || afterSet.has(`${providerId}/${id}`);
        const wasDisabled = beforeSet.has(`${alias}/${id}`) || beforeSet.has(`${providerId}/${id}`);
        // Only re-enable a model that was already disabled before the run and
        // is still disabled now: a manual disable made during the run wins.
        if (stillDisabled && wasDisabled) {
          addToGroup(toEnable, alias, id);
          if (providerId !== alias) addToGroup(toEnable, providerId, id);
        }
      }
      continue;
    }

    const transient = NEVER_DISABLE_STATUSES.has(result.status)
      || NEVER_DISABLE_CODES.has(result.errorCode);
    // A transient result breaks the consecutive-failure chain: neither a pass
    // nor a real failure, so it must not contribute a strike.
    if (transient || circuitBroken.has(alias) || !settings.disableFailed || cancelled) {
      delete streaks[streakKey];
      continue;
    }

    const next = (streaks[streakKey] || 0) + 1;
    streaks[streakKey] = Math.min(1000, next);
    if (next < settings.disableAfterFailures) continue;

    const alreadyDisabled = afterSet.has(`${alias}/${id}`) || afterSet.has(`${providerId}/${id}`);
    if (alreadyDisabled) continue;
    addToGroup(toDisable, alias, id);
  }

  let disabledCount = 0;
  let reEnabledCount = 0;
  for (const [providerKey, ids] of toDisable) {
    const list = [...ids];
    if (list.length === 0) continue;
    await disableModels(providerKey, list);
    disabledCount += list.length;
  }
  for (const [providerKey, ids] of toEnable) {
    const list = [...ids];
    if (list.length === 0) continue;
    await enableModels(providerKey, list);
    reEnabledCount += list.length;
  }

  // Retain streaks only for models this run actually exercised (plus the ones
  // still climbing toward the threshold); stale entries for removed models
  // would otherwise live forever.
  const runKeys = new Set((job.results || []).map((result) => `${result.modelId}::${result.kind || "llm"}`));
  for (const key of Object.keys(streaks)) {
    if (!runKeys.has(key)) delete streaks[key];
  }

  const lastRun = {
    startedAt,
    finishedAt: new Date().toISOString(),
    trigger,
    jobId: job.id,
    status: cancelled ? "cancelled" : "completed",
    total: report?.total ?? 0,
    passed: report?.workingCount ?? 0,
    failed: report?.failedCount ?? 0,
    timeout: report?.timeoutCount ?? 0,
    notConfigured: report?.notConfiguredCount ?? 0,
    notApplicable: report?.notApplicableCount ?? 0,
    disabled: disabledCount,
    reEnabled: reEnabledCount,
    circuitBrokenProviders: [...circuitBroken],
  };
  await updateAutoTestSettings({
    failureStreaks: streaks,
    lastRun,
    ...(settings.enabled
      ? { nextRunAt: computeNextRunAt(settings.runAt, settings.timezone) }
      : {}),
  });
}

// ── run control ──────────────────────────────────────────────

// In-memory identity of the job this module started, so "Cancel" in the sheet
// never stops a batch the user started by hand.
let autoJobId = null;

export function getAutoTestJobId() {
  return autoJobId;
}

export async function cancelAutoTestRun() {
  if (!autoJobId) return false;
  const active = await getActiveTestJob();
  if (!active || active.id !== autoJobId) {
    autoJobId = null;
    return false;
  }
  cancelTestJob(active.id);
  return true;
}

export async function runAutoTest({ trigger = "manual" } = {}) {
  const settings = await getAutoTestSettings();
  if (trigger === "schedule" && !settings.enabled) {
    return { started: false, reason: "Auto test is disabled" };
  }
  if (autoJobId) return { started: false, reason: "An auto-test run is already active" };

  const active = await getActiveTestJob();
  if (active) return { started: false, reason: "A model test batch is already active" };

  const models = await collectAutoTestModels(settings);
  if (models.length === 0) {
    const now = new Date().toISOString();
    await updateAutoTestSettings({
      lastRun: { startedAt: now, finishedAt: now, trigger, status: "empty", total: 0 },
    });
    return { started: false, reason: "No testable models matched the auto-test settings" };
  }

  const disabledBefore = await getDisabledModels().catch(() => ({}));
  const startedAt = new Date().toISOString();
  // Anchor the next occurrence at run start so a long run cannot immediately
  // re-trigger the scheduler when it finishes after the next slot.
  const nextRunAt = settings.enabled
    ? computeNextRunAt(settings.runAt, settings.timezone)
    : null;
  await updateAutoTestSettings({
    lastRun: { startedAt, trigger, status: "running", total: models.length },
    ...(nextRunAt ? { nextRunAt } : {}),
  });

  try {
    const job = await createTestJob({
      models,
      concurrency: settings.concurrency,
      timeoutMs: null,
      onFinish: (report, finishedJob) => applyAutoTestOutcome({
        settings,
        report,
        job: finishedJob,
        disabledBefore,
        startedAt,
        trigger,
      }),
    });
    // A tiny catalog can finish before createTestJob resolves; don't leave a
    // stale id that would make the next manual run look concurrent.
    autoJobId = job.finishedAt ? null : job.id;
    if (autoJobId) {
      // Stamp the id only while the run is still in progress; a job that
      // already finished has written its own final lastRun record.
      const latest = await getAutoTestSettings();
      if (latest.lastRun?.status === "running" && latest.lastRun?.startedAt === startedAt) {
        await updateAutoTestSettings({ lastRun: { ...latest.lastRun, jobId: job.id } });
      } else if (job.finishedAt) {
        autoJobId = null;
      }
    }
    return { started: true, jobId: job.id, total: job.results.length, nextRunAt };
  } catch (error) {
    autoJobId = null;
    const message = error?.message || String(error);
    await updateAutoTestSettings({
      lastRun: {
        startedAt,
        finishedAt: new Date().toISOString(),
        trigger,
        status: "failed",
        error: message,
      },
    }).catch(() => {});
    if (error?.statusCode === 409) {
      return { started: false, reason: "A model test batch is already active" };
    }
    throw error;
  }
}

export async function getAutoTestStatus() {
  const settings = await getAutoTestSettings();
  const active = await getActiveTestJob();
  const activeJob = active && active.id === autoJobId
    ? {
      jobId: active.id,
      status: active.status,
      startedAt: active.startedAt,
      total: active.results.length,
      summary: active.summary,
    }
    : null;
  return {
    settings: publicAutoTestSettings(settings),
    activeJob,
    failureStreakCount: Object.keys(settings.failureStreaks || {}).length,
  };
}

// ── scheduler ────────────────────────────────────────────────

const g = global.__autoTestScheduler ??= {
  started: false,
  timer: null,
  ticking: false,
};

async function autoTestTick() {
  if (g.ticking) return;
  g.ticking = true;
  try {
    const active = await getActiveTestJob();
    if (active) {
      // Enforce the run-length budget for a job this module started.
      if (autoJobId && active.id === autoJobId) {
        const settings = await getAutoTestSettings();
        const elapsed = Date.now() - (active.startedAt || Date.now());
        if (settings.maxRunMinutes > 0 && elapsed > settings.maxRunMinutes * 60 * 1000) {
          console.log("[auto-test] run exceeded maxRunMinutes, cancelling");
          cancelTestJob(active.id);
        }
      }
      return;
    }
    if (autoJobId) autoJobId = null;

    const settings = await getAutoTestSettings();
    if (!settings.enabled) return;
    const nextMs = settings.nextRunAt ? Date.parse(settings.nextRunAt) : NaN;
    if (!Number.isFinite(nextMs)) {
      // Enabled without an anchor (first boot after enabling): schedule the
      // next occurrence without running immediately.
      await updateAutoTestSettings({
        nextRunAt: computeNextRunAt(settings.runAt, settings.timezone),
      });
      return;
    }
    if (Date.now() < nextMs) return;
    await runAutoTest({ trigger: "schedule" });
  } catch (error) {
    console.error("[auto-test] scheduler tick failed:", error?.message || error);
  } finally {
    g.ticking = false;
  }
}

export function startAutoTestScheduler() {
  if (g.started) return;
  g.started = true;
  g.timer = setInterval(() => { void autoTestTick(); }, TICK_INTERVAL_MS);
  g.timer.unref?.();
  void autoTestTick();
}

export function stopAutoTestScheduler() {
  if (g.timer) clearInterval(g.timer);
  g.timer = null;
  g.started = false;
}
