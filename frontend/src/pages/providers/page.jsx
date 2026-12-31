
import { useState, useEffect, useCallback, useRef } from "react";
import PropTypes from "prop-types";
import {
  Card,
  CardSkeleton,
  Badge,
  Button,
  Input,
  Modal,
  Select,
  Toggle,
} from "@/shared/components";
import ProviderIcon from "@/shared/components/ProviderIcon";
import { OAUTH_PROVIDERS, APIKEY_PROVIDERS } from "@/shared/constants/config";
import {
  AI_PROVIDERS,
  FREE_PROVIDERS,
  FREE_TIER_PROVIDERS,
  WEB_COOKIE_PROVIDERS,
  OPENAI_COMPATIBLE_PREFIX,
  ANTHROPIC_COMPATIBLE_PREFIX,
} from "@/shared/constants/providers";
import { Link } from 'react-router-dom';
import { getErrorCode, getRelativeTime } from "@/shared/utils";
import { useNotificationStore } from "@/store/notificationStore";
import { cachedJson, invalidateCache } from "@/shared/utils/cachedJson";
import { getProviderDisplayName } from "@/shared/utils/providerNaming";
import useConnectionEvents from "@/shared/hooks/useConnectionEvents";
import { useHeaderSearchStore } from "@/store/headerSearchStore";
import ModelAvailabilityBadge from "./components/ModelAvailabilityBadge";

const VALIDATION_TIMEOUT_MS = 15000;

async function fetchProviderNodeValidation(payload) {
  const controller = new AbortController();
  const timeoutId = window.setTimeout(() => controller.abort(), VALIDATION_TIMEOUT_MS);
  try {
    const res = await fetch("/api/provider-nodes/validate", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
      signal: controller.signal,
    });
    return await res.json();
  } finally {
    window.clearTimeout(timeoutId);
  }
}

function getStatusDisplay(connected, error, errorCode) {
  const parts = [];
  if (connected > 0) {
    parts.push(
      <Badge key="connected" variant="success" size="sm" dot>
        {connected} Connected
      </Badge>,
    );
  }
  if (error > 0) {
    const errText = errorCode
      ? `${error} Error (${errorCode})`
      : `${error} Error`;
    parts.push(
      <Badge key="error" variant="error" size="sm" dot>
        {errText}
      </Badge>,
    );
  }
  if (parts.length === 0) {
    return <span className="text-text-muted">No connections</span>;
  }
  return parts;
}

function getConnectionErrorTag(connection) {
  if (!connection) return null;

  const explicitType = connection.lastErrorType;
  if (explicitType === "runtime_error") return "RUNTIME";
  if (
    explicitType === "upstream_auth_error" ||
    explicitType === "auth_missing" ||
    explicitType === "token_refresh_failed" ||
    explicitType === "token_expired"
  )
    return "AUTH";
  if (explicitType === "upstream_rate_limited") return "429";
  if (explicitType === "upstream_unavailable") return "5XX";
  if (explicitType === "network_error") return "NET";

  const numericCode = Number(connection.errorCode);
  if (Number.isFinite(numericCode) && numericCode >= 400)
    return String(numericCode);

  const fromMessage = getErrorCode(connection.lastError);
  if (fromMessage === "401" || fromMessage === "403") return "AUTH";
  if (fromMessage && fromMessage !== "ERR") return fromMessage;

  const msg = (connection.lastError || "").toLowerCase();
  if (
    msg.includes("runtime") ||
    msg.includes("not runnable") ||
    msg.includes("not installed")
  )
    return "RUNTIME";
  if (
    msg.includes("invalid api key") ||
    msg.includes("token invalid") ||
    msg.includes("revoked") ||
    msg.includes("unauthorized")
  )
    return "AUTH";

  return "ERR";
}

const APIKEY_INITIAL_VISIBLE = 20;

