import { useCallback, useEffect, useMemo, useState } from "react";
import PropTypes from "prop-types";
import { Link } from "react-router-dom";
import { Badge, Button, Card, CardSkeleton } from "@/shared/components";
import { useNotificationStore } from "@/store/notificationStore";
import { cn } from "@/shared/utils/cn";

const STEP_DEFS = [
  { key: "reachability", label: "Reachability" },
  { key: "baseUrl", label: "Base URL" },
  { key: "auth", label: "Auth" },
  { key: "completion", label: "Completion" },
];

const STEP_VISUAL = {
  ok: {
    icon: "check_circle",
    label: "ok",
    className: "border-green-500/30 bg-green-500/10 text-green-600 dark:text-green-400",
  },
  warning: {
    icon: "warning",
    label: "fixable",
    className: "border-yellow-500/30 bg-yellow-500/10 text-yellow-600 dark:text-yellow-400",
  },
  failed: {
    icon: "cancel",
    label: "failed",
    className: "border-red-500/30 bg-red-500/10 text-red-600 dark:text-red-400",
  },
  skipped: {
    icon: "remove_circle",
    label: "skipped",
    className: "border-border-subtle bg-surface-2 text-text-muted",
  },
  pending: {
    icon: "schedule",
    label: "not run",
    className: "border-border-subtle bg-surface-2 text-text-muted",
  },
};

const HEALTH_VARIANT = {
  ok: "success",
  warning: "warning",
  error: "error",
  unknown: "default",
};

const HEALTH_LABEL = {
  ok: "Healthy",
  warning: "Check",
  error: "Failing",
  unknown: "Untested",
};

function formatDuration(ms) {
  if (!Number.isFinite(ms) || ms <= 0) return "expired";
  const minutes = Math.max(1, Math.round(ms / 60000));
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  const rest = minutes % 60;
  if (hours < 24) return rest ? `${hours}h ${rest}m` : `${hours}h`;
  return `${Math.floor(hours / 24)}d`;
}

function staticSteps(connection) {
  const baseStatus = !connection.baseUrlValid
    ? "failed"
    : connection.baseUrlChanged ? "warning" : "ok";
  const authStatus = connection.state === "error"
    ? "failed"
    : connection.testStatus === "active" || connection.testStatus === "success" ? "ok" : "pending";
  return {
    reachability: { status: "pending", detail: "Not run" },
    baseUrl: {
      status: baseStatus,
      changed: connection.baseUrlChanged,
      url: connection.baseUrl,
      error: connection.baseUrlValid ? null : "No valid base URL configured",
    },
    auth: {
      status: authStatus,
      error: connection.state === "error" ? connection.lastError : null,
    },
    completion: { status: "pending", detail: "Not run" },
  };
}

function Stat({ label, value, tone }) {
  const toneClass = {
    green: "text-green-600 dark:text-green-400",
    yellow: "text-yellow-600 dark:text-yellow-400",
    red: "text-red-600 dark:text-red-400",
  }[tone] || "text-text-main";
  return (
    <div className="rounded-[10px] border border-border-subtle bg-surface px-3 py-2">
      <div className="text-[11px] uppercase tracking-wide text-text-muted">{label}</div>
      <div className={cn("text-xl font-semibold tabular-nums", toneClass)}>{value}</div>
    </div>
  );
}

Stat.propTypes = {
  label: PropTypes.string.isRequired,
  value: PropTypes.oneOfType([PropTypes.string, PropTypes.number]).isRequired,
  tone: PropTypes.string,
};

