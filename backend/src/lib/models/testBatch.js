import { EventEmitter } from "node:events";
import { randomUUID } from "node:crypto";
import { pingModelByKind } from "../../routes/models/test/ping.js";
import { saveModelTestResult } from "./modelTestRepo.js";
import { makeKv } from "../db/helpers/kvStore.js";

export const DEFAULT_CONCURRENCY = 6;
export const MIN_CONCURRENCY = 1;
export const MAX_CONCURRENCY = 10;
export const DEFAULT_TIMEOUT_MS = 15000;
export const MIN_TIMEOUT_MS = 5000;
export const MAX_TIMEOUT_MS = 120000;
export const MAX_MODELS_PER_JOB = 20000;
export const JOB_TTL_MS = 30 * 60 * 1000;

// Per-model transitions are coalesced into one SSE event per window; control
// actions and completion always flush immediately.
const UPDATE_INTERVAL_MS = 120;
const RECENT_RESULTS_LIMIT = 50;

const SECRET_PATTERNS = [
  /sk-[A-Za-z0-9-_]{8,}/g,
  /Bearer\s+[A-Za-z0-9\-._~+/=]{8,}/gi,
  /(api[_-]?key|apikey|token|secret|password|cookie)\s*[:=]\s*['"]?[^'"\s,}]{4,}/gi,
];

export function sanitizeErrorMessage(message) {
  if (!message) return "";
  let out = String(message).slice(0, 240);
  for (const pattern of SECRET_PATTERNS) out = out.replace(pattern, "[redacted]");
  return out;
}

// Verdict codes that must never cost a model its place in the catalog. A
// provider connection problem is not a model problem.
export const NEVER_DISABLE_CODES = Object.freeze(new Set([
  "timeout",
  "rate_limited",
  "network",
  "not_configured",
  "not_applicable",
  "auth",
  "billing",
  "probe_mismatch",
]));

// Codes whose failure is caused by the provider connection rather than the
// model itself. Only account-level auth failure drains a provider; billing on a
// paid model must NOT skip free models on the same provider (e.g. OpenRouter).
const DEAD_PROVIDER_CODES = new Set(["auth"]);

const PARAMETER_WORDS = /(size|voice|duration|prompt|input|unsupported parameter|invalid parameter|required field|response_format|max_tokens|temperature|aspect|dimension)/i;

/**
 * Ordered error classification. Each row is intentional: the first match wins.
 * `auth` and `billing` are connection-level facts, never model verdicts.
 * `probe_mismatch` means our probe payload did not fit the provider — it says
 * nothing bad about the model.
 */
export function classifyTestError({ status, error }) {
  const msg = String(error || "").toLowerCase();

  // 1. timeout
  if (msg.includes("timeout") || msg.includes("timed out") || msg.includes("aborted") || msg.includes("timeouterror")) {
    return "timeout";
  }

  // 2. network / transport
  if (msg.includes("econnrefused") || msg.includes("econnreset") || msg.includes("etimedout")
    || msg.includes("enotfound") || msg.includes("econn") || msg.includes("socket")
    || msg.includes("fetch failed") || msg.includes("network") || msg.includes("dns")) {
    return "network";
  }

  // 3. billing / plan / free-tier quota (checked before 403 auth so 403 paid_models_require_credits is billing)
  if (status === 402
    || msg.includes("insufficient") || msg.includes("no credits") || msg.includes("credit")
    || msg.includes("quota exceeded") || msg.includes("billing") || msg.includes("payment required")
    || msg.includes("paid_models_require") || msg.includes("paid model")
    || msg.includes("free tier") || msg.includes("freetier") || msg.includes("plan required")
    || msg.includes("subscription required") || msg.includes("upgrade")) {
    return "billing";
  }

  // 4. missing configuration / no connection (checked before 404/403)
  if (msg.includes("no active credentials") || msg.includes("no credentials")
    || msg.includes("missing api key") || msg.includes("api key not set")
    || msg.includes("not configured") || msg.includes("no connection")
    || msg.includes("credentials not found")) {
    return "not_configured";
  }

  // 5. authentication (account-level non-retriable; never disables a model)
  if (status === 401
    || msg.includes("invalid api key") || msg.includes("unauthenticated")
    || msg.includes("bad-credentials") || msg.includes("authentication")
    || msg.includes("unauthorized")
    || (status === 403 && !msg.includes("disabled") && !msg.includes("model"))) {
    return "auth";
  }

  // 6. rate limiting
  if (status === 429 || msg.includes("rate limit") || msg.includes("too many requests")) {
    return "rate_limited";
  }

  // 7. a 404 that names the model means the id is gone/renamed upstream.
  if (status === 404 && msg.includes("model")) return "deprecated";

  // 8. any other 404
  if (status === 404 || msg.includes("not found") || msg.includes("no such model") || msg.includes("unknown model")) {
    return "not_found";
  }

  // 9. 400/422 naming a request parameter: our probe payload is wrong for this
  // provider, not the model. Never retried, never disables, never a failure.
  if ((status === 400 || status === 422) && PARAMETER_WORDS.test(msg)) {
    return "probe_mismatch";
  }

  // 10. provider does not offer this kind/route — the model exists.
  if (msg.includes("does not support") || msg.includes("not supported")
    || msg.includes("unsupported model") || msg.includes("unsupported type")
    || msg.includes("unsupported route") || msg.includes("not_applicable")
    // Phase B3: STT providers reject the probe tone as "silence"/"no speech".
    // That is a probe-audio limitation, not a broken model.
    || msg.includes("no speech") || msg.includes("empty audio") || msg.includes("silence")
    || msg.includes("unsupported audio") || msg.includes("invalid audio")) {
    return "not_applicable";
  }

  // 11. other HTTP errors
  if (status && status >= 400) return "provider";

  // 12. unknown
  return "unknown";
}

// Retried once on a second attempt with a trivial prompt. Transient/ambiguous
// verdicts qualify; auth, billing, quota, configuration and not-applicable do
// not — retrying those only spends money or burns a quota-limited account.
export function isRetriableCode(code) {
  return code === "timeout" || code === "network"
    || code === "provider" || code === "unknown";
}

export function normalizeModels(input) {
  const seen = new Set();
  const out = [];
  if (!Array.isArray(input)) return out;
  for (const entry of input) {
    const model = typeof entry === "string" ? entry : entry?.model;
    if (typeof model !== "string") continue;
    const trimmed = model.trim().slice(0, 200);
    if (!trimmed || seen.has(trimmed)) continue;
    seen.add(trimmed);
    const kind = typeof entry?.kind === "string" ? entry.kind.trim().slice(0, 32) || "llm" : "llm";
    out.push({ model: trimmed, kind });
  }
  return out;
}

export function clampConcurrency(value) {
  const n = Number(value);
  if (!Number.isFinite(n)) return DEFAULT_CONCURRENCY;
  return Math.min(MAX_CONCURRENCY, Math.max(MIN_CONCURRENCY, Math.floor(n)));
}

export function clampTimeoutMs(value) {
  const n = Number(value);
  if (!Number.isFinite(n)) return DEFAULT_TIMEOUT_MS;
  return Math.min(MAX_TIMEOUT_MS, Math.max(MIN_TIMEOUT_MS, Math.floor(n)));
}

function emptyCounters() {
  return {
    total: 0,
    pending: 0,
    testing: 0,
    passed: 0,
    failed: 0,
    skipped: 0,
    cancelled: 0,
    timeout: 0,
    notApplicable: 0,
    // Not a model verdict: the provider had no usable connection, so the
    // model was never actually tested. Grey in the UI, never auto-hidden.
    notConfigured: 0,
    // Model id rejected as unknown upstream — amber; still counts as failed.
    deprecated: 0,
  };
}

export function summarizeResults(results) {
  const counters = emptyCounters();
  counters.total = results.length;
  for (const r of results) {
    if (r.status === "passed") counters.passed += 1;
    else if (r.status === "failed") counters.failed += 1;
    else if (r.status === "timeout") { counters.timeout += 1; counters.failed += 1; }
    else if (r.status === "not_applicable") counters.notApplicable += 1;
    else if (r.status === "not_configured") counters.notConfigured += 1;
    else if (r.status === "deprecated") { counters.deprecated += 1; counters.failed += 1; }
    else if (r.status === "skipped") counters.skipped += 1;
    else if (r.status === "cancelled") counters.cancelled += 1;
    else if (r.status === "testing") counters.testing += 1;
    else counters.pending += 1;
  }
  return counters;
}

function addToCounter(counters, status, delta) {
  if (status === "passed") counters.passed += delta;
  else if (status === "failed") counters.failed += delta;
  else if (status === "timeout") { counters.timeout += delta; counters.failed += delta; }
  else if (status === "not_applicable") counters.notApplicable += delta;
  else if (status === "not_configured") counters.notConfigured += delta;
  else if (status === "deprecated") { counters.deprecated += delta; counters.failed += delta; }
  else if (status === "skipped") counters.skipped += delta;
  else if (status === "cancelled") counters.cancelled += delta;
  else if (status === "testing") counters.testing += delta;
  else counters.pending += delta;
}

const jobs = new Map();
const persistence = makeKv("modelTestBatch");
const jobResultStore = makeKv("modelTestBatchResults");
let restorePromise = null;
// Serializes cross-job cleanup (checkpoint + result rows) so a finishing job
// can never wipe the results of the job that replaced it.
let cleanupChain = Promise.resolve();

function enqueueCleanup(task) {
  cleanupChain = cleanupChain.catch(() => {}).then(task).catch((error) => {
    console.error("[test-batch] cleanup failed:", error?.message || error);
  });
  return cleanupChain;
}

function providerKey(model) {
  const slash = model.indexOf("/");
  return slash > 0 ? model.slice(0, slash).toLowerCase() : "__unscoped__";
}

function serializeJob(job) {
  return {
    id: job.id,
    status: job.status,
    concurrency: job.concurrency,
    timeoutMs: job.timeoutMs,
    entries: job.entries,
    createdAt: job.createdAt,
    startedAt: job.startedAt,
    finishedAt: job.finishedAt,
    paused: job.paused,
    stopping: job.stopping,
    report: job.report,
  };
}

// Self-healing write chain: one failed checkpoint must not block later writes,
// and writes stay ordered so the final clear cannot be overtaken.
function persistJob(job) {
  job.persistChain = job.persistChain
    .catch(() => {})
    .then(() => persistence.set("activeJob", serializeJob(job)))
    .catch((error) => {
      console.error("[test-batch] checkpoint failed:", error?.message || error);
    });
  return job.persistChain;
}

function clearActiveCheckpoint(job) {
  job.persistChain = job.persistChain
    .catch(() => {})
    .then(() => persistence.set("activeJob", null))
    .catch((error) => {
      console.error("[test-batch] checkpoint clear failed:", error?.message || error);
    });
  return job.persistChain;
}

function wakeJob(job) {
  for (const wake of job.waiters) wake();
  job.waiters.clear();
}

function waitForJobChange(job) {
  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      job.waiters.delete(wake);
      resolve();
    }, 1000);
    const wake = () => {
      clearTimeout(timer);
      resolve();
    };
    job.waiters.add(wake);
  });
}