export default function ProvidersPage() {
  const [connections, setConnections] = useState([]);
  const [providerNodes, setProviderNodes] = useState([]);
  const [healthByProvider, setHealthByProvider] = useState({});
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState("");
  const [staleError, setStaleError] = useState("");
  const hasLoadedRef = useRef(false);
  const [showAllApikey, setShowAllApikey] = useState(false);
  const [statusFilter, setStatusFilter] = useState("all"); // "all" | "connected" | "unconnected"
  const [categoryFilter, setCategoryFilter] = useState("all"); // "all" | "free" | "paid" | "oauth" | "cookie" | "custom"
  const [showAddCompatibleModal, setShowAddCompatibleModal] = useState(false);
  const [showAddAnthropicCompatibleModal, setShowAddAnthropicCompatibleModal] =
    useState(false);
  const [testingMode, setTestingMode] = useState(null);
  const [testResults, setTestResults] = useState(null);
  const notify = useNotificationStore();
  const searchQuery = useHeaderSearchStore((s) => s.query);
  const registerSearch = useHeaderSearchStore((s) => s.register);
  const unregisterSearch = useHeaderSearchStore((s) => s.unregister);

  useEffect(() => {
    registerSearch("Search providers...");
    return () => unregisterSearch();
  }, [registerSearch, unregisterSearch]);

  const matchSearch = (name) =>
    !searchQuery.trim() ||
    name.toLowerCase().includes(searchQuery.trim().toLowerCase());

  const sortByPriority = (entries, authType) =>
    [...entries].sort(([ka, a], [kb, b]) => {
      const sa = getProviderStats(ka, authType);
      const sb = getProviderStats(kb, authType);
      const ca = sa.connected > 0 ? 1 : 0;
      const cb = sb.connected > 0 ? 1 : 0;
      if (ca !== cb) return cb - ca;
      return (a.name || "").localeCompare(b.name || "");
    });

  const sortItemsByPriority = (items, authType) =>
    [...items].sort((a, b) => {
      const sa = getProviderStats(a.id, authType);
      const sb = getProviderStats(b.id, authType);
      const ca = sa.connected > 0 ? 1 : 0;
      const cb = sb.connected > 0 ? 1 : 0;
      if (ca !== cb) return cb - ca;
      return (a.name || "").localeCompare(b.name || "");
    });

  // Compact health badge per provider card, fed by the diagnostics snapshot.
  const loadHealth = useCallback((isCancelled = () => false) => {
    fetch("/api/providers/health", { cache: "no-store" })
      .then((res) => (res.ok ? res.json() : null))
      .then((payload) => {
        if (isCancelled() || !Array.isArray(payload?.providers)) return;
        setHealthByProvider(
          Object.fromEntries(payload.providers.map((entry) => [entry.provider, entry.health])),
        );
      })
      .catch(() => {});
  }, []);

  const fetchProvidersData = useCallback(async ({ force = false } = {}) => {
    const isInitial = !hasLoadedRef.current;
    if (isInitial) {
      setLoading(true);
      setLoadError("");
    }
    try {
      const [connectionsRes, nodesRes] = await Promise.all([
        cachedJson("/api/providers", { force }),
        cachedJson("/api/provider-nodes", { force }),
      ]);
      if (!connectionsRes.ok && !nodesRes.ok) {
        const msg = connectionsRes.data?.error || nodesRes.data?.error || `Failed to load providers (HTTP ${connectionsRes.status || nodesRes.status})`;
        if (isInitial) setLoadError(msg);
        else setStaleError(msg);
        return;
      }
      if (connectionsRes.ok) {
        setConnections(connectionsRes.data.connections || []);
      }
      if (nodesRes.ok) {
        setProviderNodes(nodesRes.data.nodes || []);
      }
      if (!connectionsRes.ok || !nodesRes.ok) {
        const failed = !connectionsRes.ok ? "connections" : "custom providers";
        setStaleError(`Could not refresh ${failed}; showing last loaded data.`);
      } else {
        setStaleError("");
        setLoadError("");
      }
      hasLoadedRef.current = true;
      loadHealth();
    } catch (error) {
      const msg = error?.message || "Failed to load providers.";
      if (isInitial) setLoadError(msg);
      else setStaleError(`Could not refresh providers (${msg}); showing last loaded data.`);
    } finally {
      setLoading(false);
    }
  }, [loadHealth]);

  useEffect(() => {
    fetchProvidersData();
  }, [fetchProvidersData]);

  // Live status: any connection change (test result, runtime error, OAuth
  // refresh, CRUD) refetches the list — no navigation or reload needed.
  const refetchTimer = useRef(null);
  const refetchSoon = useCallback(() => {
    clearTimeout(refetchTimer.current);
    refetchTimer.current = setTimeout(() => {
      cachedJson("/api/providers", { force: true })
        .then((res) => {
          if (res.ok) {
            setConnections(res.data.connections || []);
            setStaleError("");
          } else if (hasLoadedRef.current) {
            setStaleError(res.data?.error || `Refresh failed (HTTP ${res.status}); showing last loaded data.`);
          }
        })
        .catch(() => {
          if (hasLoadedRef.current) {
            setStaleError("Could not refresh providers; showing last loaded data.");
          }
        });
      loadHealth();
    }, 150); // coalesce bursts of events into one fetch
  }, [loadHealth]);
  useEffect(() => () => clearTimeout(refetchTimer.current), []);
  useConnectionEvents({ onEvent: refetchSoon, onRevision: refetchSoon });

  const isDualAuthProvider = (providerId) => {
    const modes = AI_PROVIDERS[providerId]?.authModes;
    return Array.isArray(modes) && modes.includes("oauth") && (modes.includes("apikey") || modes.includes("cookie"));
  };

  const getProviderStats = (providerId, authType) => {
    const dual = isDualAuthProvider(providerId);
    const providerConnections = connections.filter(
      (c) => c.provider === providerId && (dual || c.authType === authType),
    );

    const getEffectiveStatus = (conn) => {
      const isCooldown = Object.entries(conn).some(
        ([k, v]) =>
          k.startsWith("modelLock_") && v && new Date(v).getTime() > Date.now(),
      );
      return conn.testStatus === "unavailable" && !isCooldown
        ? "active"
        : conn.testStatus;
    };

    const connected = providerConnections.filter((c) => {
      const status = getEffectiveStatus(c);
      return status === "active" || status === "success";
    }).length;

    const errorConns = providerConnections.filter((c) => {
      const status = getEffectiveStatus(c);
      return (
        status === "error" || status === "expired" || status === "unavailable"
      );
    });

    const error = errorConns.length;
    const total = providerConnections.length;
    const allDisabled =
      total > 0 && providerConnections.every((c) => c.isActive === false);

    const latestError = errorConns.sort(
      (a, b) => new Date(b.lastErrorAt || 0) - new Date(a.lastErrorAt || 0),
    )[0];
    const errorCode = latestError ? getConnectionErrorTag(latestError) : null;
    const errorTime = latestError?.lastErrorAt
      ? getRelativeTime(latestError.lastErrorAt)
      : null;

    return { connected, error, total, errorCode, errorTime, allDisabled };
  };

  // Toggle all connections for a provider on/off (cascades to associated models server-side)
  const handleToggleProvider = async (providerId, authType, newActive) => {
    const dual = isDualAuthProvider(providerId);
    const prevConnections = connections;
    const providerConns = connections.filter(
      (c) => c.provider === providerId && (dual || c.authType === authType),
    );
    setConnections((prev) =>
      prev.map((c) =>
        c.provider === providerId && (dual || c.authType === authType)
          ? { ...c, isActive: newActive }
          : c,
      ),
    );
    const results = await Promise.allSettled(
      providerConns.map(async (c) => {
        const res = await fetch(`/api/providers/${c.id}`, {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ isActive: newActive }),
        });
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        return res.json().catch(() => ({}));
      }),
    );
    invalidateCache("/api/providers");
    invalidateCache("/api/models/disabled");
    invalidateCache("/api/models/");
    invalidateCache("/api/combos");

    const failedCount = results.filter((r) => r.status === "rejected").length;
    if (failedCount > 0) {
      setConnections(prevConnections);
      notify.error(`Failed to update ${failedCount} connection(s)`);
      fetchProvidersData({ force: true });
      return;
    }
    const lastCascade = [...results]
      .reverse()
      .find((r) => r.status === "fulfilled" && r.value?.modelCascade)?.value?.modelCascade;
    const count = lastCascade?.affectedCount || 0;
    if (!newActive) {
      notify.info(
        count > 0
          ? `Provider disabled along with ${count} associated model${count === 1 ? "" : "s"}.`
          : "Provider disabled.",
      );
    } else {
      notify.success(
        count > 0
          ? `Provider enabled and ${count} associated model${count === 1 ? "" : "s"} restored.`
          : "Provider enabled.",
      );
    }
  };

  const handleBatchTest = async (mode, providerId = null) => {
    if (testingMode) return;
    setTestingMode(mode === "provider" ? providerId : mode);
    setTestResults(null);
    try {
      const res = await fetch("/api/providers/test-batch", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ mode, providerId }),
      });
      const data = await res.json();
      setTestResults(data);
      if (data.summary) {
        const { passed, failed, total } = data.summary;
        if (failed === 0) notify.success(`All ${total} tests passed`);
        else notify.warning(`${passed}/${total} passed, ${failed} failed`);
      }
    } catch (error) {
      setTestResults({ error: "Test request failed" });
      notify.error("Provider test failed");
    } finally {
      setTestingMode(null);
    }
  };

  const matchesStatus = (providerId, authType) => {
    if (statusFilter === "all") return true;
    const stats = getProviderStats(providerId, authType);
    if (statusFilter === "connected") return stats.connected > 0;
    return stats.connected === 0;
  };

  const isCategoryVisible = (category) =>
    categoryFilter === "all" || categoryFilter === category;

  const hasActiveFilter = statusFilter !== "all" || categoryFilter !== "all";
  const isSearching = !!searchQuery.trim();

  // Compute distinct connected providers across all rendered sections for badge counts.
  const allCustomIds = providerNodes
    .filter((node) => node.type === "openai-compatible" || node.type === "anthropic-compatible")
    .map((node) => node.id);
  const allOauthEntries = Object.entries(OAUTH_PROVIDERS).filter(([, info]) => !info.hidden);
  const allFreeEntries = Object.entries(FREE_PROVIDERS).filter(([, info]) => !info.hidden);
  const allFreeTierEntries = Object.entries(FREE_TIER_PROVIDERS).filter(([, info]) => !info.hidden);
  const allApikeyEntries = Object.entries(APIKEY_PROVIDERS).filter(
    ([, info]) => !info.hidden && (info.serviceKinds ?? ["llm"]).includes("llm"),
  );
  const allWebCookieEntries = Object.entries(WEB_COOKIE_PROVIDERS).filter(([, info]) => !info.hidden);

  const connectedProviderIds = new Set();
  allCustomIds.forEach((id) => {
    if (getProviderStats(id, "apikey").connected > 0) connectedProviderIds.add(id);
  });
  allOauthEntries.forEach(([key]) => {
    if (getProviderStats(key, "oauth").connected > 0) connectedProviderIds.add(key);
  });
  allFreeEntries.forEach(([key]) => {
    if (getProviderStats(key, "oauth").connected > 0) connectedProviderIds.add(key);
  });
  allFreeTierEntries.forEach(([key]) => {
    if (getProviderStats(key, "apikey").connected > 0) connectedProviderIds.add(key);
  });
  allApikeyEntries.forEach(([key]) => {
    if (getProviderStats(key, "apikey").connected > 0) connectedProviderIds.add(key);
  });
  allWebCookieEntries.forEach(([key]) => {
    if (getProviderStats(key, "apikey").connected > 0) connectedProviderIds.add(key);
  });
  const totalConnectedCount = connectedProviderIds.size;

  // Custom providers are node-backed and dynamic, so their display name comes
  // from the node record (e.g. "Xkiro"), never from the generic type label or
  // the opaque `openai-compatible-chat-<uuid>` id. getProviderDisplayName owns
  // that resolution for the whole app.
  const compatibleProviders = isCategoryVisible("custom")
    ? providerNodes
        .filter((node) => node.type === "openai-compatible")
        .map((node) => ({
          id: node.id,
          name: getProviderDisplayName(node.id, { node }),
          color: "#10A37F",
          textIcon: "OC",
          apiType: node.apiType,
        }))
        .filter((p) => matchSearch(p.name) && matchesStatus(p.id, "apikey"))
    : [];

  const anthropicCompatibleProviders = isCategoryVisible("custom")
    ? providerNodes
        .filter((node) => node.type === "anthropic-compatible")
        .map((node) => ({
          id: node.id,
          name: getProviderDisplayName(node.id, { node }),
          color: "#D97757",
          textIcon: "AC",
        }))
        .filter((p) => matchSearch(p.name) && matchesStatus(p.id, "apikey"))
    : [];

  const oauthEntries = isCategoryVisible("oauth")
    ? allOauthEntries.filter(
        ([key, info]) => matchSearch(info.name) && matchesStatus(key, "oauth"),
      )
    : [];
  const freeEntries = isCategoryVisible("free")
    ? allFreeEntries.filter(
        ([key, info]) => matchSearch(info.name) && matchesStatus(key, "oauth"),
      )
    : [];
  const freeTierEntries = isCategoryVisible("free")
    ? allFreeTierEntries.filter(
        ([key, info]) => matchSearch(info.name) && matchesStatus(key, "apikey"),
      )
    : [];
  const apikeyEntries = isCategoryVisible("paid")
    ? sortByPriority(
        allApikeyEntries.filter(
          ([key, info]) => matchSearch(info.name) && matchesStatus(key, "apikey"),
        ),
        "apikey",
      )
    : [];
  const webCookieEntries = isCategoryVisible("cookie")
    ? allWebCookieEntries.filter(
        ([key, info]) => matchSearch(info.name) && matchesStatus(key, "apikey"),
      )
    : [];

  const shouldExpandApikey = isSearching || hasActiveFilter || showAllApikey;
  const visibleApikeyEntries = shouldExpandApikey
    ? apikeyEntries
    : apikeyEntries.slice(0, APIKEY_INITIAL_VISIBLE);
  const hiddenApikeyCount = apikeyEntries.length - APIKEY_INITIAL_VISIBLE;

  const showCustomSection =
    isCategoryVisible("custom") &&
    (compatibleProviders.length > 0 ||
      anthropicCompatibleProviders.length > 0 ||
      (!isSearching && statusFilter === "all"));

  // The provider grid is built from static config, so a slow or failing
  // /api/providers read must not hold the page hostage. Show the skeleton
  // briefly (avoids a flash when the DB is warm) then render regardless;
  // connection badges populate as the data lands.
  if (loading) {
    return (
      <div className="flex flex-col gap-8">
        <CardSkeleton />
        <CardSkeleton />
      </div>
    );
  }

  if (loadError && !hasLoadedRef.current) {
    return (
      <div className="flex min-w-0 flex-col gap-4 px-1 sm:px-0">
        <div className="flex items-center justify-between gap-3 rounded-xl border border-red-500/40 bg-red-500/10 px-4 py-3 text-sm text-red-500">
          <div className="flex items-center gap-2 min-w-0">
            <span className="material-symbols-outlined text-[18px] shrink-0">error</span>
            <span className="truncate">{loadError}</span>
          </div>
          <Button size="sm" variant="secondary" onClick={() => fetchProvidersData({ force: true })}>
            Retry
          </Button>
        </div>
      </div>
    );
  }

  const hasAnyResult =
    oauthEntries.length > 0 ||
    freeEntries.length > 0 ||
    freeTierEntries.length > 0 ||
    apikeyEntries.length > 0 ||
    webCookieEntries.length > 0 ||
    compatibleProviders.length > 0 ||
    anthropicCompatibleProviders.length > 0;

  const statusOptions = [
    { id: "all", label: "All" },
    { id: "connected", label: `Connected (${totalConnectedCount})` },
    { id: "unconnected", label: "Not Connected" },
  ];

  const categoryOptions = [
    { id: "all", label: "All Categories" },
    { id: "free", label: "Free" },
    { id: "paid", label: "Paid" },
    { id: "oauth", label: "OAuth" },
    { id: "cookie", label: "Cookies" },
    { id: "custom", label: "Custom" },
  ];

  return (
    <div className="flex min-w-0 flex-col gap-6 px-1 sm:px-0">
      {staleError && (
        <div className="flex items-center justify-between gap-3 rounded-xl border border-amber-500/40 bg-amber-500/10 px-4 py-2.5 text-xs text-amber-500">
          <div className="flex items-center gap-2 min-w-0">
            <span className="material-symbols-outlined text-[16px] shrink-0">warning</span>
            <span className="truncate">{staleError}</span>
          </div>
          <button
            type="button"
            onClick={() => fetchProvidersData({ force: true })}
            className="shrink-0 rounded-md border border-amber-500/40 px-2.5 py-1 text-xs font-medium hover:bg-amber-500/10"
          >
            Retry
          </button>
        </div>
      )}
      <div className="flex flex-col gap-3 rounded-xl border border-border bg-surface/60 p-3 sm:flex-row sm:items-center sm:justify-between">
        <div className="flex flex-wrap items-center gap-2">
          <div
            className="inline-flex rounded-lg border border-border bg-bg p-0.5"
            role="group"
            aria-label="Filter by connection status"
          >
            {statusOptions.map((opt) => {
              const active = statusFilter === opt.id;
              return (
                <button
                  key={opt.id}
                  type="button"
                  onClick={() => setStatusFilter(opt.id)}
                  className={`rounded-md px-2.5 py-1 text-xs font-medium transition-colors ${
                    active
                      ? "bg-primary text-white shadow-sm"
                      : "text-text-muted hover:text-text-main"
                  }`}
                >
                  {opt.label}
                </button>
              );
            })}
          </div>
          <div
            className="flex flex-wrap items-center gap-1.5"
            role="group"
            aria-label="Filter by provider category"
          >
            {categoryOptions.map((opt) => {
              const active = categoryFilter === opt.id;
              return (
                <button
                  key={opt.id}
                  type="button"
                  onClick={() => setCategoryFilter(opt.id)}
                  className={`rounded-md border px-2.5 py-1 text-xs font-medium transition-colors ${
                    active
                      ? "border-primary/60 bg-primary/10 text-primary"
                      : "border-border bg-bg text-text-muted hover:border-primary/30 hover:text-text-main"
                  }`}
                >
                  {opt.label}
                </button>
              );
            })}
          </div>
        </div>
        <div className="flex items-center justify-between gap-3 sm:justify-end">
          {hasActiveFilter && (
            <button
              type="button"
              onClick={() => {
                setStatusFilter("all");
                setCategoryFilter("all");
              }}
              className="text-xs font-medium text-text-muted underline-offset-2 transition-colors hover:text-text-main hover:underline"
            >
              Reset filters
            </button>
          )}
          <Link
            to="/dashboard/providers/health"
            className="inline-flex shrink-0 items-center gap-1 text-xs font-semibold text-text-muted transition-colors hover:text-primary"
          >
            <span className="material-symbols-outlined text-[15px]">monitor_heart</span>
            Provider Health
          </Link>
        </div>
      </div>

      {!hasAnyResult && (
        <div className="flex flex-col items-center gap-2 text-center py-8 border border-dashed border-border rounded-xl">
          <span className="material-symbols-outlined text-[32px] text-text-muted">
            search_off
          </span>
          <p className="text-text-muted text-sm">
            {statusFilter === "connected"
              ? "No connected providers match your current filters."
              : "No providers match your current search or filters."}
          </p>
          {hasActiveFilter && (
            <button
              type="button"
              onClick={() => {
                setStatusFilter("all");
                setCategoryFilter("all");
              }}
              className="mt-1 rounded-lg border border-border bg-bg px-3 py-1.5 text-xs font-medium text-text-main transition-colors hover:border-primary/50"
            >
              Clear filters
            </button>
          )}
        </div>
      )}

      {/* Custom Providers (OpenAI/Anthropic Compatible) — dynamic */}
      {showCustomSection && (
      <div className="flex flex-col gap-4">
        <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
          <h2 className="text-lg sm:text-xl font-semibold flex items-center gap-2 leading-tight">
            Custom Providers (OpenAI/Anthropic Compatible){" "}
          </h2>
          <div className="grid grid-cols-1 gap-2 sm:flex sm:w-auto">
            <Button
              size="sm"
              icon="add"
              onClick={() => setShowAddAnthropicCompatibleModal(true)}
              className="w-full sm:w-auto"
            >
              Add Anthropic Compatible
            </Button>
            <Button
              size="sm"
              variant="secondary"
              icon="add"
              onClick={() => setShowAddCompatibleModal(true)}
              className="w-full !bg-white !text-black hover:!bg-gray-100 sm:w-auto"
            >
              Add OpenAI Compatible
            </Button>
          </div>
        </div>
        {compatibleProviders.length === 0 &&
        anthropicCompatibleProviders.length === 0 ? (
          <div className="flex items-center justify-center gap-2 py-2 border border-dashed border-border rounded-xl text-text-muted text-sm">
            <span className="material-symbols-outlined text-[18px]">extension</span>
            <span>No custom providers — use buttons above to add OpenAI/Anthropic compatible endpoints</span>
          </div>
        ) : (
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 sm:gap-4 lg:grid-cols-3 xl:grid-cols-4">
            {[...compatibleProviders, ...anthropicCompatibleProviders].map(
              (info) => (
                <ApiKeyProviderCard
                  key={info.id}
                  providerId={info.id}
                  provider={info}
                  stats={getProviderStats(info.id, "apikey")}
                  health={healthByProvider[info.id]}
                  authType="compatible"
                  onToggle={(active) =>
                    handleToggleProvider(info.id, "apikey", active)
                  }
                />
              ),
            )}
          </div>
        )}
      </div>
      )}

      {/* OAuth Providers */}
      {oauthEntries.length > 0 && (
      <div className="flex flex-col gap-4">
        <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
          <h2 className="text-lg sm:text-xl font-semibold flex items-center gap-2 leading-tight">
            OAuth Providers
          </h2>
          <div className="flex w-full flex-col gap-2 sm:w-auto sm:flex-row sm:items-center">
            <ModelAvailabilityBadge />
            <button
              onClick={() => handleBatchTest("oauth")}
              disabled={!!testingMode}
              className={`flex w-full items-center justify-center gap-1.5 rounded-lg border px-3 py-2 text-xs font-medium transition-colors sm:w-auto sm:py-1.5 ${
                testingMode === "oauth"
                  ? "bg-primary/20 border-primary/40 text-primary animate-pulse"
                  : "bg-bg border-border text-text-muted hover:text-text-main hover:border-primary/40"
              }`}
              title="Test all OAuth connections"
              aria-label="Test all OAuth connections"
            >
              <span
                className={`material-symbols-outlined text-[14px]${testingMode === "oauth" ? " motion-safe:animate-spin" : ""}`}
              >
                {testingMode === "oauth" ? "progress_activity" : "play_arrow"}
              </span>
              {testingMode === "oauth" ? "Testing..." : "Test All"}
            </button>
          </div>
        </div>
        <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 sm:gap-4 lg:grid-cols-3 xl:grid-cols-4">
          {oauthEntries.map(([key, info]) => (
            <ProviderCard
              key={key}
              providerId={key}
              provider={info}
              stats={getProviderStats(key, "oauth")}
              health={healthByProvider[key]}
              authType="oauth"
              onToggle={(active) => handleToggleProvider(key, "oauth", active)}
            />
          ))}
        </div>
      </div>
      )}

      {/* Free Tier Providers */}
      {(freeEntries.length > 0 || freeTierEntries.length > 0) && (
      <div className="flex flex-col gap-4">
        <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
          <h2 className="text-lg sm:text-xl font-semibold flex items-center gap-2 leading-tight">
            Free Tier Providers
          </h2>
          <button
            onClick={() => handleBatchTest("free")}
            disabled={!!testingMode}
            className={`flex w-full items-center justify-center gap-1.5 rounded-lg border px-3 py-2 text-xs font-medium transition-colors sm:w-auto sm:py-1.5 ${
              testingMode === "free"
                ? "bg-primary/20 border-primary/40 text-primary animate-pulse"
                : "bg-bg border-border text-text-muted hover:text-text-main hover:border-primary/40"
            }`}
            title="Test all Free connections"
            aria-label="Test all Free provider connections"
          >
            <span
              className={`material-symbols-outlined text-[14px]${testingMode === "free" ? " motion-safe:animate-spin" : ""}`}
            >
              {testingMode === "free" ? "progress_activity" : "play_arrow"}
            </span>
            {testingMode === "free" ? "Testing..." : "Test All"}
          </button>
        </div>
        <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 sm:gap-4 lg:grid-cols-3 xl:grid-cols-4">
          {freeEntries.map(([key, info]) => (
            <ProviderCard
              key={key}
              providerId={key}
              provider={info}
              stats={getProviderStats(key, "oauth")}
              health={healthByProvider[key]}
              authType="free"
              onToggle={(active) => handleToggleProvider(key, "oauth", active)}
            />
          ))}
          {freeTierEntries.map(([key, info]) => (
            <ApiKeyProviderCard
              key={key}
              providerId={key}
              provider={info}
              stats={getProviderStats(key, "apikey")}
              health={healthByProvider[key]}
              authType="apikey"
              onToggle={(active) => handleToggleProvider(key, "apikey", active)}
            />
          ))}
        </div>
      </div>
      )}

      {/* API Key Providers — fixed list */}
      {apikeyEntries.length > 0 && (
      <div className="flex flex-col gap-4">
        <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
          <h2 className="text-lg sm:text-xl font-semibold flex items-center gap-2 leading-tight">
            API Key Providers{" "}
          </h2>
          <button
            onClick={() => handleBatchTest("apikey")}
            disabled={!!testingMode}
            className={`flex w-full items-center justify-center gap-1.5 rounded-lg border px-3 py-2 text-xs font-medium transition-colors sm:w-auto sm:py-1.5 ${
              testingMode === "apikey"
                ? "bg-primary/20 border-primary/40 text-primary animate-pulse"
                : "bg-bg border-border text-text-muted hover:text-text-main hover:border-primary/40"
            }`}
            title="Test all API Key connections"
            aria-label="Test all API Key connections"
          >
            <span
              className={`material-symbols-outlined text-[14px]${testingMode === "apikey" ? " motion-safe:animate-spin" : ""}`}
            >
              {testingMode === "apikey" ? "progress_activity" : "play_arrow"}
            </span>
            {testingMode === "apikey" ? "Testing..." : "Test All"}
          </button>
        </div>
        <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 sm:gap-4 lg:grid-cols-3 xl:grid-cols-4">
          {visibleApikeyEntries.map(([key, info]) => (
            <ApiKeyProviderCard
              key={key}
              providerId={key}
              provider={info}
              stats={getProviderStats(key, "apikey")}
              health={healthByProvider[key]}
              authType="apikey"
              onToggle={(active) => handleToggleProvider(key, "apikey", active)}
            />
          ))}
        </div>
        {!shouldExpandApikey && hiddenApikeyCount > 0 && (
          <button
            onClick={() => setShowAllApikey(true)}
            className="flex w-full items-center justify-center gap-1.5 rounded-lg border border-dashed border-primary/40 px-3 py-2.5 text-sm font-medium text-primary transition-colors hover:border-primary hover:bg-primary/5"
          >
            <span className="material-symbols-outlined text-[16px]">expand_more</span>
            Show all {apikeyEntries.length} providers
          </button>
        )}
      </div>
      )}

      {/* Web Cookie Providers — use browser subscription cookie instead of API key */}
      {webCookieEntries.length > 0 && (
      <div className="flex flex-col gap-4">
        <div className="flex items-center justify-between">
          <h2 className="text-xl font-semibold flex items-center gap-2">
            Web Cookie Providers{" "}
          </h2>
        </div>
        <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4 gap-4">
          {webCookieEntries.map(([key, info]) => (
            <ApiKeyProviderCard
              key={key}
              providerId={key}
              provider={info}
              stats={getProviderStats(key, "apikey")}
              health={healthByProvider[key]}
              authType="apikey"
              onToggle={(active) => handleToggleProvider(key, "apikey", active)}
            />
          ))}
        </div>
      </div>
      )}

      <AddOpenAICompatibleModal
        isOpen={showAddCompatibleModal}
        onClose={() => setShowAddCompatibleModal(false)}
        onCreated={(node) => {
          setProviderNodes((prev) => [...prev, node]);
          setShowAddCompatibleModal(false);
        }}
      />
      <AddAnthropicCompatibleModal
        isOpen={showAddAnthropicCompatibleModal}
        onClose={() => setShowAddAnthropicCompatibleModal(false)}
        onCreated={(node) => {
          setProviderNodes((prev) => [...prev, node]);
          setShowAddAnthropicCompatibleModal(false);
        }}
      />

      {/* Test Results Modal */}
      {testResults && (
        <div
          className="fixed inset-0 z-50 flex items-start justify-center px-3 pt-[6vh] sm:pt-[10vh]"
          onClick={() => setTestResults(null)}
        >
          <div className="absolute inset-0 bg-black/60 backdrop-blur-sm" />
          <div
            className="relative bg-surface border border-border rounded-xl w-full max-w-[600px] max-h-[86vh] sm:max-h-[80vh] overflow-y-auto shadow-2xl"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="sticky top-0 z-10 flex items-center justify-between px-5 py-3 border-b border-border bg-surface/95 backdrop-blur-sm rounded-t-xl">
              <h3 className="font-semibold">Test Results</h3>
              <button
                onClick={() => setTestResults(null)}
                className="p-1 rounded-lg hover:bg-bg text-text-muted hover:text-text-main transition-colors"
                aria-label="Close test results"
              >
                <span className="material-symbols-outlined text-lg">close</span>
              </button>
            </div>
            <div className="p-5">
              <ProviderTestResultsView
                results={testResults}
                onRetry={testResults?.mode ? () => handleBatchTest(testResults.mode, testResults.providerId || null) : undefined}
              />
            </div>
          </div>
        </div>
      )}
    </div>
  );
}