function ConnectionRow({
  connection,
  result,
  running,
  fixing,
  copied,
  onRun,
  onRevalidate,
  onFix,
  onCopy,
}) {
  const steps = result?.steps || staticSteps(connection);
  const token = connection.token || { status: "none" };
  const failure = Object.entries(steps)
    .map(([, step]) => step)
    .find((step) => step.status === "failed" && step.error);
  const cooldowns = connection.cooldowns || [];

  return (
    <div className="rounded-[10px] border border-border-subtle bg-bg/40 p-3">
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div className="min-w-0 flex-1">
          <div className="flex flex-wrap items-center gap-1.5">
            <span className="truncate text-sm font-medium">{connection.name}</span>
            {connection.email && connection.authType === "oauth" && (
              <span className="truncate text-xs text-text-muted">{connection.email}</span>
            )}
            <Badge size="sm">{connection.authType || "unknown"}</Badge>
            {!connection.isActive && <Badge variant="default" size="sm">Disabled</Badge>}
            {token.status !== "none" && (
              <span
                title={token.expiresAt ? `Expires ${new Date(token.expiresAt).toLocaleString()}` : undefined}
              >
                <Badge
                  variant={token.expired ? "error" : token.status === "expiring" ? "warning" : "default"}
                  size="sm"
                >
                  {token.expired
                    ? "Token expired"
                    : token.status === "expiring"
                      ? `Token expires in ${formatDuration(token.expiresInMs)}`
                      : "Token valid"}
                </Badge>
              </span>
            )}
            {cooldowns.length > 0 && (
              <span
                title={cooldowns.map((lock) => `${lock.model} until ${new Date(lock.until).toLocaleTimeString()}`).join("\n")}
              >
                <Badge variant="warning" size="sm">
                  {cooldowns.length} cooling down
                </Badge>
              </span>
            )}
          </div>

          <div className="mt-1 flex flex-wrap items-center gap-1.5 text-[11px] text-text-muted">
            <span className="material-symbols-outlined text-[12px]">link</span>
            <code className="break-all font-mono">{connection.baseUrl || "No base URL configured"}</code>
            {connection.baseUrlChanged && (
              <span title={`Configured: ${connection.baseUrlConfigured}`}>
                <Badge variant="warning" size="sm">will normalise</Badge>
              </span>
            )}
            {!connection.baseUrlValid && <Badge variant="error" size="sm">invalid</Badge>}
          </div>
        </div>

        <div className="flex flex-wrap items-center justify-end gap-1.5">
          {result?.overall && (
            <Badge variant={HEALTH_VARIANT[result.overall] || "default"} size="sm" dot>
              {HEALTH_LABEL[result.overall] || result.overall}
            </Badge>
          )}
          <Button
            size="sm"
            variant="secondary"
            icon="bolt"
            loading={running}
            disabled={fixing}
            onClick={() => onRun(connection.id)}
          >
            Test
          </Button>
          {connection.baseUrlChanged && connection.baseUrlKind !== "builtin" && (
            <Button
              size="sm"
              variant="secondary"
              icon="build"
              disabled={running || fixing}
              onClick={() => onFix(connection.id)}
            >
              Fix URL
            </Button>
          )}
          {connection.authType === "oauth" ? (
            <Link
              to={`/dashboard/providers/${connection.provider}`}
              className="inline-flex h-7 items-center rounded-[8px] px-2 text-xs font-semibold text-text-muted transition-colors hover:bg-surface-2 hover:text-text-main"
              title="Open the provider page to sign in again"
            >
              Re-login
            </Link>
          ) : (
            <Button
              size="sm"
              variant="ghost"
              icon="key"
              disabled={running}
              onClick={() => onRevalidate(connection)}
            >
              Re-validate
            </Button>
          )}
          <Button
            size="sm"
            variant="ghost"
            icon={copied ? "check" : "content_copy"}
            disabled={!connection.curl}
            onClick={() => onCopy(connection)}
          >
            {copied ? "Copied" : "cURL"}
          </Button>
        </div>
      </div>

      <div className="mt-2 flex flex-wrap gap-1.5">
        {STEP_DEFS.map((def, index) => {
          const step = steps[def.key] || { status: "pending" };
          const visual = STEP_VISUAL[step.status] || STEP_VISUAL.pending;
          const detail = step.error || step.detail || (step.httpStatus ? `HTTP ${step.httpStatus}` : def.label);
          return (
            <span
              key={def.key}
              title={detail}
              className={cn(
                "inline-flex items-center gap-1 rounded-full border px-2 py-0.5 text-[10px] font-semibold",
                visual.className,
              )}
            >
              <span className="material-symbols-outlined text-[12px]">{visual.icon}</span>
              {index + 1}. {def.label} · {visual.label}
            </span>
          );
        })}
        {result?.testedAt && (
          <span className="self-center text-[10px] text-text-muted">
            {new Date(result.testedAt).toLocaleTimeString()}
            {result.steps?.completion?.latencyMs ? ` · ${result.steps.completion.latencyMs} ms` : ""}
          </span>
        )}
      </div>

      {failure && (
        <p className="mt-1.5 break-words text-xs text-red-600 dark:text-red-400">
          {failure.error}
          {failure.httpStatus ? ` (HTTP ${failure.httpStatus})` : ""}
        </p>
      )}
      {result?.steps?.completion?.detail && (
        <p className="mt-1.5 break-words text-xs text-text-muted">{result.steps.completion.detail}</p>
      )}
    </div>
  );
}

