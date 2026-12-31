import { useState, useEffect, useMemo, useRef, useCallback } from "react";
import { Button, Input, Select, Toggle } from "@/shared/components";

const POLL_INTERVAL_MS = 2000;
const OPEN_STORAGE_KEY = "models.autoTestOpen";

// A short list covers the common deployment time zones; null means "server
// time". The server validates the zone, so an unknown value never persists.
const TIMEZONES = [
  "Asia/Kolkata",
  "UTC",
  "America/New_York",
  "Europe/London",
  "Asia/Dubai",
  "Asia/Singapore",
  "Australia/Sydney",
];

const RUN_AT_PATTERN = /^([01]\d|2[0-3]):[0-5]\d$/;

const LAST_RUN_CHIPS = [
  ["passed", "working", "check_circle", "text-green-500 bg-green-500/10"],
  ["confirmedFailed", "confirmed failed", "cancel", "text-red-500 bg-red-500/10"],
  ["inconclusive", "inconclusive", "help", "text-indigo-400 bg-indigo-500/10"],
  ["timeout", "timeout", "schedule", "text-indigo-400 bg-indigo-500/10"],
  ["notConfigured", "not configured", "link_off", "text-text-muted bg-sidebar"],
  ["notApplicable", "not applicable", "block", "text-text-muted bg-sidebar"],
  ["disabled", "disabled", "block", "text-amber-500 bg-amber-500/10"],
  ["reEnabled", "re-enabled", "restart_alt", "text-green-500 bg-green-500/10"],
];

function readInitialOpen() {
  try {
    const saved = localStorage.getItem(OPEN_STORAGE_KEY);
    return saved === null ? true : saved === "1";
  } catch {
    return true;
  }
}

function formatLocal(iso) {
  const ms = Date.parse(String(iso || ""));
  if (!Number.isFinite(ms)) return "";
  try {
    return new Date(ms).toLocaleString();
  } catch {
    return "";
  }
}

function relativeTime(iso) {
  const ms = Date.parse(String(iso || ""));
  if (!Number.isFinite(ms)) return "";
  const minutes = Math.floor(Math.max(0, Date.now() - ms) / 60000);
  if (minutes < 1) return "just now";
  if (minutes < 60) return `${minutes}m ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h ago`;
  return `${Math.floor(hours / 24)}d ago`;
}

function lastRunDotClass(status) {
  if (status === "completed") return "bg-green-500";
  if (status === "cancelled") return "bg-amber-500";
  if (status === "failed") return "bg-red-500";
  return "bg-text-muted/50";
}

function lastRunIcon(status) {
  if (status === "completed") return { icon: "check_circle", cls: "text-green-500" };
  if (status === "cancelled") return { icon: "warning", cls: "text-amber-500" };
  if (status === "failed") return { icon: "cancel", cls: "text-red-500" };
  return { icon: "schedule", cls: "text-text-muted" };
}