function ProviderHealthBadge({ health }) {
  if (!health) return null;
  const display = {
    ok: { variant: "success", label: "Healthy" },
    warning: { variant: "warning", label: "Check" },
    error: { variant: "error", label: "Failing" },
    unknown: { variant: "default", label: "Untested" },
  }[health] || { variant: "default", label: "Untested" };
  return (
    <Badge variant={display.variant} size="sm" dot>
      {display.label}
    </Badge>
  );
}

ProviderHealthBadge.propTypes = {
  health: PropTypes.string,
};

function ProviderCard({ providerId, provider, stats, authType, onToggle, health }) {
  const { connected, error, errorCode, errorTime, allDisabled } = stats;
  const isNoAuth = !!provider.noAuth;

  const dotColors = {
    free: "bg-green-500",
    oauth: "bg-blue-500",
    apikey: "bg-amber-500",
    compatible: "bg-orange-500",
  };
  const dotLabels = {
    free: "Free",
    oauth: "OAuth",
    apikey: "API Key",
    compatible: "Compatible",
  };

  return (
    <Link to={`/dashboard/providers/${providerId}`} className="group min-w-0">
      <Card
        padding="xs"
        className={`h-full hover:bg-black/[0.01] dark:hover:bg-white/[0.01] transition-colors cursor-pointer ${allDisabled ? "opacity-50" : ""}`}
      >
        <div className="flex min-w-0 items-center justify-between gap-3">
          <div className="flex min-w-0 items-center gap-3">
            <div
              className="size-8 shrink-0 rounded-lg flex items-center justify-center"
              style={{
                backgroundColor: `${provider.color?.length > 7 ? provider.color : provider.color + "15"}`,
              }}
            >
              <ProviderIcon
                src={provider.id === "codebuddy" || provider.id === "cb" ? "/providers/codebuddy.svg" : `/providers/${provider.id}.png`}
                alt={provider.name}
                size={30}
                className="object-contain rounded-lg max-w-[32px] max-h-[32px]"
                fallbackText={
                  provider.textIcon || provider.id.slice(0, 2).toUpperCase()
                }
                fallbackColor={provider.color}
              />
            </div>
            <div className="min-w-0">
              <h3 className="truncate font-semibold">{provider.name}</h3>
              <div className="flex min-w-0 items-center gap-1.5 text-xs flex-wrap">
                {allDisabled ? (
                  <Badge variant="default" size="sm">
                    <span className="flex items-center gap-1">
                      <span className="material-symbols-outlined text-[12px]">
                        pause_circle
                      </span>
                      Disabled
                    </span>
                  </Badge>
                ) : isNoAuth ? (
                  <Badge variant="success" size="sm" dot>Ready</Badge>
                ) : (
                  <>
                    {getStatusDisplay(connected, error, errorCode)}
                    {errorTime && (
                      <span className="text-text-muted">{errorTime}</span>
                    )}
                  </>
                )}
                {!allDisabled && stats.total > 0 && (
                  <ProviderHealthBadge health={health} />
                )}
              </div>
            </div>
          </div>
          <div className="flex shrink-0 items-center gap-2">
            {stats.total > 0 && (
              <div
                className="opacity-100 transition-opacity sm:opacity-0 sm:group-hover:opacity-100"
                onClick={(e) => {
                  e.preventDefault();
                  e.stopPropagation();
                  onToggle(!allDisabled ? false : true);
                }}
              >
                <Toggle
                  size="sm"
                  checked={!allDisabled}
                  onChange={() => {}}
                  title={allDisabled ? "Enable provider" : "Disable provider"}
                />
              </div>
            )}
          </div>
        </div>
      </Card>
    </Link>
  );
}