function emitSnapshot(job) {
  job.emitter.emit("update", jobSnapshot(job));
}

function publishUpdate(job) {
  if (job.updateTimer) return;
  job.updateTimer = setTimeout(() => {
    job.updateTimer = null;
    emitSnapshot(job);
  }, UPDATE_INTERVAL_MS);
  job.updateTimer.unref?.();
}

function flushUpdate(job) {
  if (job.updateTimer) {
    clearTimeout(job.updateTimer);
    job.updateTimer = null;
  }
  emitSnapshot(job);
}

function buildReport(job) {
  const perProvider = new Map();
  const errors = new Map();
  const failedModels = [];
  const timeoutModels = [];
  const deprecatedModels = [];
  const skippedByReason = { needsConnection: 0, deadProvider: 0, probeMismatch: 0, notApplicable: 0 };
  let workingCount = 0;
  let failedCount = 0;
  let timeoutCount = 0;
  let notApplicableCount = 0;
  let notConfiguredCount = 0;
  let deprecatedCount = 0;

  for (const result of job.results) {
    const provider = providerKey(result.modelId);
    let summary = perProvider.get(provider);
    if (!summary) {
      summary = { provider, passed: 0, failed: 0, timeout: 0, notApplicable: 0, notConfigured: 0, deprecated: 0 };
      perProvider.set(provider, summary);
    }

    // Honest skip accounting: a row can be "not_configured" because the run
    // drained a dead provider, because the account cannot pay, or because no
    // connection exists — those are different problems for the operator.
    const reason = result.skipReason || skipReasonForCode(result.errorCode, null);
    if (reason) skippedByReason[reason] = (skippedByReason[reason] || 0) + 1;

    if (result.status === "passed") {
      summary.passed += 1;
      workingCount += 1;
      continue;
    }
    if (result.status === "not_applicable") {
      summary.notApplicable += 1;
      notApplicableCount += 1;
      continue;
    }
    if (result.status === "not_configured") {
      summary.notConfigured += 1;
      notConfiguredCount += 1;
      continue;
    }
    if (result.status !== "failed" && result.status !== "timeout" && result.status !== "deprecated") continue;

    if (result.status === "timeout") {
      summary.timeout += 1;
      timeoutCount += 1;
      timeoutModels.push(result.modelId);
    } else if (result.status === "deprecated") {
      summary.deprecated += 1;
      summary.failed += 1;
      deprecatedCount += 1;
      failedCount += 1;
      deprecatedModels.push(result.modelId);
      failedModels.push(result.modelId);
    } else {
      summary.failed += 1;
      failedCount += 1;
      failedModels.push(result.modelId);
    }

    let category = "Other";
    if (result.errorCode === "timeout" || result.status === "timeout") category = "Timeout";
    else if (result.errorCode === "deprecated" || result.status === "deprecated") category = "404 Deprecated";
    else if (result.statusCode === 401) category = "401 Auth";
    else if (result.statusCode === 403) category = "403 Restricted";
    else if (result.statusCode === 429) category = "429 Quota";
    else if (result.statusCode === 404) category = "404 Unsupported";
    else if (result.errorCode === "network") category = "Network";
    else if (result.errorCode === "not_configured") category = "Not configured";
    else if (result.errorCode === "billing") category = "Billing / plan";
    else if (result.errorCode === "probe_mismatch") category = "Probe mismatch";
    else if (result.errorCode === "auth") category = "Auth";
    errors.set(category, (errors.get(category) || 0) + 1);
  }

  const errorCategories = [...errors.entries()]
    .map(([category, count]) => ({ category, count }))
    .sort((a, b) => b.count - a.count);

  return {
    startedAt: job.createdAt,
    finishedAt: new Date(job.finishedAt).toISOString(),
    durationMs: Math.max(0, job.finishedAt - job.startedAt),
    total: job.results.length,
    workingCount,
    failedCount,
    timeoutCount,
    notApplicableCount,
    notConfiguredCount,
    deprecatedCount,
    skippedByReason,
    stopped: job.stopping,
    providers: [...perProvider.values()].sort((a, b) => a.provider.localeCompare(b.provider)),
    errorCategories,
    failedModels,
    timeoutModels,
    deprecatedModels,
  };
}