export default function AutoTestPanel({ providers = [], onRunFinished }) {
  const [open, setOpen] = useState(readInitialOpen);
  const [status, setStatus] = useState(null);
  const [draft, setDraft] = useState(null);
  const [loadError, setLoadError] = useState(false);
  const [notice, setNotice] = useState("");
  const [saveError, setSaveError] = useState("");
  const [starting, setStarting] = useState(false);
  const [cancelling, setCancelling] = useState(false);

  const openRef = useRef(open);
  openRef.current = open;
  const onRunFinishedRef = useRef(onRunFinished);
  onRunFinishedRef.current = onRunFinished;
  const pollTimerRef = useRef(null);
  const pollAbortRef = useRef(null);
  const pollActiveRef = useRef(false);
  const pollJobIdRef = useRef(null);
  const cancelSuppressedRef = useRef(false);
  const debounceRef = useRef(new Map());
  const cancelRefreshRef = useRef(null);
  const cancelProbeRef = useRef({ attempts: 0 });

  const loadStatus = useCallback(async () => {
    try {
      const res = await fetch("/api/models/auto-test", { cache: "no-store" });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const body = await res.json();
      setStatus(body);
      setDraft(body.settings || null);
      setLoadError(false);
      return body;
    } catch {
      setLoadError(true);
      return null;
    }
  }, []);

  useEffect(() => {
    void loadStatus();
  }, [loadStatus]);

  useEffect(() => {
    try {
      localStorage.setItem(OPEN_STORAGE_KEY, open ? "1" : "0");
    } catch {
      // A blocked storage must not break the panel.
    }
  }, [open]);

  const stopPolling = useCallback(() => {
    pollActiveRef.current = false;
    if (pollTimerRef.current) clearTimeout(pollTimerRef.current);
    pollTimerRef.current = null;
    pollAbortRef.current?.abort();
    pollAbortRef.current = null;
  }, []);

  const pollOnce = useCallback(async () => {
    if (!pollActiveRef.current) return;
    const controller = new AbortController();
    pollAbortRef.current = controller;
    let finished = false;
    try {
      const res = await fetch("/api/models/test-batch/active", {
        cache: "no-store",
        signal: controller.signal,
      });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const body = await res.json();
      const job = body?.activeJob || null;
      const expectedId = pollJobIdRef.current;
      if (job && expectedId && job.jobId !== expectedId) {
        // Only one batch can be active at a time, so another job id means the
        // auto-test run we were watching has ended.
        finished = true;
      } else {
        setStatus((prev) => (prev
          ? {
            ...prev,
            activeJob: job,
            progress: job,
            lastModelTestReport: body?.lastModelTestReport ?? prev.lastModelTestReport,
          }
          : prev));
        finished = !job || job.status === "done" || job.status === "cancelled";
      }
    } catch (error) {
      // A transient failure just skips this tick; the loop below retries.
      if (error?.name === "AbortError") {
        pollAbortRef.current = null;
        return;
      }
    } finally {
      pollAbortRef.current = null;
    }
    if (!pollActiveRef.current) return;
    if (finished) {
      pollActiveRef.current = false;
      pollJobIdRef.current = null;
      await loadStatus();
      onRunFinishedRef.current?.();
      return;
    }
    pollTimerRef.current = setTimeout(() => { void pollOnce(); }, POLL_INTERVAL_MS);
  }, [loadStatus]);

  const startPolling = useCallback((jobId) => {
    if (jobId) pollJobIdRef.current = jobId;
    if (pollActiveRef.current || !openRef.current) return;
    pollActiveRef.current = true;
    pollTimerRef.current = setTimeout(() => { void pollOnce(); }, POLL_INTERVAL_MS);
  }, [pollOnce]);

  const applyServerSettings = useCallback((body, field) => {
    if (!body?.settings) {
      setStatus((prev) => ({ ...(prev || {}), ...body }));
      return;
    }
    setStatus((prev) => ({ ...(prev || {}), ...body, settings: body.settings }));
    setDraft((prev) => {
      if (!prev || !field) return body.settings;
      // Only adopt the field that was sent (plus the server-computed next run)
      // so a slow response cannot clobber edits the user made meanwhile.
      return { ...prev, [field]: body.settings[field], nextRunAt: body.settings.nextRunAt };
    });
  }, []);

  const sendPatch = useCallback(async (field, value) => {
    try {
      const res = await fetch("/api/models/auto-test", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ [field]: value }),
      });
      const body = await res.json().catch(() => null);
      if (!res.ok || !body) throw new Error(body?.error || `HTTP ${res.status}`);
      applyServerSettings(body, field);
      setSaveError("");
    } catch {
      setSaveError("Could not save auto-test settings.");
    }
  }, [applyServerSettings]);

  // Text and number fields: show the keystroke, persist 500 ms after typing stops.
  const queuePatch = useCallback((field, value) => {
    setDraft((prev) => (prev ? { ...prev, [field]: value } : prev));
    const timers = debounceRef.current;
    const existing = timers.get(field);
    if (existing) clearTimeout(existing.timer);
    const timer = setTimeout(() => {
      timers.delete(field);
      void sendPatch(field, value);
    }, 500);
    timers.set(field, { timer });
  }, [sendPatch]);

  // Toggles and selects save immediately; cancel any queued write for the field.
  const updateNow = useCallback((field, value) => {
    setDraft((prev) => (prev ? { ...prev, [field]: value } : prev));
    const existing = debounceRef.current.get(field);
    if (existing) {
      clearTimeout(existing.timer);
      debounceRef.current.delete(field);
    }
    void sendPatch(field, value);
  }, [sendPatch]);

  const handleRunNow = useCallback(async () => {
    setNotice("");
    setStarting(true);
    if (cancelRefreshRef.current) {
      clearTimeout(cancelRefreshRef.current);
      cancelRefreshRef.current = null;
    }
    cancelProbeRef.current.attempts = 0;
    try {
      const res = await fetch("/api/models/auto-test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ action: "run" }),
      });
      const body = await res.json().catch(() => ({}));
      if (res.status === 409 || body?.started === false) {
        setNotice(String(body?.reason || "A model test batch is already active."));
        if (body?.settings) {
          setStatus((prev) => ({ ...(prev || {}), ...body, settings: body.settings }));
          setDraft(body.settings);
        }
        return;
      }
      if (!res.ok) throw new Error(body?.error || `HTTP ${res.status}`);
      cancelSuppressedRef.current = false;
      setStatus((prev) => ({ ...(prev || {}), ...body, settings: body.settings || prev?.settings || null }));
      if (body?.settings) setDraft(body.settings);
      if (body?.activeJob) {
        startPolling(body.activeJob.jobId);
      } else {
        await loadStatus();
        onRunFinishedRef.current?.();
      }
    } catch {
      setNotice("Could not start the auto-test run.");
    } finally {
      setStarting(false);
    }
  }, [loadStatus, startPolling]);

  // Cancellation finalizes asynchronously (in-flight probes finish first), so
  // after stopping the fast poll a bounded refresh picks up the cancelled
  // lastRun without turning into an open-ended poll.
  const refreshAfterCancel = useCallback(() => {
    cancelRefreshRef.current = setTimeout(async () => {
      cancelRefreshRef.current = null;
      const body = await loadStatus();
      if (body?.activeJob && openRef.current && cancelProbeRef.current.attempts < 2) {
        cancelProbeRef.current.attempts += 1;
        refreshAfterCancel();
      } else if (body && !body.activeJob) {
        onRunFinishedRef.current?.();
      }
    }, cancelProbeRef.current.attempts === 0 ? 1500 : 6000);
  }, [loadStatus]);

  const handleCancel = useCallback(async () => {
    setNotice("");
    setCancelling(true);
    try {
      const res = await fetch("/api/models/auto-test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ action: "cancel" }),
      });
      const body = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(body?.error || `HTTP ${res.status}`);
      // Stop the fast poll as soon as the click is honoured; the bounded
      // refresh below picks up the finalized cancelled lastRun.
      stopPolling();
      cancelSuppressedRef.current = true;
      if (body?.settings) {
        setStatus((prev) => ({
          ...(prev || {}),
          ...body,
          settings: body.settings,
          activeJob: body.activeJob ?? prev?.activeJob ?? null,
        }));
        setDraft(body.settings);
      }
      cancelProbeRef.current.attempts = 0;
      refreshAfterCancel();
    } catch {
      setNotice("Could not cancel the auto-test run.");
      cancelSuppressedRef.current = false;
    } finally {
      setCancelling(false);
    }
  }, [loadStatus, refreshAfterCancel, stopPolling]);

  // Poll only while a run is live and the panel is expanded.
  useEffect(() => {
    if (!open) {
      stopPolling();
      return;
    }
    if (!status?.activeJob) {
      cancelSuppressedRef.current = false;
      return;
    }
    if (cancelSuppressedRef.current) return;
    startPolling(status.activeJob.jobId);
  }, [open, status?.activeJob, startPolling, stopPolling]);

  useEffect(() => () => {
    stopPolling();
    for (const { timer } of debounceRef.current.values()) clearTimeout(timer);
    debounceRef.current.clear();
    if (cancelRefreshRef.current) clearTimeout(cancelRefreshRef.current);
    cancelProbeRef.current.attempts = 3;
  }, [stopPolling]);

  const connectedProviders = useMemo(
    () => providers.filter((provider) => provider.connected === true),
    [providers]
  );

  const containerClass = "mb-4 rounded-lg border border-border bg-sidebar/30 px-3 py-2.5";

  if (!status) {
    return (
      <div className={containerClass}>
        {loadError ? (
          <div className="flex flex-wrap items-center gap-2 text-xs text-text-muted">
            <span className="material-symbols-outlined text-sm">error</span>
            <span className="mr-auto">Could not load auto-test settings.</span>
            <Button
              variant="secondary"
              size="sm"
              onClick={() => {
                setLoadError(false);
                void loadStatus();
              }}
            >
              Retry
            </Button>
          </div>
        ) : (
          <p className="text-xs text-text-muted">Loading auto-test settings…</p>
        )}
      </div>
    );
  }

  const settings = draft || status.settings || {};
  const activeJob = status.activeJob || null;
  const progress = status.progress || activeJob;
  const summary = activeJob?.summary || progress?.summary || {};
  const total = summary.total ?? activeJob?.total ?? 0;
  const remaining = (summary.pending || 0) + (summary.testing || 0);
  const done = Math.max(0, total - remaining);
  const pct = total > 0 ? Math.round((done / total) * 100) : 0;
  const currentModel = activeJob ? (progress?.current || "") : "";
  const lastRun = settings.lastRun || null;
  const selectedProviders = Array.isArray(settings.selectedProviders) ? settings.selectedProviders : [];
  const nextRunLabel = settings.enabled && settings.nextRunAt
    ? `Next run: ${formatLocal(settings.nextRunAt)}`
    : "Not scheduled";

  return (
    <div className={containerClass}>
      <div className="flex flex-wrap items-center gap-2">
        <Toggle
          size="sm"
          checked={!!settings.enabled}
          onChange={(next) => updateNow("enabled", next)}
          label="Auto test"
        />
        <span className="text-xs text-text-muted">{nextRunLabel}</span>
        {lastRun && (() => {
          const meta = lastRunIcon(lastRun.status);
          return (
            <span className="flex items-center gap-1.5 text-xs text-text-muted">
              <span className={`size-1.5 rounded-full ${lastRunDotClass(lastRun.status)}`} aria-hidden="true" />
              <span className={`material-symbols-outlined text-[14px] ${meta.cls}`} aria-hidden="true">{meta.icon}</span>
              {`Last run: ${relativeTime(lastRun.finishedAt || lastRun.startedAt)} · ${lastRun.passed ?? 0}/${lastRun.total ?? 0} working`}
            </span>
          );
        })()}
        <span className="flex-1" />
        <Button variant="secondary" size="sm" loading={starting} onClick={handleRunNow}>
          Run now
        </Button>
        {activeJob && (
          <Button variant="ghost" size="sm" loading={cancelling} onClick={handleCancel}>
            Cancel
          </Button>
        )}
        <button
          type="button"
          aria-expanded={open}
          aria-label={open ? "Collapse auto test" : "Expand auto test"}
          onClick={() => setOpen((value) => !value)}
          className="p-1 rounded text-text-muted hover:text-primary hover:bg-sidebar"
        >
          <span className="material-symbols-outlined text-base">{open ? "expand_less" : "expand_more"}</span>
        </button>
      </div>

      {notice && (
        <div className="mt-2 flex items-center justify-between gap-2 rounded-lg border border-amber-500/40 bg-amber-500/10 px-2 py-1.5 text-xs text-amber-500">
          <div className="flex items-center gap-1.5 min-w-0">
            <span className="material-symbols-outlined text-sm shrink-0">warning</span>
            <span className="truncate">{notice}</span>
          </div>
          <Button variant="ghost" size="sm" onClick={handleRunNow}>
            Retry
          </Button>
        </div>
      )}
      {saveError && (
        <div className="mt-2 flex items-center justify-between gap-2 text-xs text-red-500">
          <span className="flex items-center gap-1">
            <span className="material-symbols-outlined text-sm">cancel</span>
            {saveError}
          </span>
          <button type="button" onClick={() => void loadStatus()} className="underline hover:text-red-400">
            Retry
          </button>
        </div>
      )}

      {open && (
        <div className="mt-3 flex flex-col gap-4">
          <div className="flex flex-col gap-2">
            <span className="text-xs font-medium text-text-muted">Schedule</span>
            <div className="flex flex-wrap items-end gap-3">
              <Input
                type="time"
                label="Run at"
                aria-label="Run at"
                value={settings.runAt || ""}
                onChange={(event) => {
                  const value = event.target.value;
                  if (RUN_AT_PATTERN.test(value)) queuePatch("runAt", value);
                  else setDraft((prev) => (prev ? { ...prev, runAt: value } : prev));
                }}
                className="w-32"
              />
              <div className="flex flex-col gap-1.5">
                <label className="text-sm font-medium text-text-main" htmlFor="auto-test-timezone">Timezone</label>
                <select
                  id="auto-test-timezone"
                  aria-label="Timezone"
                  value={settings.timezone || ""}
                  onChange={(event) => updateNow("timezone", event.target.value || null)}
                  className="h-[42px] rounded-[10px] border border-transparent bg-surface-2 px-3 pr-8 text-sm text-text-main focus:outline-none focus:ring-2 focus:ring-brand-500/30 focus:border-brand-500/40"
                >
                  <option value="">Server time</option>
                  {TIMEZONES.map((zone) => (
                    <option key={zone} value={zone}>{zone}</option>
                  ))}
                </select>
              </div>
              <Select
                label="Run scope"
                aria-label="Run scope"
                value={settings.scope || "all"}
                onChange={(event) => updateNow("scope", event.target.value)}
                options={[
                  { value: "all", label: "All connected providers" },
                  { value: "selected", label: "Selected providers" },
                ]}
                className="w-56"
              />
            </div>
            {settings.scope === "selected" && (
              <div className="max-h-32 overflow-y-auto rounded-lg border border-border bg-background/60 px-2 py-1.5">
                {connectedProviders.length === 0 ? (
                  <p className="text-xs text-text-muted">No connected providers.</p>
                ) : (
                  connectedProviders.map((provider) => (
                    <label key={provider.id} className="flex cursor-pointer items-center gap-2 py-0.5 text-xs text-text-muted">
                      <input
                        type="checkbox"
                        checked={selectedProviders.includes(provider.id)}
                        onChange={(event) => updateNow(
                          "selectedProviders",
                          event.target.checked
                            ? [...new Set([...selectedProviders, provider.id])]
                            : selectedProviders.filter((id) => id !== provider.id)
                        )}
                        className="accent-primary"
                      />
                      <span className="font-mono">{provider.alias}</span>
                      <span className="text-text-muted/60">({provider.count})</span>
                    </label>
                  ))
                )}
              </div>
            )}
          </div>

          <div className="flex flex-col gap-2">
            <span className="text-xs font-medium text-text-muted">Safety switches</span>
            <Toggle
              checked={!!settings.disableFailed}
              onChange={(next) => updateNow("disableFailed", next)}
              label="Disable models that fail"
              description="After N consecutive real failures. Timeouts, rate limits, network and auth errors never disable a model."
            />
            <Toggle
              checked={!!settings.testDisabled}
              onChange={(next) => updateNow("testDisabled", next)}
              label="Also test disabled models"
              description="Opts disabled models into the run and re-enables the ones that answer again."
            />
            <div className="flex flex-wrap gap-3">
              <Input
                type="number"
                min={1}
                max={10}
                label="Failures before disabling"
                aria-label="Failures before disabling"
                value={settings.disableAfterFailures ?? ""}
                onChange={(event) => {
                  const value = event.target.value;
                  if (value === "") setDraft((prev) => (prev ? { ...prev, disableAfterFailures: value } : prev));
                  else queuePatch("disableAfterFailures", Number(value));
                }}
                className="w-44"
              />
              <Input
                type="number"
                min={1}
                max={10}
                label="Concurrency"
                aria-label="Concurrency"
                value={settings.concurrency ?? ""}
                onChange={(event) => {
                  const value = event.target.value;
                  if (value === "") setDraft((prev) => (prev ? { ...prev, concurrency: value } : prev));
                  else queuePatch("concurrency", Number(value));
                }}
                className="w-32"
              />
              <Input
                type="number"
                min={5}
                max={720}
                label="Max run minutes"
                aria-label="Max run minutes"
                value={settings.maxRunMinutes ?? ""}
                onChange={(event) => {
                  const value = event.target.value;
                  if (value === "") setDraft((prev) => (prev ? { ...prev, maxRunMinutes: value } : prev));
                  else queuePatch("maxRunMinutes", Number(value));
                }}
                className="w-40"
              />
            </div>
            <div className="flex flex-wrap gap-3">
              <Toggle
                checked={!!settings.onlyFree}
                onChange={(next) => updateNow("onlyFree", next)}
                label="Only free models"
              />
              <Toggle
                checked={!!settings.freeOnlyMedia}
                onChange={(next) => updateNow("freeOnlyMedia", next)}
                label="Only free media models"
              />
            </div>
          </div>

          <div className="flex flex-col gap-2">
            <span className="text-xs font-medium text-text-muted">Run status</span>
            {activeJob ? (
              <div className="flex flex-col gap-1.5">
                <div
                  className="h-1.5 overflow-hidden rounded-full bg-sidebar"
                  role="progressbar"
                  aria-valuemin={0}
                  aria-valuemax={100}
                  aria-valuenow={pct}
                >
                  <div
                    className="h-full bg-primary transition-[width] duration-300 ease-out motion-reduce:transition-none"
                    style={{ width: `${pct}%` }}
                  />
                </div>
                <div className="flex flex-wrap items-center gap-2 text-xs text-text-muted" aria-live="polite">
                  <span className="material-symbols-outlined text-sm text-blue-500 motion-safe:animate-spin" aria-hidden="true">progress_activity</span>
                  <span>{summary.passed ?? 0} / {summary.total ?? total} working</span>
                  <span className="truncate">{currentModel ? `Testing ${currentModel}` : "Preparing…"}</span>
                  <span className="ml-auto">{pct}%</span>
                </div>
                <div>
                  <Button variant="ghost" size="sm" loading={cancelling} onClick={handleCancel}>
                    Cancel
                  </Button>
                </div>
              </div>
            ) : lastRun?.status === "running" ? (
              <p className="text-xs text-text-muted">Finishing previous run…</p>
            ) : null}
            {lastRun && (
              <div className="flex flex-wrap items-center gap-1.5 text-[11px]">
                {LAST_RUN_CHIPS.map(([key, label, icon, tone]) => {
                  const val = lastRun[key] ?? (key === "confirmedFailed" ? lastRun.failed : 0) ?? 0;
                  return (
                    <span key={key} className={`inline-flex items-center gap-1 rounded px-1.5 py-0.5 font-semibold ${tone}`}>
                      <span className="material-symbols-outlined text-[12px]" aria-hidden="true">{icon}</span>
                      {label} {val}
                    </span>
                  );
                })}
                {lastRun.trigger && (
                  <span className="rounded bg-sidebar px-1.5 py-0.5 text-text-muted">
                    trigger: {lastRun.trigger}
                  </span>
                )}
                {Array.isArray(lastRun.circuitBrokenProviders) && lastRun.circuitBrokenProviders.length > 0 && (
                  <p className="w-full text-amber-500">
                    Not disabled — provider looks misconfigured: {lastRun.circuitBrokenProviders.join(", ")}
                  </p>
                )}
              </div>
            )}
          </div>
        </div>
      )}
    </div>
  );
}