ProviderCard.propTypes = {
  providerId: PropTypes.string.isRequired,
  provider: PropTypes.shape({
    id: PropTypes.string.isRequired,
    name: PropTypes.string.isRequired,
    color: PropTypes.string,
    textIcon: PropTypes.string,
  }).isRequired,
  stats: PropTypes.shape({
    connected: PropTypes.number,
    error: PropTypes.number,
    errorCode: PropTypes.string,
    errorTime: PropTypes.string,
  }).isRequired,
  health: PropTypes.string,
  authType: PropTypes.string,
  onToggle: PropTypes.func,
};

function ApiKeyProviderCard({
  providerId,
  provider,
  stats,
  authType,
  onToggle,
  health,
}) {
  const { connected, error, errorCode, errorTime, allDisabled } = stats;
  const isCompatible = providerId.startsWith(OPENAI_COMPATIBLE_PREFIX);
  const isAnthropicCompatible = providerId.startsWith(
    ANTHROPIC_COMPATIBLE_PREFIX,
  );

  const dotColors = {
    free: "bg-green-500",
    oauth: "bg-blue-500",
    apikey: "bg-amber-500",
    compatible: "bg-orange-500",
  };
  const dotLabels = {
    free: "Free",
    oauth: "OAuth",
    apikey: "API Key",
    compatible: "Compatible",
  };

  const getIconPath = () => {
    if (provider.id === "codebuddy" || provider.id === "cb") {
      return "/providers/codebuddy.svg";
    }
    if (isCompatible)
      return provider.apiType === "responses"
        ? "/providers/oai-r.png"
        : "/providers/oai-cc.png";
    if (isAnthropicCompatible) return "/providers/anthropic-m.png";
    return `/providers/${provider.id}.png`;
  };

  return (
    <Link to={`/dashboard/providers/${providerId}`} className="group min-w-0">
      <Card
        padding="xs"
        className={`h-full hover:bg-black/[0.01] dark:hover:bg-white/[0.01] transition-colors cursor-pointer ${allDisabled ? "opacity-50" : ""}`}
      >
        <div className="flex min-w-0 items-center justify-between gap-3">
          <div className="flex min-w-0 items-center gap-3">
            <div
              className="size-8 shrink-0 rounded-lg flex items-center justify-center"
              style={{
                backgroundColor: `${provider.color?.length > 7 ? provider.color : provider.color + "15"}`,
              }}
            >
              <ProviderIcon
                src={getIconPath()}
                alt={provider.name}
                size={30}
                className="object-contain rounded-lg max-w-[30px] max-h-[30px]"
                fallbackText={
                  provider.textIcon || provider.id.slice(0, 2).toUpperCase()
                }
                fallbackColor={provider.color}
              />
            </div>
            <div className="min-w-0">
              <h3 className="truncate font-semibold">{provider.name}</h3>
              <div className="flex min-w-0 items-center gap-1.5 text-xs flex-wrap">
                {allDisabled ? (
                  <Badge variant="default" size="sm">
                    <span className="flex items-center gap-1">
                      <span className="material-symbols-outlined text-[12px]">
                        pause_circle
                      </span>
                      Disabled
                    </span>
                  </Badge>
                ) : (
                  <>
                    {getStatusDisplay(connected, error, errorCode)}
                    {isCompatible && (
                      <Badge variant="default" size="sm">
                        {provider.apiType === "responses"
                          ? "Responses"
                          : "Chat"}
                      </Badge>
                    )}
                    {isAnthropicCompatible && (
                      <Badge variant="default" size="sm">
                        Messages
                      </Badge>
                    )}
                    {errorTime && (
                      <span className="text-text-muted">{errorTime}</span>
                    )}
                  </>
                )}
                {!allDisabled && stats.total > 0 && (
                  <ProviderHealthBadge health={health} />
                )}
              </div>
            </div>
          </div>
          <div className="flex shrink-0 items-center gap-2">
            {stats.total > 0 && (
              <div
                className="opacity-100 transition-opacity sm:opacity-0 sm:group-hover:opacity-100"
                onClick={(e) => {
                  e.preventDefault();
                  e.stopPropagation();
                  onToggle(!allDisabled ? false : true);
                }}
              >
                <Toggle
                  size="sm"
                  checked={!allDisabled}
                  onChange={() => {}}
                  title={allDisabled ? "Enable provider" : "Disable provider"}
                />
              </div>
            )}
          </div>
        </div>
      </Card>
    </Link>
  );
}