function sweepExpiredJobs() {
  const now = Date.now();
  for (const [id, job] of jobs) {
    if (!job.finishedAt || job.finalizing) continue;
    if (now - job.finishedAt <= JOB_TTL_MS) continue;
    if (job.updateTimer) clearTimeout(job.updateTimer);
    job.updateTimer = null;
    job.emitter.removeAllListeners();
    jobs.delete(id);
  }
}

export function getJob(jobId) {
  sweepExpiredJobs();
  return jobs.get(jobId) || null;
}

export function jobSnapshot(job) {
  const terminal = job.status === "done" || job.status === "cancelled";
  return {
    jobId: job.id,
    status: job.status,
    concurrency: job.concurrency,
    timeoutMs: job.timeoutMs,
    createdAt: job.createdAt,
    startedAt: job.startedAt,
    finishedAt: job.finishedAt,
    elapsedMs: (job.finishedAt || Date.now()) - job.startedAt,
    current: job.testingModels.size > 0 ? job.testingModels.values().next().value : null,
    activeModels: [...job.testingModels],
    summary: { ...(job.summary || summarizeResults(job.results)) },
    latestResult: job.latestResult || null,
    recentResults: [...(job.recentResults || [])],
    results: terminal ? job.results : undefined,
    report: job.report || null,
  };
}