ConnectionRow.propTypes = {
  connection: PropTypes.shape({
    id: PropTypes.string.isRequired,
    provider: PropTypes.string,
    name: PropTypes.string,
    email: PropTypes.string,
    authType: PropTypes.string,
    isActive: PropTypes.bool,
    state: PropTypes.string,
    testStatus: PropTypes.string,
    lastError: PropTypes.string,
    baseUrl: PropTypes.string,
    baseUrlConfigured: PropTypes.string,
    baseUrlChanged: PropTypes.bool,
    baseUrlValid: PropTypes.bool,
    baseUrlKind: PropTypes.string,
    curl: PropTypes.string,
    token: PropTypes.object,
    cooldowns: PropTypes.array,
  }).isRequired,
  result: PropTypes.object,
  running: PropTypes.bool,
  fixing: PropTypes.bool,
  copied: PropTypes.bool,
  onRun: PropTypes.func.isRequired,
  onRevalidate: PropTypes.func.isRequired,
  onFix: PropTypes.func.isRequired,
  onCopy: PropTypes.func.isRequired,
};

export default function ProviderHealthPage() {
  const notifySuccess = useNotificationStore((s) => s.success);
  const notifyError = useNotificationStore((s) => s.error);
  const notifyWarning = useNotificationStore((s) => s.warning);
  const [data, setData] = useState(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState(null);
  const [results, setResults] = useState({});
  const [runningIds, setRunningIds] = useState(() => new Set());
  const [runningAll, setRunningAll] = useState(false);
  const [fixing, setFixing] = useState(false);
  const [copiedId, setCopiedId] = useState(null);

  const load = useCallback(async () => {
    try {
      const res = await fetch("/api/providers/health", { cache: "no-store" });
      const payload = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(payload.error || "Failed to load provider health");
      setData(payload);
      setError(null);
    } catch (err) {
      setError(err.message || "Failed to load provider health");
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    load();
  }, [load]);

  const markRunning = (id, active) => {
    setRunningIds((prev) => {
      const next = new Set(prev);
      if (active) next.add(id);
      else next.delete(id);
      return next;
    });
  };

  const runHealth = useCallback(async (connectionIds) => {
    const singleId = connectionIds?.[0];
    if (singleId) markRunning(singleId, true);
    else setRunningAll(true);
    try {
      const res = await fetch("/api/providers/health", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          action: "run",
          ...(connectionIds ? { connectionIds } : {}),
        }),
      });
      const payload = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(payload.error || "Health check failed");
      setResults((prev) => {
        const next = { ...prev };
        for (const result of payload.results || []) next[result.id] = result;
        return next;
      });
      const summary = payload.summary || {};
      notifySuccess(
        `Health check: ${summary.ok || 0} ok · ${summary.warning || 0} warning · ${summary.error || 0} failed`,
      );
      await load();
    } catch (err) {
      notifyError(err.message || "Health check failed");
    } finally {
      if (singleId) markRunning(singleId, false);
      else setRunningAll(false);
    }
  }, [load, notifySuccess, notifyError]);

  const revalidate = useCallback(async (connection) => {
    markRunning(connection.id, true);
    try {
      const res = await fetch(`/api/providers/${connection.id}/test`, { method: "POST" });
      const payload = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(payload.error || "Validation failed");
      if (payload.valid) notifySuccess(`${connection.name}: credentials are valid`);
      else notifyError(`${connection.name}: ${payload.error || "credential check failed"}`);
      await load();
    } catch (err) {
      notifyError(err.message || "Validation failed");
    } finally {
      markRunning(connection.id, false);
    }
  }, [load, notifySuccess, notifyError]);

  const fixBaseUrls = useCallback(async (connectionIds) => {
    setFixing(true);
    try {
      const res = await fetch("/api/providers/health", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          action: "fix-base-url",
          ...(connectionIds ? { connectionIds } : {}),
        }),
      });
      const payload = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(payload.error || "Base URL fix failed");
      if (payload.updated > 0) {
        notifySuccess(`Normalised ${payload.updated} base URL${payload.updated === 1 ? "" : "s"}`);
        await load();
      } else {
        notifyWarning("No base URL needed normalising");
      }
    } catch (err) {
      notifyError(err.message || "Base URL fix failed");
    } finally {
      setFixing(false);
    }
  }, [load, notifySuccess, notifyWarning, notifyError]);

  const copyCurl = useCallback(async (connection) => {
    if (!connection.curl) {
      notifyWarning("No cURL available for this connection");
      return;
    }
    try {
      await navigator.clipboard.writeText(connection.curl);
      setCopiedId(connection.id);
      setTimeout(() => setCopiedId(null), 1500);
    } catch {
      notifyError("Clipboard is not available in this browser");
    }
  }, [notifyWarning, notifyError]);

  const runTotals = useMemo(() => {
    const values = Object.values(results);
    return {
      total: values.length,
      ok: values.filter((result) => result.overall === "ok").length,
      warning: values.filter((result) => result.overall === "warning").length,
      error: values.filter((result) => result.overall === "error").length,
    };
  }, [results]);

  if (loading && !data) {
    return (
      <div className="flex flex-col gap-4">
        <CardSkeleton />
        <CardSkeleton />
      </div>
    );
  }

  const summary = data?.summary || { providers: 0, connections: 0, ok: 0, warning: 0, error: 0, unknown: 0 };
  const providers = data?.providers || [];

  return (
    <div className="flex min-w-0 flex-col gap-5 px-1 sm:px-0">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
        <div className="min-w-0">
          <h1 className="text-xl font-semibold">Provider Health</h1>
          <p className="text-sm text-text-muted">
            Four-step ladder per connection: reachability, base URL, auth, then one real 16-token completion.
          </p>
        </div>
        <div className="flex shrink-0 flex-wrap gap-2">
          <Button
            size="sm"
            variant="secondary"
            icon="build"
            loading={fixing}
            disabled={runningAll || fixing}
            onClick={() => fixBaseUrls()}
          >
            Auto-fix base URLs
          </Button>
          <Button
            size="sm"
            icon="health_and_safety"
            loading={runningAll}
            disabled={runningAll || fixing}
            onClick={() => runHealth()}
          >
            Run health check
          </Button>
        </div>
      </div>

      {error && (
        <div className="flex items-center justify-between gap-3 rounded-[10px] border border-red-500/30 bg-red-500/10 px-3 py-2 text-sm text-red-600 dark:text-red-400">
          <div className="flex items-center gap-2 min-w-0">
            <span className="material-symbols-outlined text-[16px] shrink-0">error</span>
            <span className="truncate">{error}</span>
          </div>
          <Button size="sm" variant="secondary" onClick={load}>
            Retry
          </Button>
        </div>
      )}

      <div className="grid grid-cols-2 gap-3 sm:grid-cols-5">
        <Stat label="Providers" value={summary.providers} />
        <Stat label="Connections" value={summary.connections} />
        <Stat label="Healthy" value={summary.ok} tone="green" />
        <Stat label="Check" value={summary.warning} tone="yellow" />
        <Stat label="Failing" value={summary.error} tone="red" />
      </div>

      {runTotals.total > 0 && (
        <div className="flex flex-wrap items-center gap-2 text-xs text-text-muted">
          <span className="material-symbols-outlined text-[14px]">science</span>
          Last ladder run: {runTotals.total} tested · {runTotals.ok} ok · {runTotals.warning} warning ·{" "}
          {runTotals.error} failed
          {data?.generatedAt && <span>· snapshot {new Date(data.generatedAt).toLocaleTimeString()}</span>}
        </div>
      )}

      {providers.length === 0 ? (
        <Card padding="md">
          <div className="flex flex-col items-center gap-2 py-6 text-center">
            <span className="material-symbols-outlined text-[32px] text-text-muted">dns</span>
            <p className="text-sm text-text-muted">No provider connections yet.</p>
            <Link to="/dashboard/providers" className="text-sm font-semibold text-primary hover:underline">
              Add a provider
            </Link>
          </div>
        </Card>
      ) : (
        <div className="flex flex-col gap-4">
          {providers.map((provider) => (
            <Card key={provider.provider} padding="sm">
              <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
                <div className="flex min-w-0 flex-wrap items-center gap-2">
                  <Link
                    to={`/dashboard/providers/${provider.provider}`}
                    className="truncate font-semibold hover:underline"
                  >
                    {provider.name}
                  </Link>
                  <Badge variant={HEALTH_VARIANT[provider.health] || "default"} size="sm" dot>
                    {HEALTH_LABEL[provider.health] || "Untested"}
                  </Badge>
                </div>
                <span className="text-xs text-text-muted">
                  {provider.connections.length} connection{provider.connections.length === 1 ? "" : "s"}
                </span>
              </div>
              <div className="flex flex-col gap-2">
                {provider.connections.map((connection) => (
                  <ConnectionRow
                    key={connection.id}
                    connection={connection}
                    result={results[connection.id]}
                    running={runningIds.has(connection.id)}
                    fixing={fixing}
                    copied={copiedId === connection.id}
                    onRun={(id) => runHealth([id])}
                    onRevalidate={revalidate}
                    onFix={(id) => fixBaseUrls([id])}
                    onCopy={copyCurl}
                  />
                ))}
              </div>
            </Card>
          ))}
        </div>
      )}
    </div>
  );
}