ApiKeyProviderCard.propTypes = {
  providerId: PropTypes.string.isRequired,
  provider: PropTypes.shape({
    id: PropTypes.string.isRequired,
    name: PropTypes.string.isRequired,
    color: PropTypes.string,
    textIcon: PropTypes.string,
    apiType: PropTypes.string,
  }).isRequired,
  stats: PropTypes.shape({
    connected: PropTypes.number,
    error: PropTypes.number,
    errorCode: PropTypes.string,
    errorTime: PropTypes.string,
  }).isRequired,
  health: PropTypes.string,
  authType: PropTypes.string,
  onToggle: PropTypes.func,
};

function AddOpenAICompatibleModal({ isOpen, onClose, onCreated }) {
  const [formData, setFormData] = useState({
    name: "",
    prefix: "",
    apiType: "chat",
    baseUrl: "https://api.openai.com/v1",
  });
  const [showAdvanced, setShowAdvanced] = useState(false);
  const [prefixTouched, setPrefixTouched] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [formError, setFormError] = useState(null);
  const [apiKey, setApiKey] = useState("");
  const [connectionName, setConnectionName] = useState("");
  const [checkModelId, setCheckModelId] = useState("");
  const [validating, setValidating] = useState(false);
  const [validationResult, setValidationResult] = useState(null);
  const [createdNode, setCreatedNode] = useState(null);
  const [importing, setImporting] = useState(false);
  const [importResult, setImportResult] = useState(null);

  const apiTypeOptions = [
    { value: "chat", label: "Chat Completions" },
    { value: "responses", label: "Responses API" },
  ];

  // Auto-generate a valid prefix from the provider name; the user can still
  // edit it in Advanced Settings (prefixTouched disables auto-generation).
  const slugifyPrefix = (name) =>
    (name || "").toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 40);
  const handleNameChange = (e) => {
    const name = e.target.value;
    setFormData((prev) => ({
      ...prev,
      name,
      prefix: prefixTouched ? prev.prefix : slugifyPrefix(name),
    }));
    if (formError) setFormError(null);
  };

  useEffect(() => {
    const defaultBaseUrl = "https://api.openai.com/v1";
    setFormData((prev) => ({ ...prev, baseUrl: defaultBaseUrl }));
  }, [formData.apiType]);

  const validateForm = () => {
    const errors = {};
    if (!formData.name.trim()) errors.name = "Provider name is required";
    if (!formData.baseUrl.trim()) errors.baseUrl = "Base URL is required";
    else {
      try {
        const u = new URL(formData.baseUrl.trim());
        if (!"http:".includes(u.protocol.slice(0, -1)) && u.protocol !== "http:" && u.protocol !== "https:") {
          errors.baseUrl = "URL must start with http:// or https://";
        }
      } catch {
        errors.baseUrl = "Enter a valid URL (e.g. https://api.example.com/v1)";
      }
    }
    if (!formData.prefix.trim()) errors.prefix = "Prefix is required";
    else if (!/^[a-z0-9][a-z0-9-]*$/.test(formData.prefix.trim())) {
      errors.prefix = "Use lowercase letters, numbers and dashes only";
    }
    return errors;
  };

  const handleSubmit = async () => {
    const errors = validateForm();
    if (Object.keys(errors).length > 0) {
      setFormError(Object.values(errors)[0]);
      return;
    }
    setSubmitting(true);
    setFormError(null);
    try {
      const res = await fetch("/api/provider-nodes", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          name: formData.name,
          prefix: formData.prefix,
          apiType: formData.apiType,
          baseUrl: formData.baseUrl,
          type: "openai-compatible",
        }),
      });
      const data = await res.json();
      if (res.ok) {
        setCreatedNode(data.node);
        onCreated(data.node);
      } else {
        setFormError(data.error || "Failed to create provider");
      }
    } catch (error) {
      console.log("Error creating OpenAI Compatible node:", error);
      setFormError("Network error while creating provider");
    } finally {
      setSubmitting(false);
    }
  };

  // Create the API-key connection for the new node, then import discovered
  // models (if the Test Connection step found any). Never overwrites an
  // existing connection — creation happens once, immediately after the node.
  const handleSaveConnectionAndImport = async (modelsToImport) => {
    if (!createdNode) return;
    setImporting(true);
    setImportResult(null);
    try {
      // 1. Save the API key as the node's connection (single allowed connection).
      const connRes = await fetch("/api/providers", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          provider: createdNode.id,
          name: connectionName.trim() || createdNode.name,
          apiKey: apiKey,
          testStatus: validationResult?.valid ? "active" : "unknown",
        }),
      });
      const connData = await connRes.json().catch(() => ({}));
      if (!connRes.ok && connRes.status !== 400) {
        setImportResult({ error: connData.error || "Failed to save API key" });
        return;
      }

      // 2. Import discovered models as manual aliases (skips duplicates).
      if (Array.isArray(modelsToImport) && modelsToImport.length > 0) {
        let imported = 0;
        const existing = {}; // filled from alias list below
        try {
          const aliasRes = await fetch("/api/models/alias");
          if (aliasRes.ok) Object.assign(existing, (await aliasRes.json()).aliases || {});
        } catch { /* proceed without dedupe list */ }
        const takenValues = new Set(Object.values(existing));
        const takenKeys = new Set(Object.keys(existing));
        for (const m of modelsToImport) {
          if (!m?.id) continue;
          const fullModel = `${createdNode.id}/${m.id}`;
          if (takenValues.has(fullModel)) continue;
          let alias = m.id.split("/").pop() || m.id;
          if (takenKeys.has(alias)) alias = `${createdNode.prefix}-${alias}`;
          if (takenKeys.has(alias)) continue;
          const put = await fetch("/api/models/alias", {
            method: "PUT",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ model: fullModel, alias }),
          });
          if (put.ok) {
            imported += 1;
            takenKeys.add(alias);
            takenValues.add(fullModel);
          }
        }
        setImportResult({ imported, total: modelsToImport.length });
      } else {
        setImportResult({ imported: 0, total: 0 });
      }
    } finally {
      setImporting(false);
    }
  };

  const handleValidate = async () => {
    setValidating(true);
    let settled = false;
    const fallbackId = window.setTimeout(() => {
      if (settled) return;
      settled = true;
      setValidationResult({ valid: false, error: "Validation timeout (>15s)" });
      setValidating(false);
    }, VALIDATION_TIMEOUT_MS + 500);
    try {
      const data = await fetchProviderNodeValidation({
        baseUrl: formData.baseUrl,
        apiKey: apiKey,
        type: "openai-compatible",
        modelId: checkModelId.trim() || undefined,
      });
      if (settled) return;
      settled = true;
      setValidationResult(data);
    } catch (error) {
      if (settled) return;
      settled = true;
      setValidationResult({
        valid: false,
        error: error.name === "AbortError" ? "Validation timeout (>15s)" : "Network error",
      });
    } finally {
      window.clearTimeout(fallbackId);
      if (settled) setValidating(false);
    }
  };

  // Helper to render validation result
  const renderValidationResult = () => {
    if (!validationResult) return null;
    const { valid, error, method } = validationResult;

    if (valid) {
      return (
        <>
          <Badge variant="success">Valid</Badge>
          {(method === "chat" || method === "messages") && (
            <span className="text-sm text-text-muted">
              (via inference test)
            </span>
          )}
        </>
      );
    }
    return (
      <div className="flex flex-col gap-1">
        <Badge variant="error">Invalid</Badge>
        {error && <span className="text-sm text-red-500">{error}</span>}
      </div>
    );
  };

  return (
    <Modal isOpen={isOpen} title="Add OpenAI Compatible" onClose={onClose}>
      <div className="flex flex-col gap-4">
        {!createdNode ? (
          <>
            <Input
              label="Provider Name"
              value={formData.name}
              onChange={handleNameChange}
              placeholder="My Provider"
              hint="A friendly label for this provider."
              error={formError && !formData.name.trim() ? formError : undefined}
            />
            <Input
              label="Base URL"
              value={formData.baseUrl}
              onChange={(e) => {
                setFormData({ ...formData, baseUrl: e.target.value });
                if (formError) setFormError(null);
              }}
              placeholder="https://api.openai.com/v1"
              hint="API endpoint, usually ending in /v1."
              error={formError && formData.baseUrl.trim() && !formData.name.trim() === false ? formError : undefined}
            />
            <Input
              label="API Key (optional)"
              type="password"
              value={apiKey}
              onChange={(e) => setApiKey(e.target.value)}
              placeholder="Leave empty for unauthenticated upstreams"
              hint="Only needed if the upstream requires auth. Kept server-side — it is never sent back to the browser."
            />

            {/* Advanced settings — the prefix and endpoint type most users can leave alone. */}
            <button
              type="button"
              onClick={() => setShowAdvanced((v) => !v)}
              className="flex items-center gap-1 text-xs text-text-muted hover:text-primary transition-colors"
            >
              <span className="material-symbols-outlined text-sm">{showAdvanced ? "expand_less" : "expand_more"}</span>
              Advanced Settings
            </button>
            {showAdvanced && (
              <div className="flex flex-col gap-4 border-l border-border pl-3">
                <Input
                  label="Provider Prefix"
                  value={formData.prefix}
                  onChange={(e) => {
                    setPrefixTouched(true);
                    setFormData({ ...formData, prefix: e.target.value.toLowerCase() });
                    if (formError) setFormError(null);
                  }}
                  placeholder="my-provider"
                  hint="Used as the provider prefix in model IDs (e.g. my-provider/gpt-4o)."
                />
                <Select
                  label="API Type"
                  options={apiTypeOptions}
                  value={formData.apiType}
                  onChange={(e) => setFormData({ ...formData, apiType: e.target.value })}
                  hint="Use Responses API only for endpoints exposing /responses."
                />
                <Input
                  label="Connection Name"
                  value={connectionName}
                  onChange={(e) => setConnectionName(e.target.value)}
                  placeholder={formData.name || "Default"}
                  hint="Label for the API-key connection created with this provider."
                />
              </div>
            )}

            {formError && (
              <p className="text-sm text-red-500">{formError}</p>
            )}

            <div className="flex flex-col gap-3 sm:flex-row sm:items-center">
              <Button
                onClick={handleValidate}
                disabled={validating || !formData.baseUrl.trim()}
                variant="secondary"
                className="w-full sm:w-auto"
              >
                {validating ? "Testing..." : "Test Connection"}
              </Button>
              {renderValidationResult()}
            </div>
            <Input
              label="Model ID (optional)"
              value={checkModelId}
              onChange={(e) => setCheckModelId(e.target.value)}
              placeholder="e.g. gpt-4, claude-3-opus"
              hint="If the provider lacks /models, set this to validate via a chat request."
            />

            <div className="flex flex-col gap-2 sm:flex-row">
              <Button
                onClick={handleSubmit}
                fullWidth
                disabled={
                  !formData.name.trim() ||
                  !formData.prefix.trim() ||
                  !formData.baseUrl.trim() ||
                  submitting
                }
              >
                {submitting ? "Creating..." : "Create Provider"}
              </Button>
              <Button onClick={onClose} variant="ghost" fullWidth>
                Cancel
              </Button>
            </div>
          </>
        ) : (
          <>
            <div className="flex items-center gap-2">
              <Badge variant="success">Created</Badge>
              <span className="text-sm">{createdNode.name}</span>
              <code className="text-xs text-text-muted font-mono bg-sidebar px-1.5 py-0.5 rounded">{createdNode.id}</code>
            </div>
            {validationResult?.valid && Array.isArray(validationResult.models) && validationResult.models.length > 0 && importResult === null && (
              <>
                <p className="text-sm text-text-muted">
                  Discovered {validationResult.models.length} models upstream. Import them now?
                </p>
                <div className="max-h-40 overflow-y-auto flex flex-col gap-1 bg-sidebar/40 rounded-lg p-2">
                  {validationResult.models.slice(0, 50).map((m) => (
                    <span key={m.id} className="text-xs font-mono truncate">{m.id}</span>
                  ))}
                </div>
                <Button onClick={() => handleSaveConnectionAndImport(validationResult.models)} disabled={importing} fullWidth icon="download">
                  {importing ? "Importing..." : `Save API Key & Import ${validationResult.models.length} Models`}
                </Button>
              </>
            )}
            {importResult && (
              <p className="text-sm text-text-muted">
                {importResult.error
                  ? `API key not saved: ${importResult.error}`
                  : importResult.total > 0
                    ? `Imported ${importResult.imported} of ${importResult.total} discovered models. Manage them on the provider page.`
                    : "Provider ready. Add models manually on the provider page (its upstream has no /models endpoint)."}
              </p>
            )}
            <Button onClick={onClose} fullWidth>
              {importResult ? "Done" : "Close"}
            </Button>
          </>
        )}
      </div>
    </Modal>
  );
}