function statusForErrorCode(code) {
  if (code === "timeout") return "timeout";
  // probe_mismatch: our payload was wrong for this provider. Honest skip,
  // never a model failure. billing: the account cannot pay, which says
  // nothing about the model either.
  if (code === "not_applicable" || code === "probe_mismatch") return "not_applicable";
  if (code === "not_configured" || code === "billing") return "not_configured";
  if (code === "deprecated") return "deprecated";
  return "failed";
}

// Why a row was not actually a model verdict. Surfaced in the report so the
// UI can say "needs connection" instead of red "failed".
function skipReasonForCode(code, explicit) {
  if (explicit) return explicit;
  if (code === "probe_mismatch") return "probeMismatch";
  if (code === "not_applicable") return "notApplicable";
  if (code === "auth" || code === "billing" || code === "not_configured") return "needsConnection";
  return null;
}

function providerAliasOf(model) {
  const slash = String(model || "").indexOf("/");
  return slash > 0 ? model.slice(0, slash) : null;
}

function toResultRecord(entry, status, outcome, code) {
  const passed = status === "passed";
  return {
    modelId: entry.model,
    providerAlias: providerAliasOf(entry.model),
    kind: entry.kind,
    status,
    latencyMs: outcome?.latencyMs ?? null,
    statusCode: outcome?.status ?? null,
    errorCode: passed ? null : (code || "unknown"),
    errorMessage: passed ? null : sanitizeErrorMessage(outcome?.error),
    // Which connection actually served the probe, and which upstream model it
    // hit — so a failure names the exact account, not just the provider.
    connectionId: outcome?.connectionId ?? null,
    connectionName: outcome?.connectionName ?? null,
    upstreamModel: outcome?.upstreamModel ?? null,
    attemptCount: outcome?.attemptCount ?? 1,
    // One short sentence explaining the verdict (e.g. image size variant
    // used), so the UI never shows a bare red cross without evidence.
    verdictNote: outcome?.verdictNote ?? null,
    // Which metadata fields the probe itself confirmed (Phase A5).
    metadataSources: outcome?.metadataSources ?? null,
    skipReason: passed ? null : skipReasonForCode(code || "unknown"),
    testedAt: new Date().toISOString(),
  };
}

