import { useState, useEffect, useRef, useCallback, useMemo } from "react";
import PropTypes from "prop-types";
import { Button, ConfirmModal } from "@/shared/components";
import {
  classifyModelTestState,
  containsPaidLiveProbes,
  formatBatchScopeLabel,
} from "@/shared/utils/modelTestStatus";

const POLL_INTERVAL_MS = 2000;

// The persisted report is global (one per install). Only show it when it was
// produced by providers this instance actually renders — otherwise a report
// from another page/run is drawn against the wrong grid.
function reportCoversModels(report, models) {
  const providers = Array.isArray(report?.providers) ? report.providers : [];
  if (providers.length === 0) return false;
  const aliases = new Set();
  for (const entry of models || []) {
    const fullModel = String(entry?.fullModel || "");
    const slash = fullModel.indexOf("/");
    if (slash > 0) aliases.add(fullModel.slice(0, slash).toLowerCase());
  }
  return providers.some((provider) => aliases.has(String(provider?.provider || "").toLowerCase()));
}

function formatElapsed(ms) {
  const s = Math.max(0, Math.floor(ms / 1000));
  if (s < 60) return `${s}s`;
  return `${Math.floor(s / 60)}m ${s % 60}s`;
}

// ── ModelBatchTest ─────────────────────────────────────────────
// Batch-tests a list of models with controlled concurrency.
export default function ModelBatchTest({
  models,
  disabled,
  disabledReason,
  testResults,
  testDetails,
  onResult,
  onBatchActiveChange,
  onActiveModelsChange,
  onBatchStart,
  onBatchEnd,
  scopeLocked,
  scopeLabel,
  retryTimeoutModels = [],
  onShowWorking,
  onDisableFailed,
}) {
  const [scope, setScope] = useState("all");
  // "auto" lets each model use its per-kind timeout (video 120s, chat 15s).
  // A fixed value overrides every model in the batch.
  const [timeoutMs, setTimeoutMs] = useState("auto");
  const [concurrency, setConcurrency] = useState(6);
  const [job, setJob] = useState(null); // { jobId, summary, current, startedAt }
  const [batchError, setBatchError] = useState("");
  const [rawReport, setRawReport] = useState(null);
  const [reportExpanded, setReportExpanded] = useState(false);
  const [reportDismissed, setReportDismissed] = useState(false);
  const [pendingPaidConfirm, setPendingPaidConfirm] = useState(null);
  const sseAbortRef = useRef(null);
  const pollRef = useRef(null);
  const fallbackRef = useRef(null);
  const activeRef = useRef(false);
  const mountedRef = useRef(true);
  const startAbortRef = useRef(null);
  const onResultRef = useRef(onResult);
  const onBatchActiveChangeRef = useRef(onBatchActiveChange);
  const onActiveModelsChangeRef = useRef(onActiveModelsChange);
  const onBatchStartRef = useRef(onBatchStart);
  const onBatchEndRef = useRef(onBatchEnd);
  const endedJobsRef = useRef(new Set());
  onResultRef.current = onResult;
  onBatchActiveChangeRef.current = onBatchActiveChange;
  onActiveModelsChangeRef.current = onActiveModelsChange;
  onBatchStartRef.current = onBatchStart;
  onBatchEndRef.current = onBatchEnd;

  const lastReport = useMemo(
    () => (rawReport && reportCoversModels(rawReport, models) ? rawReport : null),
    [rawReport, models]
  );

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      startAbortRef.current?.abort();
    };
  }, []);

  const stopTransports = useCallback(() => {
    if (fallbackRef.current) { clearTimeout(fallbackRef.current); fallbackRef.current = null; }
    if (sseAbortRef.current) { try { sseAbortRef.current.abort(); } catch {} sseAbortRef.current = null; }
    if (pollRef.current) { clearInterval(pollRef.current); pollRef.current = null; }
  }, []);

  useEffect(() => () => stopTransports(), [stopTransports]);

  // Elapsed timer while a batch is active
  useEffect(() => {
    if (!job || job.finished) return;
    const t = setInterval(() => setJob((j) => (j && !j.finished ? { ...j, elapsedMs: Date.now() - j.startedAt } : j)), 1000);
    return () => clearInterval(t);
  }, [job?.jobId, job?.finished]);

  const applySnapshot = useCallback((snapshot) => {
    if (!snapshot) return;
    const changedResults = snapshot.results
      || (snapshot.recentResults?.length ? snapshot.recentResults : (snapshot.latestResult ? [snapshot.latestResult] : []));
    for (const r of changedResults) {
      if (r.status === "passed") onResultRef.current?.(r.modelId, "ok", r);
      else if (r.status === "failed" || r.status === "timeout") onResultRef.current?.(r.modelId, "error", r);
      else if (r.status === "deprecated" || r.status === "not_configured" || r.status === "not_applicable") {
        onResultRef.current?.(r.modelId, r.status, r);
      } else if (r.status === "testing") {
        onResultRef.current?.(r.modelId, "testing", r);
      }
    }
    const isFinished = snapshot.status === "done" || snapshot.status === "cancelled";
    const isPausedOrStopping = snapshot.status === "paused"
      || snapshot.status === "pausing"
      || snapshot.status === "stopping";
    const nextActiveModels = (isFinished || isPausedOrStopping)
      ? []
      : (Array.isArray(snapshot.activeModels)
        ? snapshot.activeModels.filter(Boolean)
        : (snapshot.current && snapshot.summary?.testing > 0 ? [snapshot.current] : []));
    onActiveModelsChangeRef.current?.(nextActiveModels);
    setJob((j) => (j ? {
      ...j,
      summary: snapshot.summary,
      current: snapshot.current,
      elapsedMs: snapshot.elapsedMs ?? j.elapsedMs,
      finished: isFinished,
      status: snapshot.status,
    } : j));
    if (snapshot.report) {
      setRawReport(snapshot.report);
      setReportDismissed(false);
    }
    if (isFinished) {
      activeRef.current = false;
      onBatchActiveChangeRef.current?.(false);
      onActiveModelsChangeRef.current?.([]);
      if (!endedJobsRef.current.has(snapshot.jobId)) {
        endedJobsRef.current.add(snapshot.jobId);
        onBatchEndRef.current?.(snapshot);
      }
      stopTransports();
    }
  }, [stopTransports]);

  const pollSnapshot = useCallback(async (jobId) => {
    try {
      const res = await fetch(`/api/models/test-batch/${encodeURIComponent(jobId)}`, { cache: "no-store" });
      if (res.status === 404 || res.status === 410) {
        stopTransports();
        activeRef.current = false;
        if (!mountedRef.current) return;
        onBatchActiveChangeRef.current?.(false);
        onActiveModelsChangeRef.current?.([]);
        setJob((current) => (current ? { ...current, finished: true, status: "expired" } : current));
        setBatchError("This test job expired before it finished. Results are incomplete — run the test again.");
        onBatchEndRef.current?.({ jobId, status: "expired", aborted: true, results: [] });
        return;
      }
      if (!res.ok) return;
      const snapshot = await res.json();
      if (!mountedRef.current) return;
      applySnapshot(snapshot);
    } catch { /* keep polling */ }
  }, [applySnapshot, stopTransports]);

  const startPolling = useCallback((jobId) => {
    if (pollRef.current) clearInterval(pollRef.current);
    pollSnapshot(jobId);
    pollRef.current = setInterval(() => {
      if (!activeRef.current) { clearInterval(pollRef.current); pollRef.current = null; return; }
      pollSnapshot(jobId);
    }, POLL_INTERVAL_MS);
  }, [pollSnapshot]);

  const subscribe = useCallback((jobId) => {
    stopTransports();
    const abortCtrl = new AbortController();
    sseAbortRef.current = abortCtrl;
    const markAlive = () => {
      if (fallbackRef.current) { clearTimeout(fallbackRef.current); fallbackRef.current = null; }
    };
    const fallbackToPolling = () => {
      if (pollRef.current || !activeRef.current) return;
      startPolling(jobId);
    };

    fallbackRef.current = setTimeout(() => {
      fallbackRef.current = null;
      fallbackToPolling();
    }, 3000);

    (async () => {
      try {
        const res = await fetch(`/api/models/test-batch/${encodeURIComponent(jobId)}/stream`, {
          cache: "no-store",
          headers: { Accept: "text/event-stream" },
          signal: abortCtrl.signal,
        });
        if (!res.ok || !res.body) throw new Error(`HTTP ${res.status}`);
        const reader = res.body.getReader();
        const decoder = new TextDecoder();
        let buffer = "";
        let eventName = "message";
        let dataLines = [];

        const dispatchEvent = () => {
          if (dataLines.length === 0) return;
          const payloadStr = dataLines.join("\n");
          const currentEvent = eventName;
          eventName = "message";
          dataLines = [];
          markAlive();
          try {
            const payload = JSON.parse(payloadStr);
            if (currentEvent === "start" || currentEvent === "update" || currentEvent === "done") {
              applySnapshot(payload);
            }
            if (currentEvent === "done") {
              stopTransports();
            }
          } catch { /* ignore malformed event */ }
        };

        while (!abortCtrl.signal.aborted && activeRef.current) {
          const { done, value } = await reader.read();
          if (done) break;
          buffer += decoder.decode(value, { stream: true });
          const lines = buffer.split(/\r?\n/);
          buffer = lines.pop() ?? "";
          for (const line of lines) {
            if (line === "") {
              dispatchEvent();
            } else if (line.startsWith("event:")) {
              eventName = line.slice(6).trim();
            } else if (line.startsWith("data:")) {
              dataLines.push(line.slice(5).trimStart());
            }
          }
        }
        if (!abortCtrl.signal.aborted && activeRef.current) {
          fallbackToPolling();
        }
      } catch (err) {
        if (err?.name === "AbortError") return;
        fallbackToPolling();
      }
    })();
  }, [applySnapshot, startPolling, stopTransports]);

  useEffect(() => {
    let active = true;
    const retryDelays = [500, 1000, 1800];
    const fetchActiveWithRetry = async () => {
      for (let attempt = 0; attempt <= retryDelays.length; attempt += 1) {
        try {
          const res = await fetch("/api/models/test-batch/active", { cache: "no-store" });
          if (res.ok) return await res.json();
          const transient = res.status === 502 || res.status === 503 || res.status === 504;
          if (!transient || attempt >= retryDelays.length) {
            throw new Error(`Failed to load batch status: ${res.status}`);
          }
        } catch (err) {
          if (attempt >= retryDelays.length) throw err;
        }
        if (!active) return null;
        await new Promise((r) => setTimeout(r, retryDelays[attempt]));
      }
      return null;
    };

    fetchActiveWithRetry()
      .then((data) => {
        if (!active || !data) return;
        setBatchError("");
        if (data.lastModelTestReport) {
          setRawReport(data.lastModelTestReport);
        }
        if (data.activeJob) {
          activeRef.current = true;
          onBatchActiveChangeRef.current?.(true);
          setJob({
            jobId: data.activeJob.jobId,
            startedAt: Date.parse(data.activeJob.createdAt) || Date.now(),
            finished: false,
            status: data.activeJob.status,
          });
          applySnapshot(data.activeJob);
          subscribe(data.activeJob.jobId);
        }
      })
      .catch((error) => {
        if (active) setBatchError(error?.message || "Could not resume model test batch");
      });
    return () => { active = false; };
  }, [applySnapshot, subscribe]);

  const executeStartBatch = useCallback(async (entries) => {
    if (activeRef.current || entries.length === 0) return;
    setBatchError("");
    activeRef.current = true;
    onBatchActiveChangeRef.current?.(true);
    onBatchStartRef.current?.(entries);
    setJob({ jobId: null, summary: null, current: null, startedAt: Date.now(), elapsedMs: 0, finished: false, status: "running" });
    startAbortRef.current?.abort();
    const controller = new AbortController();
    startAbortRef.current = controller;
    try {
      const res = await fetch("/api/models/test-batch", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          models: entries.map((model) => ({ model: model.fullModel, kind: model.kind || "llm" })),
          concurrency,
          timeoutMs: timeoutMs === "auto" ? null : Number(timeoutMs),
        }),
        signal: controller.signal,
      });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(data.error || `Failed to start batch (HTTP ${res.status})`);
      if (!mountedRef.current || controller.signal.aborted) return;
      setJob((current) => ({ ...current, jobId: data.jobId, finished: false, status: "running", summary: null, current: null }));
      subscribe(data.jobId);
    } catch (e) {
      if (e?.name === "AbortError" || !mountedRef.current) return;
      setBatchError(e.message);
      activeRef.current = false;
      onBatchActiveChangeRef.current?.(false);
      onActiveModelsChangeRef.current?.([]);
      setJob(null);
      onBatchEndRef.current?.({ aborted: true, status: "error", error: e.message, results: [] });
    }
  }, [subscribe, timeoutMs, concurrency]);

  const startBatch = useCallback((entries, label = "batch test") => {
    if (activeRef.current || entries.length === 0) return;
    const paidInfo = containsPaidLiveProbes(entries);
    if (paidInfo.hasPaid) {
      setPendingPaidConfirm({ entries, label, info: paidInfo });
      return;
    }
    void executeStartBatch(entries);
  }, [executeStartBatch]);

  const scopedModels = useCallback((s) => {
    if (s === "free") return models.filter((m) => m.isFree);
    if (s === "paid") return models.filter((m) => !m.isFree);
    return models;
  }, [models]);

  const activeScopeModels = useMemo(() => scopedModels(scope), [scopedModels, scope]);

  const { failedEntries, inconclusiveEntries } = useMemo(() => {
    const failed = [];
    const inconclusive = [];
    for (const m of activeScopeModels) {
      const detail = testDetails?.[m.id] || testDetails?.[m.fullModel] || testResults?.[m.id] || testResults?.[m.fullModel];
      const info = classifyModelTestState(detail);
      if (info.isConfirmedFailure) failed.push(m);
      else if (info.isInconclusive || info.isAuthQuota) inconclusive.push(m);
    }
    return { failedEntries: failed, inconclusiveEntries: inconclusive };
  }, [activeScopeModels, testDetails, testResults]);

  const handleTestAll = () => startBatch(activeScopeModels, "Test all");
  const handleRetryFailed = () => startBatch(failedEntries, "Retry failed");
  const handleRetryInconclusive = () => startBatch(inconclusiveEntries, "Retry inconclusive");

  const sendJobControl = async (action) => {
    const jobId = job?.jobId;
    if (!jobId) return;
    try {
      const res = await fetch(`/api/models/test-batch/${encodeURIComponent(jobId)}/${action}`, { method: "POST" });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(data.error || `Could not ${action} batch`);
      if (data && (data.summary || data.results)) applySnapshot(data);
      else if (data?.status) setJob((j) => (j ? { ...j, status: data.status } : j));
    } catch (error) {
      setBatchError(error.message);
    }
  };

  const active = !!job && !job.finished;
  const isPaused = job?.status === "paused" || job?.status === "pausing";
  const canControl = active && !!job.jobId;
  const retryableTimeoutModels = useMemo(() => {
    const modelsById = new Map(retryTimeoutModels.map((entry) => [entry.fullModel, entry]));
    return (lastReport?.timeoutModels || []).map((fullModel) => modelsById.get(fullModel)).filter(Boolean);
  }, [lastReport, retryTimeoutModels]);

  const summary = job?.summary;
  const done = summary
    ? (summary.passed + summary.failed + summary.skipped + summary.cancelled
      + (summary.notApplicable || 0) + (summary.notConfigured || 0))
    : 0;
  const total = summary?.total ?? 0;
  const pct = total > 0 ? Math.round((done / total) * 100) : 0;

  const summaryConfirmedFailed = summary?.confirmedFailed ?? summary?.failed ?? 0;
  const summaryAuthIssues = summary?.authIssues ?? 0;
  const summaryInconclusive = summary?.inconclusive ?? summary?.timeout ?? 0;

  const scopeBadgeText = scopeLabel || formatBatchScopeLabel(scope, activeScopeModels.length, scopeLocked);
  const confirmedFailedReportCount = Array.isArray(lastReport?.confirmedFailedModels)
    ? lastReport.confirmedFailedModels.length
    : (Array.isArray(lastReport?.failedModels) ? lastReport.failedModels.length : (lastReport?.confirmedFailedCount || 0));

  return (
    <div className="mb-4 rounded-lg border border-border bg-sidebar/30 px-3 py-2.5">
      <div className="flex flex-wrap items-center gap-2">
        {!scopeLocked && (
          <select
            value={scope}
            onChange={(e) => setScope(e.target.value)}
            disabled={active || disabled}
            className="text-xs bg-background border border-border rounded-lg px-2 py-1.5 text-text-muted focus:outline-none focus:border-primary"
            title="Test scope"
          >
            <option value="all">All models</option>
            <option value="free">Free only</option>
            <option value="paid">Paid only</option>
          </select>
        )}
        <Button
          onClick={handleTestAll}
          disabled={active || disabled || activeScopeModels.length === 0}
          variant={active && !isPaused ? "primary" : "secondary"}
        >
          <span
            className={`material-symbols-outlined text-sm mr-1 ${active && !isPaused ? "motion-safe:animate-spin text-blue-400" : ""}`}
          >
            {active && !isPaused ? "progress_activity" : "science"}
          </span>
          {active ? (isPaused ? "Paused" : "Testing...") : `Test all (${activeScopeModels.length})`}
        </Button>
        <span
          className="text-[11px] px-2 py-1 rounded-md border border-border bg-background/70 text-text-muted"
          title="Models targeted when starting a batch run"
        >
          {scopeBadgeText}
        </span>
        <select
          value={String(timeoutMs)}
          onChange={(e) => setTimeoutMs(e.target.value)}
          disabled={active || disabled}
          className="text-xs bg-background border border-border rounded-lg px-2 py-1.5 text-text-muted focus:outline-none focus:border-primary"
          title="Per-model timeout"
        >
          <option value="auto">Auto timeout per kind</option>
          <option value="15000">15s timeout</option>
          <option value="30000">30s timeout</option>
          <option value="60000">60s timeout</option>
          <option value="120000">120s timeout</option>
        </select>
        <select
          value={String(concurrency)}
          onChange={(e) => setConcurrency(Number(e.target.value))}
          disabled={active || disabled}
          className="text-xs bg-background border border-border rounded-lg px-2 py-1.5 text-text-muted focus:outline-none focus:border-primary"
          title="Parallel tests per batch (backend max 10)"
        >
          <option value="1">x1 serial</option>
          <option value="2">x2 parallel</option>
          <option value="4">x4 parallel</option>
          <option value="6">x6 parallel</option>
          <option value="10">x10 parallel</option>
        </select>
        {failedEntries.length > 0 && !active && (
          <Button onClick={handleRetryFailed} disabled={disabled} variant="ghost">
            <span className="material-symbols-outlined text-sm mr-1">refresh</span>
            Retry failed ({failedEntries.length})
          </Button>
        )}
        {inconclusiveEntries.length > 0 && !active && (
          <Button onClick={handleRetryInconclusive} disabled={disabled} variant="ghost">
            <span className="material-symbols-outlined text-sm mr-1">help</span>
            Retry inconclusive ({inconclusiveEntries.length})
          </Button>
        )}
        {canControl && job.status !== "stopping" && !isPaused && (
          <Button onClick={() => sendJobControl("pause")} variant="ghost">Pause</Button>
        )}
        {canControl && job.status !== "stopping" && isPaused && (
          <Button onClick={() => sendJobControl("resume")} variant="ghost">Resume</Button>
        )}
        {canControl && job.status !== "stopping" && (
          <Button onClick={() => sendJobControl("cancel")} variant="ghost">
            <span className="material-symbols-outlined text-sm mr-1">stop</span>
            Stop
          </Button>
        )}
        {canControl && job.status === "stopping" && (
          <span className="text-xs text-text-muted">Stopping…</span>
        )}
        {active && summary && (
          <span className="text-xs text-text-muted ml-auto tabular-nums">
            {done} / {total} ({pct}%) · {formatElapsed(job.elapsedMs || 0)}
          </span>
        )}
      </div>

      {active && summary && (
        <div className="mt-2.5">
          <div
            className="h-1.5 rounded-full bg-background overflow-hidden flex"
            role="progressbar"
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={pct}
            aria-label={`Batch test progress ${pct}%`}
          >
            {total > 0 && (
              <>
                <div className="h-full bg-green-500 transition-[width] duration-300 motion-reduce:transition-none" style={{ width: `${(summary.passed / total) * 100}%` }} />
                <div className="h-full bg-red-500 transition-[width] duration-300 motion-reduce:transition-none" style={{ width: `${(summaryConfirmedFailed / total) * 100}%` }} />
                <div className="h-full bg-amber-500 transition-[width] duration-300 motion-reduce:transition-none" style={{ width: `${(summaryAuthIssues / total) * 100}%` }} />
                <div className="h-full bg-indigo-500 transition-[width] duration-300 motion-reduce:transition-none" style={{ width: `${(summaryInconclusive / total) * 100}%` }} />
              </>
            )}
          </div>
          <div className="mt-1.5 flex flex-wrap gap-x-3 gap-y-1 text-[11px] text-text-muted" aria-live="polite">
            <span className="inline-flex items-center gap-1 text-green-500">
              <span className="material-symbols-outlined text-[13px]" aria-hidden="true">check_circle</span>
              Working: <b>{summary.passed}</b>
            </span>
            <span className="inline-flex items-center gap-1 text-red-500">
              <span className="material-symbols-outlined text-[13px]" aria-hidden="true">cancel</span>
              Confirmed failed: <b>{summaryConfirmedFailed}</b>
            </span>
            {summaryAuthIssues > 0 && (
              <span className="inline-flex items-center gap-1 text-amber-500">
                <span className="material-symbols-outlined text-[13px]" aria-hidden="true">warning</span>
                Auth/Quota: <b>{summaryAuthIssues}</b>
              </span>
            )}
            {summaryInconclusive > 0 && (
              <span className="inline-flex items-center gap-1 text-indigo-400">
                <span className="material-symbols-outlined text-[13px]" aria-hidden="true">help</span>
                Inconclusive: <b>{summaryInconclusive}</b>
              </span>
            )}
            {summary.notConfigured > 0 && <span>No connection: <b>{summary.notConfigured}</b></span>}
            {summary.notApplicable > 0 && <span>Not applicable: <b>{summary.notApplicable}</b></span>}
            {summary.cancelled > 0 && <span>Cancelled: <b>{summary.cancelled}</b></span>}
            {summary.testing > 0 && (
              <span className="inline-flex items-center gap-1 text-blue-400">
                <span className="material-symbols-outlined text-[13px] motion-safe:animate-spin" aria-hidden="true">progress_activity</span>
                Testing: <b>{summary.testing}</b>
              </span>
            )}
            <span>Pending: <b>{summary.pending}</b></span>
            {job.current && <span className="truncate max-w-full">Current: <code className="font-mono">{job.current}</code></span>}
          </div>
        </div>
      )}

      {job?.finished && summary && (
        <p className="mt-2 text-[11px] text-text-muted">
          Finished in {formatElapsed(job.elapsedMs || 0)} —{" "}
          <span className="text-green-500 font-medium">{summary.passed} working</span>,{" "}
          <span className="text-red-500 font-medium">{summaryConfirmedFailed} confirmed failed</span>
          {summaryAuthIssues > 0 && (
            <>, <span className="text-amber-500 font-medium">{summaryAuthIssues} auth/quota</span></>
          )}
          {summaryInconclusive > 0 && (
            <>, <span className="text-indigo-400 font-medium">{summaryInconclusive} inconclusive</span></>
          )}
          {summary.notConfigured > 0 && `, ${summary.notConfigured} not configured`}
          {summary.notApplicable > 0 && `, ${summary.notApplicable} not applicable`}
          {summary.cancelled > 0 && `, ${summary.cancelled} cancelled`} out of {summary.total}.
        </p>
      )}

      {lastReport && !reportDismissed && (
        <section className="mt-3 rounded-lg border border-border bg-background/60 p-3 text-xs">
          <div className="flex flex-wrap items-center gap-2">
            <strong className="mr-auto">Last Test Report</strong>
            <span>{lastReport.total} tested</span>
            <span className="inline-flex items-center gap-0.5 text-green-500">
              <span className="material-symbols-outlined text-[13px]" aria-hidden="true">check_circle</span>
              {lastReport.workingCount} working
            </span>
            <span className="inline-flex items-center gap-0.5 text-red-500">
              <span className="material-symbols-outlined text-[13px]" aria-hidden="true">cancel</span>
              {confirmedFailedReportCount} confirmed failed
            </span>
            {(lastReport.inconclusiveCount || 0) > 0 && (
              <span className="inline-flex items-center gap-0.5 text-indigo-400">
                <span className="material-symbols-outlined text-[13px]" aria-hidden="true">help</span>
                {lastReport.inconclusiveCount} inconclusive
              </span>
            )}
            {(lastReport.timeoutCount || 0) > 0 && (
              <span className="text-indigo-400">{lastReport.timeoutCount} timeout</span>
            )}
            {(lastReport.deprecatedCount || 0) > 0 && (
              <span className="text-red-400">{lastReport.deprecatedCount} deprecated</span>
            )}
            {(lastReport.notConfiguredCount || 0) > 0 && (
              <span className="text-text-muted">{lastReport.notConfiguredCount} not configured</span>
            )}
            <button type="button" onClick={() => setReportDismissed(true)} aria-label="Dismiss last test report" className="text-text-muted hover:text-primary">×</button>
          </div>
          <div className="mt-2 flex flex-wrap gap-2">
            {onShowWorking && <Button onClick={onShowWorking} variant="ghost">Show Working ({lastReport.workingCount})</Button>}
            {onDisableFailed && (
              <Button onClick={() => onDisableFailed(lastReport)} disabled={!confirmedFailedReportCount} variant="ghost">
                Disable Confirmed Failed ({confirmedFailedReportCount})
              </Button>
            )}
            {retryableTimeoutModels.length > 0 && (
              <Button
                onClick={() => startBatch(retryableTimeoutModels, "Retry timeouts")}
                disabled={!retryableTimeoutModels.length || active}
                variant="ghost"
              >
                Retry Timeouts ({retryableTimeoutModels.length})
              </Button>
            )}
            <button type="button" onClick={() => setReportExpanded((expanded) => !expanded)} className="px-2 text-text-muted hover:text-primary">
              {reportExpanded ? "Hide provider breakdown" : "Provider breakdown"}
            </button>
          </div>
          {reportExpanded && (
            <div className="mt-2 grid gap-1 sm:grid-cols-2">
              {(lastReport.providers || []).map((provider) => (
                <div key={provider.provider} className="text-text-muted">
                  <span className="font-medium text-text-main">{provider.provider}</span>
                  {" · "}{provider.passed} working · {provider.failed} failed
                  {provider.timeout > 0 && ` · ${provider.timeout} timeout`}
                  {provider.deprecated > 0 && ` · ${provider.deprecated} deprecated`}
                  {provider.notConfigured > 0 && ` · ${provider.notConfigured} not configured`}
                </div>
              ))}
              {(lastReport.errorCategories || []).length > 0 && (
                <div className="sm:col-span-2 mt-1 text-text-muted">
                  Error categories: {lastReport.errorCategories.map((error) => `${error.category} (${error.count})`).join(", ")}
                </div>
              )}
            </div>
          )}
        </section>
      )}

      {batchError && (
        <div className="mt-2 flex flex-wrap items-center gap-2 text-xs text-red-500">
          <span className="material-symbols-outlined text-sm shrink-0" aria-hidden="true">error</span>
          <span className="break-words mr-auto">{batchError}</span>
          {!active && activeScopeModels.length > 0 && (
            <Button size="sm" variant="ghost" onClick={handleTestAll}>
              Retry
            </Button>
          )}
        </div>
      )}
      {disabled && <p className="mt-2 text-[11px] text-text-muted">{disabledReason || "Add a connection for this provider to enable testing."}</p>}

      <ConfirmModal
        isOpen={!!pendingPaidConfirm}
        onClose={() => setPendingPaidConfirm(null)}
        onConfirm={() => {
          const entriesToRun = pendingPaidConfirm?.entries || [];
          setPendingPaidConfirm(null);
          void executeStartBatch(entriesToRun);
        }}
        title="Confirm Live Paid Probes"
        variant="primary"
        confirmText={`Run ${pendingPaidConfirm?.entries?.length || 0} Probe(s)`}
        cancelText="Cancel"
        message={
          pendingPaidConfirm
            ? `This ${pendingPaidConfirm.label} includes ${pendingPaidConfirm.info.paidCount} non-free model(s)${
                pendingPaidConfirm.info.paidMediaCount > 0
                  ? ` (including ${pendingPaidConfirm.info.paidMediaCount} media probe(s))`
                  : ""
              }. Sending live probes may incur upstream provider usage charges. Continue?`
            : ""
        }
      />
    </div>
  );
}

ModelBatchTest.propTypes = {
  models: PropTypes.arrayOf(PropTypes.shape({
    id: PropTypes.string.isRequired,
    fullModel: PropTypes.string.isRequired,
    kind: PropTypes.string,
    isFree: PropTypes.bool,
  })).isRequired,
  disabled: PropTypes.bool,
  disabledReason: PropTypes.string,
  testResults: PropTypes.object,
  testDetails: PropTypes.object,
  onResult: PropTypes.func.isRequired,
  onBatchActiveChange: PropTypes.func,
  onActiveModelsChange: PropTypes.func,
  onBatchStart: PropTypes.func,
  onBatchEnd: PropTypes.func,
  scopeLocked: PropTypes.bool,
  scopeLabel: PropTypes.string,
  retryTimeoutModels: PropTypes.array,
  onShowWorking: PropTypes.func,
  onDisableFailed: PropTypes.func,
};