AddOpenAICompatibleModal.propTypes = {
  isOpen: PropTypes.bool.isRequired,
  onClose: PropTypes.func.isRequired,
  onCreated: PropTypes.func.isRequired,
};

function AddAnthropicCompatibleModal({ isOpen, onClose, onCreated }) {
  const [formData, setFormData] = useState({
    name: "",
    prefix: "",
    baseUrl: "https://api.anthropic.com/v1",
  });
  const [submitting, setSubmitting] = useState(false);
  const [checkKey, setCheckKey] = useState("");
  const [checkModelId, setCheckModelId] = useState("");
  const [validating, setValidating] = useState(false);
  const [validationResult, setValidationResult] = useState(null); // { valid, error, method }

  useEffect(() => {
    if (isOpen) {
      setValidationResult(null);
      setCheckKey("");
      setCheckModelId("");
    }
  }, [isOpen]);

  const handleSubmit = async () => {
    if (
      !formData.name.trim() ||
      !formData.prefix.trim() ||
      !formData.baseUrl.trim()
    )
      return;
    setSubmitting(true);
    try {
      const res = await fetch("/api/provider-nodes", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          name: formData.name,
          prefix: formData.prefix,
          baseUrl: formData.baseUrl,
          type: "anthropic-compatible",
        }),
      });
      const data = await res.json();
      if (res.ok) {
        onCreated(data.node);
        setFormData({
          name: "",
          prefix: "",
          baseUrl: "https://api.anthropic.com/v1",
        });
        setCheckKey("");
        setValidationResult(null);
      }
    } catch (error) {
      console.log("Error creating Anthropic Compatible node:", error);
    } finally {
      setSubmitting(false);
    }
  };

  const handleValidate = async () => {
    setValidating(true);
    let settled = false;
    const fallbackId = window.setTimeout(() => {
      if (settled) return;
      settled = true;
      setValidationResult({ valid: false, error: "Validation timeout (>15s)" });
      setValidating(false);
    }, VALIDATION_TIMEOUT_MS + 500);
    try {
      const data = await fetchProviderNodeValidation({
        baseUrl: formData.baseUrl,
        apiKey: checkKey,
        type: "anthropic-compatible",
        modelId: checkModelId.trim() || undefined,
      });
      if (settled) return;
      settled = true;
      setValidationResult(data);
    } catch (error) {
      if (settled) return;
      settled = true;
      setValidationResult({
        valid: false,
        error: error.name === "AbortError" ? "Validation timeout (>15s)" : "Network error",
      });
    } finally {
      window.clearTimeout(fallbackId);
      if (settled) setValidating(false);
    }
  };

  // Helper to render validation result
  const renderValidationResult = () => {
    if (!validationResult) return null;
    const { valid, error, method } = validationResult;

    if (valid) {
      return (
        <>
          <Badge variant="success">Valid</Badge>
          {(method === "chat" || method === "messages") && (
            <span className="text-sm text-text-muted">
              (via inference test)
            </span>
          )}
        </>
      );
    }
    return (
      <div className="flex flex-col gap-1">
        <Badge variant="error">Invalid</Badge>
        {error && <span className="text-sm text-red-500">{error}</span>}
      </div>
    );
  };

  return (
    <Modal isOpen={isOpen} title="Add Anthropic Compatible" onClose={onClose}>
      <div className="flex flex-col gap-4">
        <Input
          label="Name"
          value={formData.name}
          onChange={(e) => setFormData({ ...formData, name: e.target.value })}
          placeholder="Anthropic Compatible (Prod)"
          hint="Required. A friendly label for this node."
        />
        <Input
          label="Prefix"
          value={formData.prefix}
          onChange={(e) => setFormData({ ...formData, prefix: e.target.value })}
          placeholder="ac-prod"
          hint="Required. Used as the provider prefix for model IDs."
        />
        <Input
          label="Base URL"
          value={formData.baseUrl}
          onChange={(e) =>
            setFormData({ ...formData, baseUrl: e.target.value })
          }
          placeholder="https://api.anthropic.com/v1"
          hint="Use the base URL (ending in /v1) for your Anthropic-compatible API. The system will append /messages."
        />
        <Input
          label="API Key (for Check)"
          type="password"
          value={checkKey}
          onChange={(e) => setCheckKey(e.target.value)}
        />
        <Input
          label="Model ID (optional)"
          value={checkModelId}
          onChange={(e) => setCheckModelId(e.target.value)}
          placeholder="e.g. claude-3-opus"
          hint="If provider lacks /models endpoint, enter a model ID to validate via chat/completions instead."
        />
        <div className="flex flex-col gap-3 sm:flex-row sm:items-center">
          <Button
            onClick={handleValidate}
            disabled={!checkKey || validating || !formData.baseUrl.trim()}
            variant="secondary"
            className="w-full sm:w-auto"
          >
            {validating ? "Checking..." : "Check"}
          </Button>
          {renderValidationResult()}
        </div>
        <div className="flex flex-col gap-2 sm:flex-row">
          <Button
            onClick={handleSubmit}
            fullWidth
            disabled={
              !formData.name.trim() ||
              !formData.prefix.trim() ||
              !formData.baseUrl.trim() ||
              submitting
            }
          >
            {submitting ? "Creating..." : "Create"}
          </Button>
          <Button onClick={onClose} variant="ghost" fullWidth>
            Cancel
          </Button>
        </div>
      </div>
    </Modal>
  );
}