// Applies a result patch and keeps the O(1) maps/counters in sync.
function applyResult(job, record, patch) {
  const previousStatus = record.status;
  Object.assign(record, patch);
  const nextStatus = record.status;
  if (nextStatus !== previousStatus) {
    addToCounter(job.summary, previousStatus, -1);
    addToCounter(job.summary, nextStatus, 1);
    if (nextStatus === "testing") job.testingModels.add(record.modelId);
    else job.testingModels.delete(record.modelId);
  }
  return previousStatus;
}

function rememberResult(job, record) {
  job.latestResult = { ...record };
  const copy = { ...record };
  job.recentResults.push(copy);
  if (job.recentResults.length > RECENT_RESULTS_LIMIT) job.recentResults.shift();
}

async function runPingWithRetry({ pingFn, model, kind, timeoutMs }) {
  const attempts = [];
  let lastCode = null;
  for (let attempt = 0; attempt < 2; attempt += 1) {
    // Give a timed-out chat probe extra headroom on its retry so reasoning or
    // OAuth-refreshing models have time to finish without slowing fast checks.
    const effectiveTimeoutMs = attempt === 1 && lastCode === "timeout" && !timeoutMs && (kind === "llm" || kind === "chat")
      ? 25000
      : timeoutMs;
    const outcome = await pingFn(model, kind, effectiveTimeoutMs, attempt);
    attempts.push(outcome);
    const code = classifyTestError(outcome);
    lastCode = code;
    if (outcome.ok) {
      return { ok: true, outcome: { ...outcome, attemptCount: attempts.length }, code: null };
    }
    if (attempt === 0 && isRetriableCode(code)) continue;
    return { ok: false, outcome: { ...outcome, attemptCount: attempts.length }, code };
  }
  const last = attempts[attempts.length - 1];
  return { ok: false, outcome: { ...last, attemptCount: attempts.length }, code: "unknown" };
}

async function runOneModel(job, entry) {
  const record = job.resultsByModel.get(entry.model);
  if (!record) return;
  applyResult(job, record, { status: "testing" });
  publishUpdate(job);

  let finalRecord;
  try {
    const { ok, outcome, code } = await runPingWithRetry({
      pingFn: job.pingFn,
      model: entry.model,
      kind: entry.kind,
      timeoutMs: job.timeoutMs,
    });
    finalRecord = ok
      ? toResultRecord(entry, "passed", outcome, null)
      : toResultRecord(entry, statusForErrorCode(code), outcome, code);
  } catch (err) {
    const message = err?.message || String(err);
    const code = classifyTestError({ status: err?.status || null, error: message });
    finalRecord = toResultRecord(entry, statusForErrorCode(code), {
      error: message,
      status: err?.status || null,
    }, code);
  }

  applyResult(job, record, finalRecord);
  rememberResult(job, record);
  await job.persistFn(entry.model, record);
  await jobResultStore.set(`${job.id}:${entry.model}`, record);
  publishUpdate(job);

  // One auth/billing failure condemns the whole provider for this run: every
  // remaining model is written as a non-verdict without a network call.
  await drainDeadProvider(job, entry);
}

async function writeDrainedRows(job, queued) {
  const testedAt = new Date().toISOString();
  for (const pendingEntry of queued) {
    const pendingRecord = job.resultsByModel.get(pendingEntry.model);
    if (!pendingRecord || pendingRecord.status !== "pending") continue;
    const row = {
      ...toResultRecord(pendingEntry, "not_configured", null, "not_configured"),
      errorMessage: "Provider connection failed earlier in this run",
      skipReason: "deadProvider",
      attemptCount: 0,
      testedAt,
    };
    applyResult(job, pendingRecord, row);
    await job.persistFn(pendingEntry.model, pendingRecord);
    await jobResultStore.set(`${job.id}:${pendingEntry.model}`, pendingRecord);
  }
  publishUpdate(job);
}

async function drainDeadProvider(job, entry) {
  const code = job.resultsByModel.get(entry.model)?.errorCode;
  if (!DEAD_PROVIDER_CODES.has(code)) return;
  const alias = providerKey(entry.model);
  if (job.deadProviders.has(alias)) return;
  job.deadProviders.add(alias);

  const queued = job.queue.filter((pending) => providerKey(pending.model) === alias);
  if (queued.length === 0) return;
  job.queue = job.queue.filter((pending) => providerKey(pending.model) !== alias);
  await writeDrainedRows(job, queued);
}

async function finalizeJob(job, status) {
  if (job.finalizing || job.finishedAt) return;
  job.finalizing = true;
  job.finishedAt = Date.now();
  job.status = status;
  job.report = buildReport(job);

  // Enqueue cleanup before notifying so a replacement job waits for it.
  const cleanupPromise = enqueueCleanup(async () => {
    try {
      await persistence.set("lastModelTestReport", job.report);
    } catch (error) {
      console.error("[test-batch] report persistence failed:", error?.message || error);
    }
    await clearActiveCheckpoint(job);
    await jobResultStore.clear();
  });

  if (job.updateTimer) {
    clearTimeout(job.updateTimer);
    job.updateTimer = null;
  }
  const snapshot = jobSnapshot(job);
  job.emitter.emit("update", snapshot);
  job.emitter.emit("done", snapshot);

  try {
    await cleanupPromise;
  } finally {
    job.finalizing = false;
  }

  // Post-run hook (auto-test applies its enable/disable rules here). It runs
  // after cleanup and never changes the job's own status or snapshot.
  if (typeof job.onFinish === "function") {
    try {
      await job.onFinish(job.report, job);
    } catch (error) {
      console.error("[test-batch] onFinish failed:", error?.message || error);
    }
  }
}