AddAnthropicCompatibleModal.propTypes = {
  isOpen: PropTypes.bool.isRequired,
  onClose: PropTypes.func.isRequired,
  onCreated: PropTypes.func.isRequired,
};

function ProviderTestResultsView({ results, onRetry }) {
  if (results.error && !results.results) {
    return (
      <div className="text-center py-6 flex flex-col items-center gap-3">
        <span className="material-symbols-outlined text-red-500 text-[32px] block">
          error
        </span>
        <p className="text-sm text-red-400">{results.error}</p>
        {onRetry && (
          <Button size="sm" variant="secondary" icon="refresh" onClick={onRetry}>
            Retry
          </Button>
        )}
      </div>
    );
  }

  const { summary, mode } = results;
  const items = results.results || [];
  const modeLabel =
    {
      oauth: "OAuth",
      free: "Free",
      apikey: "API Key",
      compatible: "Compatible",
      provider: "Provider",
      all: "All",
    }[mode] || mode;

  return (
    <div className="flex min-w-0 flex-col gap-3">
      {summary && (
        <div className="flex flex-wrap items-center gap-2 text-xs mb-1 sm:gap-2.5">
          <span className="text-text-muted font-medium">{modeLabel} Test</span>
          <span className="inline-flex items-center gap-1 px-2 py-0.5 rounded bg-emerald-500/15 text-emerald-400 font-medium">
            <span className="material-symbols-outlined text-[13px]" aria-hidden="true">check_circle</span>
            {summary.passed ?? 0} passed
          </span>
          {(summary.failed ?? 0) > 0 && (
            <span className="inline-flex items-center gap-1 px-2 py-0.5 rounded bg-red-500/15 text-red-400 font-medium">
              <span className="material-symbols-outlined text-[13px]" aria-hidden="true">cancel</span>
              {summary.failed} failed
            </span>
          )}
          {(summary.authIssues ?? 0) > 0 && (
            <span className="inline-flex items-center gap-1 px-2 py-0.5 rounded bg-amber-500/15 text-amber-400 font-medium">
              <span className="material-symbols-outlined text-[13px]" aria-hidden="true">warning</span>
              {summary.authIssues} auth/quota
            </span>
          )}
          {(summary.inconclusive ?? 0) > 0 && (
            <span className="inline-flex items-center gap-1 px-2 py-0.5 rounded bg-indigo-500/15 text-indigo-400 font-medium">
              <span className="material-symbols-outlined text-[13px]" aria-hidden="true">help</span>
              {summary.inconclusive} inconclusive
            </span>
          )}
          <span className="text-text-muted sm:ml-auto">
            {summary.total} tested
          </span>
          {onRetry && (
            <button
              type="button"
              onClick={onRetry}
              className="rounded border border-border px-2 py-0.5 text-[11px] text-text-muted hover:text-primary hover:border-primary/40"
            >
              Retry
            </button>
          )}
        </div>
      )}
      {items.map((r, i) => {
        const errorCode = r.diagnosis?.type || (r.valid ? null : "error");
        const isAuth = errorCode === "auth_error" || errorCode === "billing_quota" || errorCode === "rate_limited";
        const isInconclusive = errorCode === "timeout" || errorCode === "network_error" || errorCode === "upstream_error";
        const tone = r.valid
          ? { icon: "check_circle", textCls: "text-emerald-500", chipCls: "bg-emerald-500/15 text-emerald-400", label: "OK" }
          : isAuth
          ? { icon: "warning", textCls: "text-amber-500", chipCls: "bg-amber-500/15 text-amber-400", label: errorCode.toUpperCase() }
          : isInconclusive
          ? { icon: "help", textCls: "text-indigo-400", chipCls: "bg-indigo-500/15 text-indigo-400", label: errorCode.toUpperCase() }
          : { icon: "cancel", textCls: "text-red-500", chipCls: "bg-red-500/15 text-red-400", label: String(errorCode || "ERROR").toUpperCase() };
        const diagMsg = r.diagnosis?.message || r.error || "";
        return (
          <div
            key={r.connectionId || i}
            className="flex min-w-0 flex-wrap items-center gap-2 rounded-lg bg-black/[0.03] px-3 py-2 text-xs dark:bg-white/[0.03] sm:flex-nowrap"
          >
            <span
              className={`material-symbols-outlined text-[16px] ${tone.textCls}`}
              aria-hidden="true"
            >
              {tone.icon}
            </span>
            <div className="min-w-0 flex-[1_1_160px]">
              <div>
                <span className="block truncate font-medium sm:inline">
                  {r.connectionName}
                </span>
                <span className="block truncate text-text-muted sm:ml-1.5 sm:inline">
                  ({r.provider})
                </span>
              </div>
              {diagMsg && !r.valid && (
                <p className={`truncate text-[11px] ${tone.textCls}`} title={diagMsg}>
                  {diagMsg}
                </p>
              )}
            </div>
            {r.latencyMs !== undefined && (
              <span className="shrink-0 text-text-muted font-mono tabular-nums">
                {r.latencyMs}ms
              </span>
            )}
            <span
              className={`shrink-0 text-[10px] uppercase font-bold px-1.5 py-0.5 rounded ${tone.chipCls}`}
            >
              {tone.label}
            </span>
          </div>
        );
      })}
      {items.length === 0 && (
        <div className="text-center py-4 text-text-muted text-sm">
          No active connections found for this group.
        </div>
      )}
    </div>
  );
}

ProviderTestResultsView.propTypes = {
  results: PropTypes.shape({
    mode: PropTypes.string,
    providerId: PropTypes.string,
    results: PropTypes.array,
    summary: PropTypes.shape({
      total: PropTypes.number,
      passed: PropTypes.number,
      failed: PropTypes.number,
      authIssues: PropTypes.number,
      inconclusive: PropTypes.number,
    }),
    error: PropTypes.string,
  }).isRequired,
  onRetry: PropTypes.func,
};