async function runScheduler(job) {
  if (job.schedulerRunning) return;
  job.schedulerRunning = true;
  try {
    while (true) {
      if (job.stopping) {
        if (job.activeTasks.size === 0) break;
        await Promise.race(job.activeTasks);
        continue;
      }
      if (job.paused) {
        if (job.activeTasks.size > 0) {
          await Promise.race(job.activeTasks);
          continue;
        }
        if (job.status !== "paused") {
          job.status = "paused";
          await persistJob(job);
          flushUpdate(job);
        }
        await waitForJobChange(job);
        continue;
      }

      while (job.activeTasks.size < job.concurrency && job.queue.length > 0) {
        const index = job.queue.findIndex((entry) => {
          const key = providerKey(entry.model);
          return !job.deadProviders.has(key) && (job.providerCounts.get(key) || 0) < 2;
        });
        if (index < 0) {
          // Queue only holds dead-provider rows (e.g. restored checkpoint):
          // write them now instead of spinning forever.
          const dead = job.queue.filter((pending) => job.deadProviders.has(providerKey(pending.model)));
          if (dead.length > 0) {
            job.queue = job.queue.filter((pending) => !job.deadProviders.has(providerKey(pending.model)));
            await writeDrainedRows(job, dead);
            continue;
          }
          break;
        }
        const [entry] = job.queue.splice(index, 1);
        const key = providerKey(entry.model);
        job.providerCounts.set(key, (job.providerCounts.get(key) || 0) + 1);
        let task;
        task = runOneModel(job, entry)
          .catch(async (error) => {
            console.error("[test-batch] model test failed:", error?.message || error);
            const result = job.resultsByModel.get(entry.model);
            if (result?.status === "testing") {
              const code = classifyTestError({ error: error?.message || String(error) });
              applyResult(job, result, toResultRecord(entry, statusForErrorCode(code), {
                error: error?.message || String(error),
              }, code));
              rememberResult(job, result);
              await job.persistFn(entry.model, result);
              await jobResultStore.set(`${job.id}:${entry.model}`, result);
              publishUpdate(job);
              await drainDeadProvider(job, entry);
            }
          })
          .finally(() => {
            job.activeTasks.delete(task);
            const count = job.providerCounts.get(key) || 1;
            if (count <= 1) job.providerCounts.delete(key);
            else job.providerCounts.set(key, count - 1);
            wakeJob(job);
          });
        job.activeTasks.add(task);
      }

      if (job.queue.length === 0 && job.activeTasks.size === 0) break;
      if (job.activeTasks.size > 0) await Promise.race(job.activeTasks);
      else await waitForJobChange(job);
    }

    if (job.stopping) {
      const testedAt = new Date().toISOString();
      for (const result of job.results) {
        if (result.status === "pending" || result.status === "testing") {
          applyResult(job, result, { status: "cancelled", testedAt });
        }
      }
    }
    await finalizeJob(job, job.stopping ? "cancelled" : "done");
  } catch (error) {
    console.error("[test-batch] scheduler failed:", error?.message || error);
    await finalizeJob(job, "done");
  } finally {
    job.schedulerRunning = false;
  }
}

function attachRuntimeState(job, results) {
  job.results = results;
  job.resultsByModel = new Map(results.map((result) => [result.modelId, result]));
  job.testingModels = new Set(results.filter((result) => result.status === "testing").map((result) => result.modelId));
  job.summary = summarizeResults(results);
  job.recentResults = [];
  job.latestResult = null;
  job.updateTimer = null;
  job.finalizing = false;
  job.emitter = new EventEmitter();
  job.emitter.setMaxListeners(0);
  job.activeTasks = new Set();
  job.providerCounts = new Map();
  // Providers whose credentials failed an auth/billing check this run.
  job.deadProviders = new Set();
  job.waiters = new Set();
  job.persistChain = Promise.resolve();
  job.schedulerRunning = false;
  return job;
}

async function clearJobResults() {
  await jobResultStore.clear();
}

function isTerminal(job) {
  return job.status === "done" || job.status === "cancelled";
}

function isControllable(job) {
  return !!job && !job.finalizing && !isTerminal(job);
}

async function createJobFromCheckpoint(checkpoint) {
  const entries = checkpoint.entries || [];
  const storedResults = await jobResultStore.getAll();
  const results = entries.map((entry) => ({
    modelId: entry.model,
    providerAlias: providerAliasOf(entry.model),
    kind: entry.kind,
    status: "pending",
    latencyMs: null,
    statusCode: null,
    errorCode: null,
    errorMessage: null,
    connectionId: null,
    connectionName: null,
    upstreamModel: null,
    attemptCount: 0,
    testedAt: null,
    ...(storedResults[`${checkpoint.id}:${entry.model}`] || {}),
  }));
  const completedModels = new Set(results
    .filter((result) => result.status === "passed" || result.status === "failed" || result.status === "timeout"
      || result.status === "not_applicable" || result.status === "not_configured"
      || result.status === "deprecated")
    .map((result) => result.modelId));
  const queue = entries.filter((entry) => !completedModels.has(entry.model));
  const paused = checkpoint.status === "paused" || checkpoint.status === "pausing";
  const stopping = checkpoint.status === "stopping";

  const job = {
    id: checkpoint.id,
    status: stopping ? "stopping" : (paused ? "paused" : "running"),
    concurrency: checkpoint.concurrency,
    timeoutMs: checkpoint.timeoutMs ?? null,
    entries,
    queue,
    createdAt: checkpoint.createdAt,
    startedAt: checkpoint.startedAt,
    finishedAt: null,
    paused,
    stopping,
    report: null,
    pingFn: (model, kind, ms, attempt) => pingModelByKind(model, kind, undefined, ms, attempt),
    persistFn: saveModelTestResult,
  };
  return attachRuntimeState(job, results);
}

async function restoreActiveJob() {
  if (!restorePromise) {
    restorePromise = (async () => {
      const checkpoint = await persistence.get("activeJob");
      if (!checkpoint?.id || !Array.isArray(checkpoint.entries)) return;
      if (checkpoint.report || checkpoint.status === "done" || checkpoint.status === "cancelled") {
        await persistence.set("activeJob", null);
        await jobResultStore.clear();
        return;
      }
      const job = await createJobFromCheckpoint(checkpoint);
      jobs.set(job.id, job);
      void runScheduler(job);
    })().catch((error) => {
      restorePromise = null;
      throw error;
    });
  }
  await restorePromise;
}

export async function getActiveTestJob() {
  await restoreActiveJob();
  sweepExpiredJobs();
  let job = null;
  for (const item of jobs.values()) {
    if (!isTerminal(item) && !item.finalizing) job = item;
  }
  return job;
}

export async function getLastTestReportRecord() {
  return persistence.get("lastModelTestReport");
}

export async function createTestJob({ models, concurrency, timeoutMs, pingFn, persistFn, onFinish }) {
  const entries = normalizeModels(models);
  if (entries.length === 0) {
    throw Object.assign(new Error("At least one model is required"), { statusCode: 400 });
  }
  if (entries.length > MAX_MODELS_PER_JOB) {
    throw Object.assign(new Error(`Too many models (max ${MAX_MODELS_PER_JOB})`), { statusCode: 400 });
  }
  await restoreActiveJob();
  sweepExpiredJobs();
  const activeJob = [...jobs.values()].find((item) => !isTerminal(item) && !item.finalizing);
  if (activeJob) throw Object.assign(new Error("A model test batch is already active"), { statusCode: 409 });

  // Wait for the previous job's checkpoint/result cleanup before writing ours.
  await cleanupChain.catch(() => {});
  await clearJobResults();

  const job = {
    id: randomUUID(),
    status: "running",
    concurrency: clampConcurrency(concurrency),
    // No explicit job timeout → each model resolves its per-kind default
    // (video gets far longer than chat in the same job).
    timeoutMs: timeoutMs === undefined || timeoutMs === null ? null : clampTimeoutMs(timeoutMs),
    entries,
    queue: [...entries],
    createdAt: new Date().toISOString(),
    startedAt: Date.now(),
    finishedAt: null,
    paused: false,
    stopping: false,
    report: null,
    pingFn: pingFn || ((model, kind, ms, attempt) => pingModelByKind(model, kind, undefined, ms, attempt)),
    persistFn: persistFn || saveModelTestResult,
    onFinish: typeof onFinish === "function" ? onFinish : null,
  };
  attachRuntimeState(job, entries.map((entry) => ({
    modelId: entry.model,
    providerAlias: providerAliasOf(entry.model),
    kind: entry.kind,
    status: "pending",
    latencyMs: null,
    statusCode: null,
    errorCode: null,
    errorMessage: null,
    connectionId: null,
    connectionName: null,
    upstreamModel: null,
    attemptCount: 0,
    testedAt: null,
  })));

  jobs.set(job.id, job);
  await persistJob(job);
  void runScheduler(job);
  return job;
}

function requestJobChange(job) {
  persistJob(job);
  wakeJob(job);
  flushUpdate(job);
}

export function pauseTestJob(jobId) {
  const job = jobs.get(jobId);
  if (!isControllable(job) || job.stopping) return null;
  if (job.paused || job.status === "pausing") return job;
  job.paused = true;
  job.status = "pausing";
  requestJobChange(job);
  return job;
}

export function resumeTestJob(jobId) {
  const job = jobs.get(jobId);
  if (!isControllable(job)) return null;
  if (!job.paused && !job.stopping && job.status === "running") return job;
  job.paused = false;
  job.stopping = false;
  job.status = "running";
  requestJobChange(job);
  void runScheduler(job);
  return job;
}

export function cancelTestJob(jobId) {
  const job = jobs.get(jobId);
  if (!isControllable(job)) return null;
  if (job.stopping) return job;
  job.stopping = true;
  job.paused = false;
  job.status = "stopping";
  requestJobChange(job);
  void runScheduler(job);
  return job;
}

// Unref'd periodic sweep so finished jobs expire even when nobody polls.
const sweepTimer = setInterval(sweepExpiredJobs, 60 * 1000);
sweepTimer.unref?.();
