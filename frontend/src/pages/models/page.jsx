import { useState, useEffect, useMemo, useCallback, useRef, startTransition } from "react";
import { Link } from "react-router-dom";
import { AI_PROVIDERS, getProviderAlias } from "@/shared/constants/providers";
import { getModelsByProviderId } from "@/shared/constants/models";
import { useCopyToClipboard } from "@/shared/hooks/useCopyToClipboard";
import { ConfirmModal, Modal, Skeleton, Spinner } from "@/shared/components";
import { matchesStatusFilter } from "@/shared/utils/modelEligibility";
import { classifyModelTestState, isConfirmedModelFailure } from "@/shared/utils/modelTestStatus";
import { buildActiveModelCatalog, normalizeProviderKey, READY_NO_AUTH_PROVIDER_IDS } from "@/shared/utils/activeModelCatalog";
import { modelPrimaryLabel, hasDistinctDisplayName } from "@/shared/utils/modelDisplay";
import { cachedJson, invalidateCache } from "@/shared/utils/cachedJson";
import ModelBatchTest from "../providers/components/ModelBatchTest";
import AutoTestPanel from "./components/AutoTestPanel";

const CATEGORY_BADGE = {
  image: { label: "IMAGE", cls: "text-purple-400 bg-purple-500/10" },
  video: { label: "VIDEO", cls: "text-orange-400 bg-orange-500/10" },
  tts: { label: "TTS", cls: "text-emerald-400 bg-emerald-500/10" },
  stt: { label: "STT", cls: "text-cyan-400 bg-cyan-500/10" },
  embedding: { label: "EMBED", cls: "text-indigo-400 bg-indigo-500/10" },
  search: { label: "SEARCH", cls: "text-amber-400 bg-amber-500/10" },
};

const MODEL_TYPE_FILTERS = [
  ["chat", "Chat"],
  ["all", "All Types"],
  ["image", "Text to Image"],
  ["tts", "Text To Speech"],
  ["stt", "Speech To Text"],
  ["embedding", "Embedding"],
  ["video", "Video"],
  ["search", "Web Fetch & Search"],
];
const TESTABLE_CATEGORIES = new Set(["chat", "image", "tts", "stt", "embedding", "video", "search"]);

function testKindOfCategory(category) {
  return category === "chat" ? "llm" : category;
}

// Server record -> card status. `not_configured` is deliberately its own grey
// state: the provider had no usable connection, so the model itself was never
// judged. `deprecated` is a 404 that named the model (amber, counted as failed).
function testStatusFromRecord(record) {
  if (!record || typeof record !== "object") return "untested";
  if (record.status === "passed") return "ok";
  if (record.status === "deprecated") return "deprecated";
  if (record.status === "not_configured") return "not_configured";
  if (record.status === "not_applicable") return "not_applicable";
  if (record.status === "failed" || record.status === "timeout") return "error";
  return "untested";
}

function statusFromPingResult(data) {
  if (data?.ok) return "passed";
  if (data?.errorCode === "not_configured") return "not_configured";
  if (data?.errorCode === "not_applicable") return "not_applicable";
  const message = String(data?.error || "");
  if (/no active credentials|no credentials for|not configured|missing api key/i.test(message)) return "not_configured";
  if (/not supported for model kind|not applicable/i.test(message)) return "not_applicable";
  if ((data?.status === 404 || data?.statusCode === 404) && /model/i.test(message)) return "deprecated";
  return "failed";
}

function describeTestRecord(record) {
  if (!record || typeof record !== "object") return "";
  const parts = [];
  const connection = record.connectionName || record.connectionId;
  if (connection) parts.push(`Connection: ${connection}`);
  if (record.upstreamModel) parts.push(`Upstream: ${record.upstreamModel}`);
  if (record.statusCode) parts.push(`HTTP ${record.statusCode}`);
  if (Number(record.attemptCount) > 1) parts.push(`${record.attemptCount} attempts`);
  if (record.errorMessage) parts.push(record.errorMessage);
  else if (record.latencyMs != null) parts.push(`${record.latencyMs}ms`);
  return parts.join(" · ");
}

// ── Compatibility modal ──────────────────────────────────────
const CAPABILITY_LABELS = {
  tools: "Tool calling",
  vision: "Vision",
  jsonSchema: "JSON schema",
  reasoning: "Reasoning",
  streaming: "Streaming",
};

const CAPABILITY_FILTERS = [
  ["tools", "Tools"],
  ["vision", "Vision"],
  ["jsonSchema", "JSON"],
  ["reasoning", "Reasoning"],
];

const SOURCE_STYLE = {
  probe: "text-green-500 border-green-500/40 bg-green-500/10",
  provider: "text-primary border-primary/40 bg-primary/10",
  static: "text-text-main border-border bg-sidebar",
  catalog: "text-amber-500 border-amber-500/40 bg-amber-500/10",
  unknown: "text-text-muted border-border bg-sidebar",
};

function SourceBadge({ source, confidence }) {
  if (!source) return <span className="text-[9px] px-1.5 py-0.5 rounded border border-border text-text-muted">unknown</span>;
  return (
    <span
      className={`text-[9px] px-1.5 py-0.5 rounded border ${SOURCE_STYLE[source] || SOURCE_STYLE.unknown}`}
      title={typeof confidence === "number" && confidence < 1 ? `Matched with ${Math.round(confidence * 100)}% confidence` : undefined}
    >
      {source}{typeof confidence === "number" && confidence < 1 ? ` ${Math.round(confidence * 100)}%` : ""}
    </span>
  );
}

function formatTokens(value) {
  if (value === null || value === undefined || !Number.isFinite(Number(value))) return "unknown";
  const n = Number(value);
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(n % 1_000_000 === 0 ? 0 : 1)}M`;
  if (n >= 1_000) return `${Math.round(n / 1_000)}k`;
  return String(n);
}

function formatPrice(value) {
  if (value === null || value === undefined || !Number.isFinite(Number(value))) return "unknown";
  const n = Number(value);
  if (n === 0) return "$0";
  return `$${n >= 1 ? n.toFixed(2) : n.toPrecision(3)}`;
}

function formatWhen(value) {
  if (!value) return null;
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return String(value);
  return date.toLocaleString();
}

function useNow(active) {
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    if (!active) return;
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [active]);
  return now;
}

function countdownText(until, now) {
  const target = new Date(until).getTime();
  if (!Number.isFinite(target)) return null;
  const remaining = target - now;
  if (remaining <= 0) return "now";
  const seconds = Math.ceil(remaining / 1000);
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  return `${minutes}m ${seconds % 60}s`;
}

function StatCard({ title, value, provenance, note }) {
  const entryValue = provenance || null;
  return (
    <div className="rounded-xl border border-border bg-sidebar p-3 flex flex-col gap-1">
      <span className="text-[10px] uppercase tracking-wide text-text-muted">{title}</span>
      <span className={`text-sm font-mono ${value === "unknown" ? "text-text-muted" : "text-text-main"}`}>{value}</span>
      <div className="flex items-center gap-1 flex-wrap">
        <SourceBadge source={entryValue?.source} confidence={entryValue?.confidence} />
        {note && <span className="text-[9px] text-text-muted">{note}</span>}
      </div>
    </div>
  );
}

function CompatibilityModal({ entry, onClose }) {
  const { copied, copy } = useCopyToClipboard();
  const [data, setData] = useState(null);
  const [error, setError] = useState(null);
  const [reloadKey, setReloadKey] = useState(0);
  const [testing, setTesting] = useState(false);
  const [testNotice, setTestNotice] = useState(null);
  const [usedBy, setUsedBy] = useState({ aliases: [], combos: [] });
  const probeKind = testKindOfCategory(entry.category);

  const load = useCallback(async () => {
    setError(null);
    try {
      const query = new URLSearchParams({
        fullModel: entry.fullModel,
        kind: probeKind,
        hidden: entry.hidden ? "1" : "0",
      });
      const res = await fetch(`/api/models/compatibility?${query.toString()}`, { cache: "no-store" });
      if (!res.ok) throw new Error(`Compatibility request failed (HTTP ${res.status})`);
      const body = await res.json();
      setData(body);
    } catch (err) {
      setError(err?.message || "Could not load compatibility data");
    }
  }, [entry.fullModel, entry.hidden, probeKind]);

  useEffect(() => { load(); }, [load, reloadKey]);

  useEffect(() => {
    let cancelled = false;
    (async () => {
      try {
        const [aliasRes, comboRes] = await Promise.all([
          fetch("/api/models/alias", { cache: "no-store" }),
          fetch("/api/combos", { cache: "no-store" }),
        ]);
        const aliases = aliasRes.ok ? (await aliasRes.json().catch(() => ({}))).aliases || {} : {};
        const combos = comboRes.ok ? (await comboRes.json().catch(() => ({}))).combos || [] : [];
        const aliasNames = Object.entries(aliases)
          .filter(([, target]) => target === entry.fullModel)
          .map(([name]) => name);
        const comboNames = combos
          .filter((combo) => (combo.models || []).some((member) => (
            (typeof member === "string" ? member : member?.model || member?.fullModel) === entry.fullModel
          )))
          .map((combo) => combo.name)
          .filter(Boolean);
        if (!cancelled) setUsedBy({ aliases: aliasNames, combos: comboNames });
      } catch {
        if (!cancelled) setUsedBy({ aliases: [], combos: [] });
      }
    })();
    return () => { cancelled = true; };
  }, [entry.fullModel]);

  const metadata = data?.metadata || null;
  const locks = data?.locks || [];
  const ticking = locks.some((lock) => lock.until) || data?.connections?.some((c) => c.usage?.rateLimitedUntil);
  const now = useNow(ticking);

  const handleTestNow = useCallback(async () => {
    setTesting(true);
    setTestNotice(null);
    try {
      const res = await fetch("/api/models/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ model: entry.fullModel, kind: probeKind }),
      });
      const result = await res.json().catch(() => ({}));
      setTestNotice(result?.ok
        ? `Probe passed in ${result.latencyMs ?? "?"}ms.`
        : `Probe failed: ${String(result?.error || "no answer").slice(0, 160)}`);
      setReloadKey((key) => key + 1);
    } catch (err) {
      setTestNotice(err?.message || "Probe request failed");
    } finally {
      setTesting(false);
    }
  }, [entry.fullModel, probeKind]);

  const readiness = data?.readiness || null;
  const failingChecks = (readiness?.checks || []).filter((check) => !check.ok);
  const pricing = metadata?.pricing?.value || null;
  const contextValue = metadata?.contextLength?.value;
  const maxOutputValue = metadata?.maxOutputTokens?.value;
  const modalities = metadata?.modalities?.value;
  const kindValue = metadata?.kind?.value || data?.model?.kind || "unknown";
  const capabilities = metadata?.capabilities || {};

  return (
    <Modal isOpen title={`Compatibility — ${entry.fullModel}`} onClose={onClose}>
      <div className="flex flex-col gap-4 max-h-[78vh] overflow-y-auto pr-1">
        {/* 1. Header + readiness */}
        <div className="rounded-xl border border-border bg-card p-3">
          <div className="flex items-start gap-2 flex-wrap">
            <div className="min-w-0 flex-1">
              <p className="text-sm font-mono text-text-main break-all">{entry.fullModel}</p>
              <p className="text-[11px] text-text-muted mt-0.5">
                {data?.provider?.name || entry.providerId} · kind: <span className="font-mono">{kindValue}</span>
              </p>
            </div>
            {readiness ? (
              <span className={`text-[10px] font-semibold px-2 py-1 rounded-lg border ${readiness.status === "ready"
                ? "text-green-500 border-green-500/40 bg-green-500/10"
                : readiness.status === "needs_key" || readiness.status === "needs_connection"
                  ? "text-amber-500 border-amber-500/40 bg-amber-500/10"
                  : "text-text-muted border-border bg-sidebar"}`}>
                {readiness.status.replace(/_/g, " ")}
              </span>
            ) : (
              <span className="text-[10px] text-text-muted">checking…</span>
            )}
          </div>
          <p className="text-xs text-text-muted mt-2">{readiness?.reason || (error ? "Readiness could not be computed." : "Checking readiness…")}</p>
          {error && (
            <div className="mt-2 text-xs text-red-500 flex items-center gap-2">
              {error}
              <button type="button" onClick={() => setReloadKey((key) => key + 1)} className="underline hover:text-red-400">Retry</button>
            </div>
          )}
        </div>

        {/* 2. Stat cards with source badges */}
        <div className="grid grid-cols-2 md:grid-cols-4 gap-2">
          <StatCard title="Context window" value={formatTokens(contextValue)} provenance={metadata?.contextLength} />
          <StatCard title="Max output" value={formatTokens(maxOutputValue)} provenance={metadata?.maxOutputTokens} />
          <StatCard
            title="Pricing / 1M"
            value={pricing ? `${formatPrice(pricing.input)} in · ${formatPrice(pricing.output)} out` : "unknown"}
            provenance={metadata?.pricing}
          />
          <StatCard
            title="Modalities"
            value={modalities ? `${(modalities.input || []).join(", ") || "?"} → ${(modalities.output || []).join(", ") || "?"}` : "unknown"}
            provenance={metadata?.modalities}
          />
        </div>

        {/* 3. Last probe */}
        <div className="rounded-xl border border-border bg-card p-3 flex flex-col gap-2">
          <div className="flex items-center gap-2 flex-wrap">
            <p className="text-xs font-semibold mr-auto">Last probe</p>
            <button type="button" onClick={() => copy(data?.probe?.curl || entry.fullModel, `compat-${entry.key}`)} className="text-[10px] text-text-muted hover:text-primary flex items-center gap-1">
              <span className="material-symbols-outlined text-sm">{copied === `compat-${entry.key}` ? "check" : "content_copy"}</span> Copy curl
            </button>
            <button type="button" onClick={handleTestNow} disabled={testing} className="text-[10px] px-2 py-1 rounded-lg border border-border text-text-muted hover:text-primary hover:border-primary/40 disabled:opacity-40 flex items-center gap-1">
              <span className="material-symbols-outlined text-sm" style={testing ? { animation: "spin 1s linear infinite" } : undefined}>{testing ? "progress_activity" : "play_arrow"}</span> Test now
            </button>
          </div>
          {data?.lastProbe ? (
            <div className="text-xs text-text-muted flex flex-col gap-1">
              <span className={data.lastProbe.status === "passed" ? "text-green-500" : data.lastProbe.status === "not_configured" || data.lastProbe.status === "not_applicable" ? "text-text-muted" : "text-red-500"}>
                {data.lastProbe.status || "unknown"}
                {data.lastProbe.latencyMs != null ? ` · ${data.lastProbe.latencyMs}ms` : ""}
                {data.lastProbe.statusCode ? ` · HTTP ${data.lastProbe.statusCode}` : ""}
              </span>
              <span>{formatWhen(data.lastProbe.testedAt) || "time unknown"}</span>
              {data.lastProbe.verdictNote && <span className="text-text-main break-words">{data.lastProbe.verdictNote}</span>}
              {data.lastProbe.errorMessage && <span className="text-red-500 break-words">{String(data.lastProbe.errorMessage).slice(0, 200)}</span>}
            </div>
          ) : (
            <p className="text-xs text-text-muted">This model has not been probed yet.</p>
          )}
          {testNotice && <p className="text-[11px] text-text-main break-words">{testNotice}</p>}
        </div>

        {/* 4. Capabilities */}
        <div className="rounded-xl border border-border bg-card p-3">
          <p className="text-xs font-semibold mb-2">Capabilities</p>
          <div className="overflow-x-auto">
            <table className="w-full text-xs">
              <thead>
                <tr className="text-text-muted text-[10px] uppercase tracking-wide">
                  <th className="text-left py-1 pr-2">Capability</th>
                  <th className="text-left py-1 pr-2">State</th>
                  <th className="text-left py-1 pr-2">Evidence / source</th>
                  <th className="text-left py-1">Checked</th>
                </tr>
              </thead>
              <tbody>
                {Object.entries(CAPABILITY_LABELS).map(([name, label]) => {
                  const capability = capabilities[name];
                  const verified = capability && capability.supported === true;
                  const unsupported = capability && capability.supported === false;
                  return (
                    <tr key={name} className="border-t border-border/60">
                      <td className="py-1.5 pr-2 text-text-main">{label}</td>
                      <td className="py-1.5 pr-2">
                        {verified && <span className="text-green-500">Verified</span>}
                        {unsupported && <span className="text-amber-500">Unsupported</span>}
                        {!verified && !unsupported && <span className="text-text-muted">Not verified</span>}
                      </td>
                      <td className="py-1.5 pr-2 text-text-muted break-words">
                        {capability?.note || (capability ? "Observed by probe" : "No probe has confirmed this.")}
                      </td>
                      <td className="py-1.5 text-text-muted whitespace-nowrap">
                        {capability?.source && <SourceBadge source={capability.source} />}
                        {capability?.fetchedAt ? ` ${formatWhen(capability.fetchedAt)}` : ""}
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
          <p className="text-[10px] text-text-muted mt-2">
            “Not verified” means no probe has run. Absence of evidence is not evidence of absence.
          </p>
        </div>

        {/* 5. Failing checks with live countdown */}
        {failingChecks.length > 0 && (
          <div className="rounded-xl border border-amber-500/40 bg-amber-500/10 p-3">
            <p className="text-xs font-semibold text-amber-500 mb-1">Failing checks</p>
            <div className="flex flex-col gap-1">
              {failingChecks.map((check) => (
                <p key={check.name} className="text-[11px] text-text-main break-words">
                  <span className="font-semibold">{check.name}:</span> {check.detail}
                </p>
              ))}
              {locks.map((lock, index) => (
                <p key={`lock-${index}`} className="text-[11px] text-amber-500">
                  Cooldown ends in {countdownText(lock.until, now) || "unknown"} ({formatWhen(lock.until)}).
                </p>
              ))}
            </div>
          </div>
        )}

        {/* 6. Connections + noAuth notice */}
        <div className="rounded-xl border border-border bg-card p-3">
          <p className="text-xs font-semibold mb-2">Connections ({data?.connections?.length || 0})</p>
          {data?.provider?.notice && (
            <div className="rounded-lg border border-border bg-sidebar px-2 py-1.5 mb-2 text-[11px] text-text-muted">
              <p>{data.provider.notice.text || "This provider has an upstream notice."}</p>
              {data.provider.notice.apiKeyUrl && (
                <a href={data.provider.notice.apiKeyUrl} target="_blank" rel="noreferrer" className="text-primary underline">Get a key</a>
              )}
            </div>
          )}
          {(data?.connections || []).length === 0 && (
            <p className="text-xs text-text-muted">
              {data?.provider?.noAuth ? "This provider works without a connection." : "No connection is configured for this provider."}
            </p>
          )}
          {(data?.connections || []).map((connection) => (
            <div key={connection.id} className="text-[11px] border border-border rounded-lg px-2 py-1.5 mb-1 text-text-muted">
              <div className="flex items-center gap-2 flex-wrap">
                <span className="font-mono text-text-main">{connection.name}</span>
                <span>{connection.testStatus || "unknown"}</span>
                {connection.maskedKey && <span className="font-mono">{connection.maskedKey}</span>}
                {connection.usage?.lastBalance != null && <span>balance: {connection.usage.lastBalance}</span>}
              </div>
              {connection.lastError && <p className="text-red-500 break-words">{String(connection.lastError).slice(0, 200)}</p>}
              {connection.usage?.rateLimitedUntil && (
                <p className="text-amber-500">Rate limited — resets in {countdownText(connection.usage.rateLimitedUntil, now) || "unknown"}.</p>
              )}
            </div>
          ))}
        </div>

        {/* 7. Pricing & limits */}
        <div className="rounded-xl border border-border bg-card p-3">
          <p className="text-xs font-semibold mb-2">Pricing & limits</p>
          {pricing ? (
            <div className="grid grid-cols-2 gap-x-4 gap-y-1 text-[11px] text-text-muted">
              <span>Input: <span className="text-text-main font-mono">{formatPrice(pricing.input)}</span> / 1M</span>
              <span>Output: <span className="text-text-main font-mono">{formatPrice(pricing.output)}</span> / 1M</span>
              <span>Cache read: <span className="text-text-main font-mono">{formatPrice(pricing.cacheRead)}</span></span>
              <span>Cache write: <span className="text-text-main font-mono">{formatPrice(pricing.cacheWrite)}</span></span>
              <span className="col-span-2"><SourceBadge source={metadata.pricing.source} confidence={metadata.pricing.confidence} /> Declared per 1M tokens, USD.</span>
            </div>
          ) : (
            <p className="text-xs text-text-muted">No pricing was published by the provider or catalog. Unknown, not assumed free.</p>
          )}
          <div className="text-[11px] text-text-muted mt-2 flex flex-wrap gap-3">
            <span>Context: <span className="text-text-main">{formatTokens(contextValue)}</span></span>
            <span>Max output: <span className="text-text-main">{formatTokens(maxOutputValue)}</span></span>
          </div>
        </div>

        {/* 8. Used by */}
        <div className="rounded-xl border border-border bg-card p-3">
          <p className="text-xs font-semibold mb-1">Used by</p>
          {usedBy.aliases.length === 0 && usedBy.combos.length === 0 ? (
            <p className="text-xs text-text-muted">Not referenced by an alias or combo.</p>
          ) : (
            <div className="text-[11px] text-text-muted flex flex-col gap-1">
              {usedBy.aliases.length > 0 && <span>Aliases: <span className="font-mono text-text-main">{usedBy.aliases.join(", ")}</span></span>}
              {usedBy.combos.length > 0 && <span>Combos: <span className="font-mono text-text-main">{usedBy.combos.join(", ")}</span></span>}
            </div>
          )}
        </div>

        {/* 9. Masked curl */}
        <div className="rounded-xl border border-border bg-card p-3">
          <div className="flex items-center gap-2 mb-1">
            <p className="text-xs font-semibold mr-auto">Probe this model</p>
            <button type="button" onClick={() => copy(data?.probe?.curl || "", `curl-${entry.key}`)} className="text-[10px] text-text-muted hover:text-primary flex items-center gap-1">
              <span className="material-symbols-outlined text-sm">{copied === `curl-${entry.key}` ? "check" : "content_copy"}</span> Copy
            </button>
          </div>
          <pre className="text-[10px] whitespace-pre-wrap break-all bg-sidebar border border-border rounded-lg p-2 text-text-muted">
            {data?.probe?.curl || "curl unavailable — load the modal again"}
          </pre>
          <p className="text-[10px] text-text-muted mt-1">API keys are masked. Replace the masked value with your own key to run it.</p>
        </div>

        <p className="text-[10px] text-text-muted">
          Source precedence: probe &gt; provider &gt; static &gt; catalog &gt; unknown. A value shown as unknown was not published by the provider or confirmed by a probe; nothing here is filled in from a default.
        </p>
      </div>
    </Modal>
  );
}

// ── Available Models page ────────────────────────────────────
export default function ModelsPage() {
  const { copied, copy } = useCopyToClipboard();
  const [connections, setConnections] = useState([]);
  const [providerNodes, setProviderNodes] = useState([]);
  const [customModels, setCustomModels] = useState([]);
  const [syncedModels, setSyncedModels] = useState([]);
  const [modelAliases, setModelAliases] = useState({});
  const [disabledMap, setDisabledMap] = useState({});
  const [disabledDetailsMap, setDisabledDetailsMap] = useState({});
  const [blocksMap, setBlocksMap] = useState({});
  const [hiddenMap, setHiddenMap] = useState(() => {
    try {
      const saved = JSON.parse(localStorage.getItem("ultraroute.models.hidden") || "{}");
      return saved && typeof saved === "object" && !Array.isArray(saved) ? saved : {};
    } catch {
      return {};
    }
  });
  const [testResults, setTestResults] = useState({});
  const [testDetails, setTestDetails] = useState({});
  const [batchActiveModels, setBatchActiveModels] = useState([]);
  const [, setTestingVersion] = useState(0);
  const testingSetRef = useRef(null);
  if (testingSetRef.current === null) testingSetRef.current = new Set();
  const [singleTestingIds, setSingleTestingIds] = useState([]);
  const batchStatusBufferRef = useRef(null);
  if (batchStatusBufferRef.current === null) batchStatusBufferRef.current = new Map();
  const batchDetailsBufferRef = useRef(null);
  if (batchDetailsBufferRef.current === null) batchDetailsBufferRef.current = new Map();
  const batchFlushTimerRef = useRef(null);
  const batchConnRevisionsRef = useRef({});
  const inflightSingleRef = useRef(null);
  if (inflightSingleRef.current === null) inflightSingleRef.current = new Set();
  const fetchedMetadataIdsRef = useRef(new Set());
  const inflightMetadataIdsRef = useRef(new Set());
  const loadMoreSentinelRef = useRef(null);
  const [compatEntry, setCompatEntry] = useState(null);
  const [confirmDisable, setConfirmDisable] = useState(null);
  const [notice, setNotice] = useState(null); // { type: "success" | "error", text }
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState("");
  const [staleError, setStaleError] = useState("");
  const hasLoadedRef = useRef(false);

  const INITIAL_VISIBLE_MODELS = 60;
  const LOAD_MORE_MODELS_BATCH = 60;
  const [providerFilter, setProviderFilter] = useState("connected");
  const [search, setSearch] = useState("");
  const [debouncedSearch, setDebouncedSearch] = useState("");
  const [visibleLimit, setVisibleLimit] = useState(INITIAL_VISIBLE_MODELS);
  const [visibility, setVisibility] = useState("all"); // all | visible | hidden
  const [statusFilter, setStatusFilter] = useState("all"); // all | working | error | hidden | disabled
  const [modelTypeFilter, setModelTypeFilter] = useState("chat");
  const [price, setPrice] = useState("all"); // all | free | paid
  const [freeFirst, setFreeFirst] = useState(false);
  // Capability filters are backed by probe evidence only: a model matches only
  // when a probe has positively verified the capability. No value -> excluded.
  const [capabilityFilter, setCapabilityFilter] = useState("all");
  const [capabilityMap, setCapabilityMap] = useState({});
  const [metadataById, setMetadataById] = useState({});
  const [autoHideFailed, setAutoHideFailed] = useState(false);
  const [autoDisableFailed, setAutoDisableFailed] = useState(false);
  // Models hidden by the last auto-hide run, so one click can undo exactly
  // those (and not hidden models the user chose by hand).
  const [autoHidden, setAutoHidden] = useState({});
  // Models durably disabled by the last opt-in auto-disable run (for Undo).
  const [autoDisabled, setAutoDisabled] = useState({});

  const showNotice = useCallback((type, text) => {
    setNotice({ type, text });
  }, []);

  useEffect(() => {
    if (!notice) return;
    const t = setTimeout(() => setNotice(null), 5000);
    return () => clearTimeout(t);
  }, [notice]);

  useEffect(() => {
    try {
      localStorage.setItem("ultraroute.models.hidden", JSON.stringify(hiddenMap));
    } catch (error) {
      console.error("Could not save hidden model preferences:", error);
    }
  }, [hiddenMap]);

  const providerIds = useMemo(() => Object.keys(AI_PROVIDERS || {}), []);

  const refresh = useCallback(async ({ force = false } = {}) => {
    const isInitial = !hasLoadedRef.current;
    if (isInitial) setLoading(true);
    if (force) {
      fetchedMetadataIdsRef.current.clear();
    }
    setLoadError("");
    try {
      const bootRes = await cachedJson("/api/models/bootstrap", { force });
      if (!bootRes.ok) {
        throw new Error(bootRes.data?.error || `Failed to load models (${bootRes.status})`);
      }
      const data = bootRes.data || {};
      setConnections(data.connections || []);
      setProviderNodes(data.nodes || []);
      setCustomModels(data.customModels || []);
      setSyncedModels(data.syncedModels || []);
      setModelAliases(data.aliases || {});
      setDisabledMap(data.disabled || {});
      setDisabledDetailsMap(data.disabledDetails || {});
      setBlocksMap(data.blocked || {});
      setCapabilityMap(data.capabilities || {});
      const all = data.testResults || {};
      const mapped = {};
      const details = {};
      for (const [fullModel, r] of Object.entries(all)) {
        const status = testStatusFromRecord(r);
        if (status === "untested") continue;
        mapped[fullModel] = status;
        details[fullModel] = r;
      }
      setTestResults(mapped);
      setTestDetails(details);
      setStaleError("");
      hasLoadedRef.current = true;
    } catch (err) {
      const msg = err?.message || "Could not load models.";
      if (isInitial) setLoadError(msg);
      else setStaleError(`Could not refresh models (${msg}); showing last loaded data.`);
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => { refresh(); }, [refresh]);

  // Debounce the search box so filtering a huge catalog doesn't re-run per keystroke.
  useEffect(() => {
    const t = setTimeout(() => { setDebouncedSearch(search); setVisibleLimit(INITIAL_VISIBLE_MODELS); }, 300);
    return () => clearTimeout(t);
  }, [search]);

  // Reset rendered window whenever the result set criteria change.
  useEffect(() => { setVisibleLimit(INITIAL_VISIBLE_MODELS); }, [providerFilter, visibility, statusFilter, modelTypeFilter, price, freeFirst, capabilityFilter]);

  const connectedProviders = useMemo(() => {
    const set = new Set(connections.filter((connection) => connection.isActive === true).map((connection) => connection.provider));
    for (const id of READY_NO_AUTH_PROVIDER_IDS) set.add(id);
    return set;
  }, [connections]);

  // Build the full catalog once. Live batch statuses are overlaid below, so a
  // result arriving does not rebuild every provider/model entry.
  const catalogEntries = useMemo(() => buildActiveModelCatalog({
    providerIds,
    providerFilter: "all",
    connections,
    providerNodes,
    customModels,
    syncedModels,
    modelAliases,
    hiddenMap,
    disabledMap,
    blocksMap,
  }), [
    providerIds,
    connections,
    providerNodes,
    customModels,
    syncedModels,
    modelAliases,
    hiddenMap,
    disabledMap,
    blocksMap,
  ]);

  const allEntries = useMemo(() => {
    if (providerFilter === "all") return catalogEntries;
    if (providerFilter === "connected") return catalogEntries.filter((entry) => entry.hasConnection);
    const selected = normalizeProviderKey(providerFilter);
    return catalogEntries.filter((entry) => (
      entry.providerKey === selected
      || normalizeProviderKey(entry.providerId) === selected
      || normalizeProviderKey(entry.providerAlias) === selected
    ));
  }, [catalogEntries, providerFilter]);

  const filteredByStatus = useMemo(() => {
    const q = debouncedSearch.trim().toLowerCase();
    const list = [];
    for (const entry of allEntries) {
      const isDisabled = entry.disabled || entry.blocked;
      const testStatus = testResults[entry.key] || "untested";
      if (statusFilter === "disabled") {
        if (!isDisabled) continue;
      } else {
        if (visibility === "visible" && entry.hidden) continue;
        if (visibility === "hidden" && !entry.hidden) continue;
      }
      if (!matchesStatusFilter({ testStatus, hidden: entry.hidden, disabled: isDisabled }, statusFilter)) continue;
      if (price === "free" && !entry.isFree) continue;
      if (price === "paid" && entry.isFree) continue;
      if (q && !`${entry.fullModel} ${entry.name}`.toLowerCase().includes(q)) continue;
      list.push({ ...entry, disabled: isDisabled, testStatus, testRecord: testDetails[entry.key] || null });
    }
    if (freeFirst) list.sort((a, b) => Number(b.isFree) - Number(a.isFree));
    return list;
  }, [allEntries, debouncedSearch, visibility, statusFilter, price, freeFirst, testResults, testDetails]);

  const modelTypeCounts = useMemo(() => {
    const counts = Object.fromEntries(MODEL_TYPE_FILTERS.map(([type]) => [type, 0]));
    for (const entry of filteredByStatus) {
      counts[entry.category] = (counts[entry.category] || 0) + 1;
    }
    counts.all = filteredByStatus.length;
    return counts;
  }, [filteredByStatus]);

  // Capabilities are loaded upfront in /api/models/bootstrap.

  const capabilityCounts = useMemo(() => {
    const counts = { tools: 0, vision: 0, jsonSchema: 0, reasoning: 0 };
    for (const entry of filteredByStatus) {
      if (entry.category !== "chat") continue;
      const caps = capabilityMap[entry.fullModel];
      if (!caps) continue;
      for (const [name] of CAPABILITY_FILTERS) {
        if (caps[name]?.supported === true) counts[name] += 1;
      }
    }
    return counts;
  }, [filteredByStatus, capabilityMap]);

  const filtered = useMemo(() => {
    let list = filteredByStatus;
    if (capabilityFilter !== "all") {
      list = list.filter((entry) => (
        entry.category === "chat" && capabilityMap[entry.fullModel]?.[capabilityFilter]?.supported === true
      ));
    }
    if (modelTypeFilter !== "all") list = list.filter((entry) => entry.category === modelTypeFilter);
    return list;
  }, [filteredByStatus, modelTypeFilter, capabilityFilter, capabilityMap]);

  const visibleEntries = useMemo(() => filtered.slice(0, visibleLimit), [filtered, visibleLimit]);
  const batchActiveSet = useMemo(() => new Set(batchActiveModels), [batchActiveModels]);

  // Automatically reveal more batches as the user scrolls near the bottom.
  useEffect(() => {
    if (loading || visibleEntries.length >= filtered.length) return undefined;
    const node = loadMoreSentinelRef.current;
    if (!node || typeof IntersectionObserver !== "function") return undefined;
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((e) => e.isIntersecting)) {
          setVisibleLimit((prev) => Math.min(filtered.length, prev + LOAD_MORE_MODELS_BATCH));
        }
      },
      { rootMargin: "400px 0px" }
    );
    observer.observe(node);
    return () => observer.disconnect();
  }, [loading, visibleEntries.length, filtered.length]);

  // Fetch metadata incrementally in comma-separated chunks (<= 100 unseen IDs per request).
  const missingMetadataKey = useMemo(() => {
    if (loading) return "";
    const missing = [];
    for (const entry of visibleEntries) {
      if (!entry?.fullModel) continue;
      if (fetchedMetadataIdsRef.current.has(entry.fullModel)) continue;
      if (inflightMetadataIdsRef.current.has(entry.fullModel)) continue;
      missing.push(entry.fullModel);
    }
    return missing.join(",");
  }, [loading, visibleEntries]);

  useEffect(() => {
    if (!missingMetadataKey) return;
    let cancelled = false;
    const ids = missingMetadataKey.split(",").filter(Boolean);
    const chunks = [];
    for (let i = 0; i < ids.length; i += 100) {
      chunks.push(ids.slice(i, i + 100));
    }
    for (const id of ids) inflightMetadataIdsRef.current.add(id);
    const controller = typeof AbortController !== "undefined" ? new AbortController() : null;
    const timer = controller ? setTimeout(() => controller.abort(), 15000) : null;
    (async () => {
      try {
        for (const chunk of chunks) {
          if (cancelled) break;
          const res = await fetch(`/api/models/metadata?ids=${encodeURIComponent(chunk.join(","))}`, {
            cache: "no-store",
            ...(controller ? { signal: controller.signal } : {}),
          });
          if (!res.ok) continue;
          const body = await res.json().catch(() => ({}));
          if (cancelled) break;
          for (const id of chunk) fetchedMetadataIdsRef.current.add(id);
          if (body?.metadata && Object.keys(body.metadata).length > 0) {
            setMetadataById((prev) => ({ ...prev, ...body.metadata }));
          }
        }
      } catch { /* chips stay unknown */ }
      finally {
        for (const id of ids) inflightMetadataIdsRef.current.delete(id);
        if (timer) clearTimeout(timer);
      }
    })();
    return () => {
      cancelled = true;
      for (const id of ids) inflightMetadataIdsRef.current.delete(id);
      if (timer) clearTimeout(timer);
      controller?.abort();
    };
  }, [missingMetadataKey]);

  const visibleCount = useMemo(() => allEntries.reduce((count, entry) => (
    !entry.hidden && !entry.disabled && !entry.blocked ? count + 1 : count
  ), 0), [allEntries]);

  const flushBatchResults = useCallback(() => {
    batchFlushTimerRef.current = null;
    const buffer = batchStatusBufferRef.current;
    const detailBuffer = batchDetailsBufferRef.current;
    if (buffer.size === 0 && detailBuffer.size === 0) return;
    const changes = [...buffer.entries()];
    const detailChanges = [...detailBuffer.entries()];
    buffer.clear();
    detailBuffer.clear();

    let testingChanged = false;
    const resultChanges = [];
    for (const [fullModel, status] of changes) {
      if (status === "testing") {
        if (!testingSetRef.current.has(fullModel)) {
          testingSetRef.current.add(fullModel);
          testingChanged = true;
        }
      } else {
        if (testingSetRef.current.delete(fullModel)) testingChanged = true;
        resultChanges.push([fullModel, status]);
      }
    }

    startTransition(() => {
      if (resultChanges.length > 0) {
        setTestResults((prev) => {
          let next = prev;
          for (const [fullModel, status] of resultChanges) {
            if (next[fullModel] === status) continue;
            if (next === prev) next = { ...prev };
            next[fullModel] = status;
          }
          return next;
        });
      }
      if (detailChanges.length > 0) {
        setTestDetails((prev) => {
          const next = { ...prev };
          for (const [fullModel, rec] of detailChanges) {
            next[fullModel] = rec;
          }
          return next;
        });
      }
      if (testingChanged) setTestingVersion((version) => version + 1);
    });
  }, []);

  const handleBatchResult = useCallback((fullModel, status, record) => {
    batchStatusBufferRef.current.set(fullModel, status);
    if (status === "testing") {
      setBatchActiveModels((prev) => (prev.includes(fullModel) ? prev : [...prev, fullModel]));
    } else {
      setBatchActiveModels((prev) => (prev.includes(fullModel) ? prev.filter((id) => id !== fullModel) : prev));
    }
    if (record && status !== "testing") {
      batchDetailsBufferRef.current.set(fullModel, record);
    }
    if (batchFlushTimerRef.current) return;
    batchFlushTimerRef.current = setTimeout(flushBatchResults, 120);
  }, [flushBatchResults]);

  useEffect(() => () => {
    if (batchFlushTimerRef.current) clearTimeout(batchFlushTimerRef.current);
    batchFlushTimerRef.current = null;
  }, []);

  const setHidden = useCallback((entry, hide) => {
    setHiddenMap((prev) => {
      const cur = new Set(prev[entry.providerAlias] || []);
      if (hide) cur.add(entry.id); else cur.delete(entry.id);
      return { ...prev, [entry.providerAlias]: [...cur] };
    });
  }, []);

  const handleDisable = useCallback(async (entry) => {
    try {
      const res = await fetch("/api/models/disabled", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          providerAlias: entry.providerAlias,
          ids: [entry.id],
          source: "manual",
          details: {
            [entry.id]: {
              reason: "Manually disabled by user",
              errorCode: entry.testRecord?.errorCode || null,
              errorMessage: entry.testRecord?.errorMessage || null,
              source: "manual",
            },
          },
        }),
      });
      if (!res.ok) throw new Error("Disable failed");
      const data = await res.json().catch(() => ({}));
      setDisabledMap((prev) => {
        const cur = new Set(prev[entry.providerAlias] || []);
        cur.add(entry.id);
        return { ...prev, [entry.providerAlias]: [...cur] };
      });
      if (data?.details) {
        setDisabledDetailsMap((prev) => ({
          ...prev,
          [entry.providerAlias]: { ...(prev[entry.providerAlias] || {}), ...data.details },
        }));
      }
      invalidateCache("/api/models/disabled");
      invalidateCache("/api/models/");
      showNotice("success", `Disabled ${entry.fullModel}. It is now excluded from model selectors and combos.`);
    } catch {
      showNotice("error", `Could not disable ${entry.fullModel}.`);
    } finally {
      setConfirmDisable(null);
    }
  }, [showNotice]);

  const handleEnable = useCallback(async (entry) => {
    try {
      const keys = [...new Set([entry.providerAlias, entry.providerId].filter(Boolean))];
      const requests = [];
      for (const key of keys) {
        const keyQuery = `providerAlias=${encodeURIComponent(key)}&id=${encodeURIComponent(entry.id)}`;
        if (Array.isArray(disabledMap[key]) && disabledMap[key].includes(entry.id)) {
          requests.push(fetch(`/api/models/disabled?${keyQuery}`, { method: "DELETE" }));
        }
        if (Array.isArray(blocksMap[key]) && blocksMap[key].includes(entry.id)) {
          requests.push(fetch(`/api/models/blocks?${keyQuery}`, { method: "DELETE" }));
        }
      }
      const responses = await Promise.all(requests);
      if (responses.some((res) => !res.ok)) throw new Error("Enable failed");
      setDisabledMap((prev) => {
        const next = { ...prev };
        for (const key of keys) next[key] = (next[key] || []).filter((id) => id !== entry.id);
        return next;
      });
      setDisabledDetailsMap((prev) => {
        const next = { ...prev };
        for (const key of keys) {
          if (next[key] && next[key][entry.id]) {
            const copyMap = { ...next[key] };
            delete copyMap[entry.id];
            next[key] = copyMap;
          }
        }
        return next;
      });
      setBlocksMap((prev) => {
        const next = { ...prev };
        for (const key of keys) next[key] = (next[key] || []).filter((id) => id !== entry.id);
        return next;
      });
      invalidateCache("/api/models/disabled");
      invalidateCache("/api/models/");
      showNotice("success", `Re-enabled ${entry.fullModel}.`);
    } catch {
      showNotice("error", `Could not re-enable ${entry.fullModel}.`);
    }
  }, [disabledMap, blocksMap, showNotice]);

  const handleDisableReportedFailures = useCallback(async (report) => {
    const candidates = Array.isArray(report?.confirmedFailedModels) && report.confirmedFailedModels.length > 0
      ? report.confirmedFailedModels
      : (report?.failedModels || []);
    const groups = new Map();
    for (const fullModel of candidates) {
      const slash = fullModel.indexOf("/");
      if (slash < 1 || slash === fullModel.length - 1) continue;
      const alias = fullModel.slice(0, slash);
      const id = fullModel.slice(slash + 1);
      if (!groups.has(alias)) groups.set(alias, new Set());
      groups.get(alias).add(id);
    }
    if (groups.size === 0) return;
    try {
      const responses = await Promise.all([...groups.entries()].map(([providerAlias, ids]) => {
        const details = {};
        for (const id of ids) {
          const rec = testDetails[`${providerAlias}/${id}`];
          details[id] = {
            reason: rec?.errorMessage || "Confirmed failed in batch test report",
            errorCode: rec?.errorCode || null,
            errorMessage: rec?.errorMessage || null,
            source: "manual",
          };
        }
        return fetch("/api/models/disabled", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ providerAlias, ids: [...ids], source: "manual", details }),
        });
      }));
      if (responses.some((response) => !response.ok)) throw new Error("Could not disable all failed models");
      setDisabledMap((previous) => {
        const next = { ...previous };
        for (const [alias, ids] of groups) {
          next[alias] = [...new Set([...(next[alias] || []), ...ids])];
        }
        return next;
      });
      invalidateCache("/api/models/disabled");
      invalidateCache("/api/models/");
      await refresh({ force: true });
      showNotice("success", `Disabled ${candidates.length} confirmed failed model(s).`);
    } catch (error) {
      showNotice("error", error.message || "Could not disable failed models.");
    }
  }, [refresh, showNotice, testDetails]);

  const handleHideAll = useCallback(() => {
    const byAlias = {};
    for (const e of filtered.filter((e) => !e.hidden)) {
      (byAlias[e.providerAlias] = byAlias[e.providerAlias] || []).push(e.id);
    }
    setHiddenMap((prev) => {
      const next = { ...prev };
      for (const [alias, ids] of Object.entries(byAlias)) {
        next[alias] = [...new Set([...(next[alias] || []), ...ids])];
      }
      return next;
    });
  }, [filtered]);

  const handleShowAll = useCallback(() => {
    setHiddenMap({});
    setAutoHidden({});
  }, []);

  // The exact models a batch run covers. Also used by auto-hide/auto-disable so a
  // failure can only act on a model that was actually in the run, under the same kind.
  const batchModels = useMemo(() => filtered
    .filter((e) => !e.hidden && !e.disabled && e.hasConnection && TESTABLE_CATEGORIES.has(e.category))
    .map((e) => ({ id: e.key, fullModel: e.fullModel, kind: testKindOfCategory(e.category), isFree: e.isFree })),
    [filtered]);

  const handleBatchStart = useCallback(() => {
    const revisions = {};
    for (const conn of connections || []) {
      if (conn?.isActive === false || !conn?.id) continue;
      const alias = getProviderAlias(conn.provider) || conn.provider;
      for (const key of new Set([alias, conn.provider].filter(Boolean))) {
        if (!revisions[key]) revisions[key] = {};
        revisions[key][conn.id] = conn.updatedAt || "";
      }
    }
    batchConnRevisionsRef.current = revisions;
  }, [connections]);

  const handleBatchEnd = useCallback(async (snapshot) => {
    if (batchFlushTimerRef.current) {
      clearTimeout(batchFlushTimerRef.current);
      batchFlushTimerRef.current = null;
    }
    flushBatchResults();
    setBatchActiveModels([]);
    if (testingSetRef.current.size > 0) {
      testingSetRef.current.clear();
      setTestingVersion((version) => version + 1);
    }
    if (Array.isArray(snapshot?.results) && snapshot.results.length > 0) {
      const details = {};
      for (const record of snapshot.results) details[record.modelId] = record;
      setTestDetails((prev) => ({ ...prev, ...details }));
    }
    invalidateCache("/api/models/test-results");
    if (!snapshot || snapshot.aborted || snapshot.status === "cancelled" || snapshot.status === "expired") {
      refresh({ force: true });
      return;
    }

    const confirmedFailed = (snapshot.results || []).filter((r) => isConfirmedModelFailure(r));
    const kindByModel = new Map(batchModels.map((model) => [model.fullModel, model.kind]));
    const eligibleFailures = confirmedFailed.filter((r) => {
      const claimedKind = kindByModel.get(r.modelId);
      if (!claimedKind) return false;
      if (r.kind && r.kind !== claimedKind) return false;
      return r.modelId.indexOf("/") >= 1;
    });

    if (autoHideFailed && eligibleFailures.length > 0) {
      const byAlias = {};
      for (const r of eligibleFailures) {
        const slash = r.modelId.indexOf("/");
        const alias = r.modelId.slice(0, slash);
        const id = r.modelId.slice(slash + 1);
        const alreadyHidden = (hiddenMap[alias] || []).includes(id);
        const queued = byAlias[alias] || (byAlias[alias] = []);
        if (!alreadyHidden && !queued.includes(id)) queued.push(id);
      }
      const newlyHidden = Object.fromEntries(Object.entries(byAlias).filter(([, ids]) => ids.length > 0));
      if (Object.keys(newlyHidden).length > 0) {
        setHiddenMap((prev) => {
          const next = { ...prev };
          for (const [alias, ids] of Object.entries(newlyHidden)) {
            next[alias] = [...new Set([...(next[alias] || []), ...ids])];
          }
          return next;
        });
        setAutoHidden((prev) => {
          const next = { ...prev };
          for (const [alias, ids] of Object.entries(newlyHidden)) {
            next[alias] = [...new Set([...(next[alias] || []), ...ids])];
          }
          return next;
        });
      }
    }

    if (autoDisableFailed && eligibleFailures.length > 0) {
      const byAlias = new Map();
      for (const r of eligibleFailures) {
        const slash = r.modelId.indexOf("/");
        const alias = r.modelId.slice(0, slash);
        const id = r.modelId.slice(slash + 1);
        if ((disabledMap[alias] || []).includes(id)) continue;
        if (!byAlias.has(alias)) byAlias.set(alias, { ids: [], details: {} });
        const group = byAlias.get(alias);
        if (!group.ids.includes(id)) {
          group.ids.push(id);
          group.details[id] = {
            reason: r.errorMessage || `Confirmed ${r.status || "failed"} (${r.errorCode || "error"})`,
            errorCode: r.errorCode || null,
            errorMessage: r.errorMessage || null,
            statusCode: r.statusCode ?? null,
            source: "auto_disable",
          };
        }
      }

      const newlyDisabled = {};
      const newDetailsByAlias = {};
      let conflictCount = 0;

      for (const [alias, group] of byAlias.entries()) {
        if (group.ids.length === 0) continue;
        const expectedConnections = batchConnRevisionsRef.current[alias] || {};
        try {
          const res = await fetch("/api/models/disabled", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              providerAlias: alias,
              ids: group.ids,
              source: "auto_disable",
              requireConfirmedFailure: true,
              expectedConnections,
              details: group.details,
            }),
          });
          if (res.status === 409) {
            conflictCount += 1;
            continue;
          }
          if (!res.ok) continue;
          const body = await res.json().catch(() => ({}));
          newlyDisabled[alias] = group.ids;
          if (body?.details) newDetailsByAlias[alias] = body.details;
        } catch {
          // Leave model active if durable persistence failed.
        }
      }

      if (Object.keys(newlyDisabled).length > 0) {
        setDisabledMap((prev) => {
          const next = { ...prev };
          for (const [alias, ids] of Object.entries(newlyDisabled)) {
            next[alias] = [...new Set([...(next[alias] || []), ...ids])];
          }
          return next;
        });
        setDisabledDetailsMap((prev) => {
          const next = { ...prev };
          for (const [alias, dets] of Object.entries(newDetailsByAlias)) {
            next[alias] = { ...(next[alias] || {}), ...dets };
          }
          return next;
        });
        setAutoDisabled(newlyDisabled);
        invalidateCache("/api/models/disabled");
        invalidateCache("/api/models/");
      }
      if (conflictCount > 0) {
        showNotice("error", `Skipped auto-disable for ${conflictCount} provider(s) because connection configuration changed during the test.`);
      }
    }

    refresh({ force: true });
  }, [autoDisableFailed, autoHideFailed, batchModels, disabledMap, flushBatchResults, hiddenMap, refresh, showNotice]);

  const handleUndoAutoHide = useCallback(() => {
    setHiddenMap((prev) => {
      const next = { ...prev };
      for (const [alias, ids] of Object.entries(autoHidden)) {
        next[alias] = (next[alias] || []).filter((id) => !ids.includes(id));
        if (next[alias].length === 0) delete next[alias];
      }
      return next;
    });
    setAutoHidden({});
  }, [autoHidden]);

  const handleUndoAutoDisable = useCallback(async () => {
    const entries = Object.entries(autoDisabled);
    if (entries.length === 0) return;
    try {
      const requests = [];
      for (const [alias, ids] of entries) {
        for (const id of ids) {
          requests.push(
            fetch(`/api/models/disabled?providerAlias=${encodeURIComponent(alias)}&id=${encodeURIComponent(id)}`, {
              method: "DELETE",
            })
          );
        }
      }
      const responses = await Promise.all(requests);
      if (responses.some((r) => !r.ok)) throw new Error("Undo auto-disable failed");
      setDisabledMap((prev) => {
        const next = { ...prev };
        for (const [alias, ids] of entries) {
          next[alias] = (next[alias] || []).filter((id) => !ids.includes(id));
        }
        return next;
      });
      setDisabledDetailsMap((prev) => {
        const next = { ...prev };
        for (const [alias, ids] of entries) {
          if (!next[alias]) continue;
          const copyMap = { ...next[alias] };
          for (const id of ids) delete copyMap[id];
          next[alias] = copyMap;
        }
        return next;
      });
      setAutoDisabled({});
      invalidateCache("/api/models/disabled");
      invalidateCache("/api/models/");
      showNotice("success", "Re-enabled auto-disabled models.");
    } catch {
      showNotice("error", "Could not undo auto-disable for some models.");
    }
  }, [autoDisabled, showNotice]);

  const handleSingleTest = useCallback(async (entry) => {
    if (entry.disabled) return;
    if (inflightSingleRef.current.has(entry.key)) return; // prevent duplicate tests
    inflightSingleRef.current.add(entry.key);
    setSingleTestingIds((prev) => (prev.includes(entry.key) ? prev : [...prev, entry.key]));
    try {
      const res = await fetch("/api/models/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ model: entry.fullModel, kind: testKindOfCategory(entry.category) }),
      });
      const data = await res.json().catch(() => ({}));
      const record = {
        status: statusFromPingResult(data),
        latencyMs: data.latencyMs ?? null,
        statusCode: data.status ?? null,
        errorCode: data.errorCode ?? null,
        errorMessage: data.ok ? null : (data.error || null),
        inconclusive: Boolean(!data.ok && data.inconclusive),
        connectionId: data.connectionId ?? null,
        connectionName: data.connectionName ?? null,
        upstreamModel: data.upstreamModel ?? null,
        attemptCount: (data.attempt ?? 0) + 1,
        testedAt: new Date().toISOString(),
      };
      setTestResults((prev) => ({ ...prev, [entry.key]: testStatusFromRecord(record) }));
      setTestDetails((prev) => ({ ...prev, [entry.key]: record }));
    } catch {
      setTestResults((prev) => ({ ...prev, [entry.key]: "error" }));
      setTestDetails((prev) => ({
        ...prev,
        [entry.key]: { status: "failed", errorCode: "network_error", inconclusive: true, errorMessage: "Network error" },
      }));
    } finally {
      inflightSingleRef.current.delete(entry.key);
      setSingleTestingIds((prev) => prev.filter((k) => k !== entry.key));
    }
  }, []);

  const connectedEntries = useMemo(
    () => catalogEntries.filter((entry) => entry.hasConnection),
    [catalogEntries]
  );
  const retryTimeoutModels = useMemo(() => connectedEntries
    .filter((entry) => !entry.hidden && !entry.disabled && !entry.blocked && entry.hasConnection && TESTABLE_CATEGORIES.has(entry.category))
    .map((entry) => ({ id: entry.key, fullModel: entry.fullModel, kind: testKindOfCategory(entry.category), isFree: entry.isFree })),
    [connectedEntries]);
  const hasOnlyUntestableModels = filtered.length > 0 && filtered.every((entry) => !TESTABLE_CATEGORIES.has(entry.category));
  const batchTestResults = useMemo(
    () => Object.fromEntries(batchModels.map((model) => [model.id, testResults[model.fullModel]])),
    [batchModels, testResults]
  );
  const batchTestDetails = useMemo(
    () => Object.fromEntries(batchModels.map((model) => [model.id, testDetails[model.fullModel]]).filter(([, d]) => Boolean(d))),
    [batchModels, testDetails]
  );
  const autoHiddenCount = useMemo(
    () => Object.values(autoHidden).reduce((total, ids) => total + ids.length, 0),
    [autoHidden]
  );
  const autoDisabledCount = useMemo(
    () => Object.values(autoDisabled).reduce((total, ids) => total + ids.length, 0),
    [autoDisabled]
  );
  const handleShowWorking = useCallback(() => {
    setStatusFilter("working");
    setVisibleLimit(INITIAL_VISIBLE_MODELS);
  }, []);
  // A scheduled or manual auto-test changes disabled flags and test results,
  // so refresh everything the page reads once the run ends.
  const handleAutoRunFinished = useCallback(() => {
    invalidateCache("/api/models/");
    refresh({ force: true });
  }, [refresh]);

  const providerOptions = useMemo(() => {
    // Derive counts strictly from the deduplicated catalogEntries so custom
    // providerNodes and providers with duplicate synced/static IDs are counted
    // accurately and never double-counted or dropped.
    const byKey = new Map();
    for (const entry of catalogEntries) {
      const key = entry.providerKey || entry.providerId;
      if (!key) continue;
      let group = byKey.get(key);
      if (!group) {
        group = {
          id: key,
          alias: entry.providerAlias || entry.providerId || key,
          label: entry.providerName || entry.providerAlias || key,
          count: 0,
          connected: false,
        };
        byKey.set(key, group);
      }
      group.count += 1;
      if (entry.hasConnection || connectedProviders.has(entry.providerId) || connectedProviders.has(key)) {
        group.connected = true;
      }
    }
    return [...byKey.values()]
      .filter((p) => p.count > 0)
      .sort((a, b) => a.label.localeCompare(b.label));
  }, [catalogEntries, connectedProviders]);

  if (loading) {
    return (
      <div className="flex flex-col gap-4" aria-busy="true" aria-live="polite">
        <div className="flex flex-wrap items-center gap-2">
          <h1 className="text-xl font-semibold mr-auto">Available Models</h1>
        </div>
        <div className="rounded-xl border border-border bg-card px-4 py-3 flex items-center gap-3">
          <Spinner size="md" />
          <div className="flex flex-col">
            <span className="text-sm font-medium text-text-main">Loading models…</span>
            <span className="text-xs text-text-muted">Fetching connected providers, synced catalog, and test results.</span>
          </div>
        </div>
        <div className="grid grid-cols-1 md:grid-cols-2 xl:grid-cols-3 gap-3">
          {Array.from({ length: 9 }).map((_, idx) => (
            <div key={idx} className="flex items-center gap-3 px-3 py-3 rounded-xl border border-border bg-card">
              <Skeleton className="size-6 rounded-md shrink-0" />
              <div className="flex flex-col gap-1.5 flex-1 min-w-0">
                <Skeleton className="h-3.5 w-2/3" />
                <Skeleton className="h-3 w-1/3" />
              </div>
              <Skeleton className="h-7 w-20 rounded-lg shrink-0" />
            </div>
          ))}
        </div>
      </div>
    );
  }

  if (loadError && !hasLoadedRef.current) {
    return (
      <div className="flex flex-col gap-4">
        <div className="flex flex-wrap items-center gap-2">
          <h1 className="text-xl font-semibold mr-auto">Available Models</h1>
        </div>
        <div className="rounded-xl border border-red-500/40 bg-red-500/10 px-4 py-3 flex items-center gap-3 text-xs text-red-500">
          <span className="material-symbols-outlined text-base">error</span>
          <span className="mr-auto">{loadError}</span>
          <button
            type="button"
            onClick={() => refresh({ force: true })}
            className="px-3 py-1.5 rounded-lg border border-red-500/40 text-red-400 hover:bg-red-500/10"
          >
            Retry
          </button>
        </div>
      </div>
    );
  }

  return (
    <div className="flex flex-col gap-4">
      <div className="flex flex-wrap items-center gap-2">
        <h1 className="text-xl font-semibold mr-auto">Available Models</h1>
        <span className="text-xs text-text-muted">
          {filtered.length} matching · {visibleCount}/{allEntries.length} active · {catalogEntries.length} total
        </span>
        <button onClick={handleShowAll} className="flex items-center gap-1.5 px-3 py-1.5 text-xs rounded-lg border border-border text-text-muted hover:text-primary hover:border-primary/40 transition-colors" title="Show all models">
          <span className="material-symbols-outlined text-sm">visibility</span> All
        </button>
        <button onClick={handleHideAll} className="flex items-center gap-1.5 px-3 py-1.5 text-xs rounded-lg border border-border text-text-muted hover:text-red-500 hover:border-red-500/40 transition-colors" title="Hide all listed models">
          <span className="material-symbols-outlined text-sm">visibility_off</span> Hide all
        </button>
      </div>

      {staleError && (
        <div className="rounded-lg border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-xs flex items-center gap-2 text-amber-500">
          <span className="material-symbols-outlined text-sm shrink-0">warning</span>
          <span className="mr-auto">{staleError}</span>
          <button
            type="button"
            onClick={() => refresh({ force: true })}
            className="shrink-0 rounded border border-amber-500/40 px-2 py-0.5 font-medium hover:bg-amber-500/10"
          >
            Retry
          </button>
        </div>
      )}

      {notice ? (
        <div className={`rounded-lg border px-3 py-2 text-xs flex items-center gap-2 ${notice.type === "success" ? "border-green-500/40 bg-green-500/10 text-green-500" : "border-red-500/40 bg-red-500/10 text-red-500"}`}>
          <span className="material-symbols-outlined text-sm">{notice.type === "success" ? "check_circle" : "error"}</span>
          {notice.text}
        </div>
      ) : null}

      {autoHiddenCount > 0 ? (
        <div className="rounded-lg border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-xs flex items-center gap-2 text-amber-500">
          <span className="material-symbols-outlined text-sm">visibility_off</span>
          <span className="mr-auto">
            Hidden by auto-hide: {autoHiddenCount} failed model{autoHiddenCount === 1 ? "" : "s"}. The test report still counts {autoHiddenCount === 1 ? "it" : "them"}.
          </span>
          <button type="button" onClick={handleUndoAutoHide} className="underline hover:text-amber-400">Undo</button>
        </div>
      ) : null}

      {autoDisabledCount > 0 ? (
        <div className="rounded-lg border border-red-500/40 bg-red-500/10 px-3 py-2 text-xs flex items-center gap-2 text-red-400">
          <span className="material-symbols-outlined text-sm">block</span>
          <span className="mr-auto">
            Auto-disabled {autoDisabledCount} confirmed failed model{autoDisabledCount === 1 ? "" : "s"} (excluded from routing and selectors).
          </span>
          <button type="button" onClick={handleUndoAutoDisable} className="underline hover:text-red-300">Undo</button>
        </div>
      ) : null}

      <div className="flex flex-wrap items-center gap-2">
        <div className="relative w-full sm:w-52">
          <span className="material-symbols-outlined absolute left-2 top-1/2 -translate-y-1/2 text-sm text-text-muted">search</span>
          <input
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            placeholder="Filter models..."
            className="w-full pl-8 pr-3 py-1.5 text-xs bg-background border border-border rounded-lg focus:outline-none focus:border-primary"
          />
        </div>
        <select value={providerFilter} onChange={(e) => setProviderFilter(e.target.value)} className="w-full sm:w-auto max-w-full text-xs bg-background border border-border rounded-lg px-2.5 py-1.5 text-text-muted focus:outline-none focus:border-primary">
          <option value="connected">Connected providers</option>
          <option value="all">All providers</option>
          {providerOptions.map((p) => (
            <option key={p.id} value={p.id}>{p.label} ({p.count}){p.connected ? "" : " — no connection"}</option>
          ))}
        </select>
        {[
          ["all", "All"], ["visible", "Visible only"], ["hidden", "Hidden only"],
        ].map(([v, label]) => (
          <button key={v} onClick={() => setVisibility(v)} className={`px-2.5 py-1.5 text-xs rounded-lg border transition-colors ${visibility === v ? "bg-red-500 text-white border-red-500" : "border-border text-text-muted hover:text-primary"}`}>{label}</button>
        ))}
        <span className="hidden sm:inline text-text-muted/40 text-xs select-none">|</span>
        {[
          ["all", "All statuses"], ["working", "Working"], ["error", "Error"], ["hidden", "Hidden"], ["disabled", "Disabled"],
        ].map(([v, label]) => (
          <button key={`status-${v}`} onClick={() => setStatusFilter(v)} title={v === "all" ? "Show all statuses" : `Show ${label.toLowerCase()} models`} className={`px-2.5 py-1.5 text-xs rounded-lg border transition-colors ${statusFilter === v ? "bg-red-500 text-white border-red-500" : "border-border text-text-muted hover:text-primary"}`}>{label}</button>
        ))}
        {[
          ["all", "All"], ["free", "Free only"], ["paid", "Paid only"],
        ].map(([v, label]) => (
          <button key={v} onClick={() => setPrice(v)} className={`px-2.5 py-1.5 text-xs rounded-lg border transition-colors ${price === v ? "bg-red-500 text-white border-red-500" : "border-border text-text-muted hover:text-primary"}`}>{label}</button>
        ))}
        <button onClick={() => setFreeFirst((v) => !v)} className={`flex items-center gap-1 px-2.5 py-1.5 text-xs rounded-lg border transition-colors ${freeFirst ? "border-primary text-primary" : "border-border text-text-muted"}`}>
          <span className="material-symbols-outlined text-sm">sort</span> Free first
        </button>
        <label className="flex items-center gap-1.5 text-xs text-text-muted cursor-pointer">
          <input type="checkbox" checked={autoHideFailed} onChange={(e) => setAutoHideFailed(e.target.checked)} className="accent-red-500" />
          Auto-hide failed models
        </label>
        <label
          className="flex items-center gap-1.5 text-xs text-text-muted cursor-pointer"
          title="Opt-in: durably disable only confirmed failing/deprecated models after a completed batch test. Inconclusive timeouts, network, rate-limit, billing, or auth errors are never auto-disabled."
        >
          <input type="checkbox" checked={autoDisableFailed} onChange={(e) => setAutoDisableFailed(e.target.checked)} className="accent-red-500" />
          Automatically disable confirmed failed models
        </label>
      </div>

      <div className="flex flex-wrap items-center gap-2" aria-label="Model Type">
        <span className="text-xs font-medium text-text-muted mr-1">Model Type</span>
        {MODEL_TYPE_FILTERS.map(([type, label]) => (
          <button
            key={`model-type-${type}`}
            onClick={() => setModelTypeFilter(type)}
            aria-pressed={modelTypeFilter === type}
            className={`px-2.5 py-1.5 text-xs rounded-lg border transition-colors ${modelTypeFilter === type ? "bg-red-500 text-white border-red-500" : "border-border text-text-muted hover:text-primary"}`}
          >
            {label} <span className="opacity-75">({modelTypeCounts[type] || 0})</span>
          </button>
        ))}
      </div>

      <div className="flex flex-wrap items-center gap-2" aria-label="Capabilities">
        <span className="text-xs font-medium text-text-muted mr-1" title="Counts include only capabilities a probe has positively verified">Verified capabilities</span>
        <button
          onClick={() => setCapabilityFilter("all")}
          aria-pressed={capabilityFilter === "all"}
          className={`px-2.5 py-1.5 text-xs rounded-lg border transition-colors ${capabilityFilter === "all" ? "bg-red-500 text-white border-red-500" : "border-border text-text-muted hover:text-primary"}`}
        >
          Any
        </button>
        {CAPABILITY_FILTERS.map(([name, label]) => (
          <button
            key={`capability-${name}`}
            onClick={() => setCapabilityFilter(name)}
            aria-pressed={capabilityFilter === name}
            title={`Show chat models where a probe verified ${label.toLowerCase()}`}
            className={`px-2.5 py-1.5 text-xs rounded-lg border transition-colors ${capabilityFilter === name ? "bg-red-500 text-white border-red-500" : "border-border text-text-muted hover:text-primary"}`}
          >
            {label} <span className="opacity-75">({capabilityCounts[name] || 0})</span>
          </button>
        ))}
      </div>

      <AutoTestPanel providers={providerOptions} onRunFinished={handleAutoRunFinished} />

      <ModelBatchTest
        models={batchModels}
        disabled={batchModels.length === 0}
        disabledReason={hasOnlyUntestableModels ? "Testing is unavailable for this model type." : undefined}
        testResults={batchTestResults}
        testDetails={batchTestDetails}
        onResult={handleBatchResult}
        onActiveModelsChange={setBatchActiveModels}
        onBatchStart={handleBatchStart}
        onBatchEnd={handleBatchEnd}
        retryTimeoutModels={retryTimeoutModels}
        onShowWorking={handleShowWorking}
        onDisableFailed={handleDisableReportedFailures}
        scopeLabel={`Scope: ${batchModels.length} filtered testable model${batchModels.length === 1 ? "" : "s"}`}
        scopeLocked
      />

      <div className="grid grid-cols-1 md:grid-cols-2 xl:grid-cols-3 gap-3">
        {visibleEntries.map((entry) => {
          const status = entry.testStatus;
          const testing = batchActiveSet.has(entry.fullModel)
            || batchActiveSet.has(entry.key)
            || testingSetRef.current.has(entry.key)
            || singleTestingIds.includes(entry.key);
          const primaryLabel = modelPrimaryLabel(entry);
          const secondaryName = hasDistinctDisplayName(entry.name, { id: entry.id, fullModel: entry.fullModel })
            ? entry.name
            : "";
          const semantic = classifyModelTestState(entry.testRecord || status, {
            isTesting: testing,
            isDisabled: entry.disabled,
          });
          const disableDetail = disabledDetailsMap[entry.providerAlias]?.[entry.id]
            || disabledDetailsMap[entry.providerId]?.[entry.id]
            || null;
          const disableReason = disableDetail?.reason || disableDetail?.errorMessage || "";
          const disableWhen = disableDetail?.disabledAt ? formatWhen(disableDetail.disabledAt) : null;
          const errorCode = entry.testRecord?.errorCode || null;
          const skipChip = errorCode === "auth" || errorCode === "billing"
            ? { label: "NEEDS KEY", className: "text-amber-500 bg-amber-500/10", title: "The provider rejected credentials or has no credit — the model itself was not judged." }
            : errorCode === "not_configured" || (status === "not_configured" && !errorCode)
              ? { label: "NO CONNECTION", className: "text-text-muted bg-sidebar", title: "No usable connection exists — the model itself was not tested." }
              : null;
          const inlineError = (semantic.isConfirmedFailure || semantic.isAuthQuota || semantic.isInconclusive)
            ? (entry.testRecord?.errorMessage || entry.testRecord?.verdictNote || "")
            : "";
          const canRetry = !testing && !entry.disabled && entry.hasConnection && TESTABLE_CATEGORIES.has(entry.category)
            && (semantic.isConfirmedFailure || semantic.isAuthQuota || semantic.isInconclusive);
          const metadata = metadataById[entry.fullModel] || null;
          const contextWindow = metadata?.contextLength?.value;
          const pricingValue = metadata?.pricing?.value;
          const declaredFree = !!pricingValue
            && Number(pricingValue.input) === 0
            && Number(pricingValue.output) === 0;
          const categoryBadge = CATEGORY_BADGE[entry.category] || null;
          const testerKind = String(entry.kind || "").toLowerCase() === "imagetotext"
            ? "imageToText"
            : testKindOfCategory(entry.category);
          const testerHref = `/dashboard/model-tester?model=${encodeURIComponent(entry.fullModel)}&kind=${encodeURIComponent(testerKind)}`;

          return (
            <div key={entry.key} data-model-card={entry.fullModel} className={`min-w-0 flex flex-col justify-between gap-2.5 p-3 rounded-xl border bg-card transition-colors ${entry.disabled ? "border-amber-500/40 opacity-85" : semantic.borderClass}`}>
              <div className="flex items-start gap-2.5 min-w-0">
                <span
                  className={`material-symbols-outlined text-lg shrink-0 mt-0.5 ${semantic.semanticState === "untested" && !testing ? "text-text-muted" : semantic.textClass} ${semantic.isSpinning ? "motion-safe:animate-spin" : ""}`}
                  aria-label={semantic.ariaLabel}
                  title={describeTestRecord(entry.testRecord) || semantic.ariaLabel}
                >
                  {semantic.semanticState === "untested" && !testing && !entry.disabled ? "smart_toy" : semantic.icon}
                </span>
                <div className="flex flex-col gap-1 min-w-0 flex-1">
                  <span
                    className="text-xs font-medium text-text-main font-mono truncate"
                    title={`${entry.fullModel}${secondaryName && secondaryName !== primaryLabel ? ` — ${secondaryName}` : ""}`}
                  >
                    {primaryLabel}
                  </span>
                  <div className="flex flex-wrap items-center gap-1.5 text-[10px]">
                    <span className="font-semibold uppercase tracking-wide text-text-muted">
                      {entry.isCustom ? "Custom" : "Built-in"}
                    </span>
                    {categoryBadge && (
                      <>
                        <span className="text-text-muted/40">·</span>
                        <span className={`font-semibold px-1.5 py-0.5 rounded ${categoryBadge.cls}`}>{categoryBadge.label}</span>
                      </>
                    )}
                    {entry.isFree && (
                      <span className="font-semibold text-green-500 bg-green-500/10 px-1.5 py-0.5 rounded">FREE</span>
                    )}
                    {entry.disabled && (
                      <span className="font-semibold text-amber-500 bg-amber-500/10 px-1.5 py-0.5 rounded">DISABLED</span>
                    )}
                    {entry.hidden && !entry.disabled && (
                      <span className="font-semibold text-text-muted bg-sidebar px-1.5 py-0.5 rounded">HIDDEN</span>
                    )}
                    {contextWindow != null && (
                      <span
                        className="px-1.5 py-0.5 rounded bg-sidebar text-text-muted tabular-nums"
                        title={`Context window declared by ${metadata.contextLength.source}`}
                      >
                        {formatTokens(contextWindow)}
                      </span>
                    )}
                    {declaredFree && (
                      <span className="px-1.5 py-0.5 rounded bg-sidebar text-text-muted" title={`Pricing declared as $0 by ${metadata.pricing.source}`}>$0</span>
                    )}
                    {semantic.semanticState !== "untested" && !skipChip && (
                      <span
                        className={`inline-flex items-center gap-1 font-semibold px-1.5 py-0.5 rounded ${semantic.bgClass} ${semantic.textClass}`}
                        title={describeTestRecord(entry.testRecord) || semantic.ariaLabel}
                      >
                        {semantic.label}
                      </span>
                    )}
                    {skipChip && <span className={`font-semibold px-1.5 py-0.5 rounded ${skipChip.className}`} title={skipChip.title}>{skipChip.label}</span>}
                  </div>
                  {secondaryName && (
                    <span className="text-[11px] text-text-muted/80 truncate" title={secondaryName}>{secondaryName}</span>
                  )}
                  {entry.disabled && (disableReason || disableWhen) && (
                    <p className="text-[10px] text-amber-500/90 truncate" title={`${disableReason}${disableWhen ? ` (${disableWhen})` : ""}`}>
                      {disableReason || "Disabled"}
                      {disableWhen ? ` · ${disableWhen}` : ""}
                    </p>
                  )}
                  {!entry.disabled && inlineError && (
                    <div className="flex items-center gap-2 min-w-0">
                      <span className={`text-[10px] truncate ${semantic.textClass}`} title={inlineError}>
                        {inlineError}
                      </span>
                      {canRetry && (
                        <button
                          type="button"
                          onClick={() => handleSingleTest(entry)}
                          className="shrink-0 text-[10px] font-medium text-primary hover:underline"
                        >
                          Retry
                        </button>
                      )}
                    </div>
                  )}
                </div>
              </div>
              <div className="flex items-center justify-between gap-1 border-t border-border/50 pt-2">
                <div className="flex items-center gap-0.5 min-w-0">
                  <button onClick={() => handleSingleTest(entry)} disabled={testing || !entry.hasConnection || entry.disabled || !TESTABLE_CATEGORIES.has(entry.category)} title={entry.disabled ? "Disabled — re-enable to test" : !TESTABLE_CATEGORIES.has(entry.category) ? "Testing is unavailable for this model type" : entry.hasConnection ? "Quick health check" : "No connection"} className={`p-1 rounded hover:bg-sidebar disabled:opacity-40 ${testing ? "text-blue-500" : "text-text-muted hover:text-primary"}`}>
                    <span className={`material-symbols-outlined text-base ${testing ? "motion-safe:animate-spin" : ""}`}>{testing ? "progress_activity" : "play_arrow"}</span>
                  </button>
                  <Link
                    to={testerHref}
                    title="Open in Model Tester"
                    className="p-1 rounded text-text-muted hover:text-primary hover:bg-sidebar"
                  >
                    <span className="material-symbols-outlined text-base">biotech</span>
                  </Link>
                  <button onClick={() => setHidden(entry, !entry.hidden)} title={entry.hidden ? "Show" : "Hide"} className="p-1 rounded text-text-muted hover:text-primary hover:bg-sidebar">
                    <span className="material-symbols-outlined text-base">{entry.hidden ? "visibility_off" : "visibility"}</span>
                  </button>
                  {entry.disabled ? (
                    <button onClick={() => handleEnable(entry)} title="Re-enable — allow this model again" className="flex items-center gap-1 px-2 py-1 rounded border border-amber-500/40 text-[11px] font-medium text-amber-500 hover:text-green-500 hover:border-green-500/40 hover:bg-sidebar">
                      <span className="material-symbols-outlined text-sm">undo</span>
                      Re-enable
                    </button>
                  ) : (
                    <button onClick={() => setConfirmDisable(entry)} title="Disable — exclude from model selectors and combos" className="p-1 rounded text-text-muted hover:text-amber-500 hover:bg-sidebar">
                      <span className="material-symbols-outlined text-base">block</span>
                    </button>
                  )}
                  <button
                    onClick={() => copy(entry.fullModel, `avail-${entry.key}`)}
                    title={`Copy full id: ${entry.fullModel}`}
                    className="p-1 rounded text-text-muted hover:text-primary hover:bg-sidebar"
                  >
                    <span className="material-symbols-outlined text-base">{copied === `avail-${entry.key}` ? "check" : "content_copy"}</span>
                  </button>
                </div>
                <button onClick={() => setCompatEntry(entry)} title="Compatibility" className="flex items-center gap-1 px-2 py-1 rounded-lg border border-border text-[11px] text-text-muted hover:text-primary hover:border-primary/40 whitespace-nowrap shrink-0">
                  <span className="material-symbols-outlined text-sm">tune</span>
                  <span>Compat</span>
                </button>
              </div>
            </div>
          );
        })}
      </div>
      {filtered.length === 0 && <p className="text-xs text-text-muted">No models match the current filters.</p>}
      {visibleEntries.length < filtered.length && (
        <div ref={loadMoreSentinelRef} className="flex flex-col items-center gap-2 py-2 text-xs text-text-muted">
          <span>
            Showing {visibleEntries.length} of {filtered.length} matching models
          </span>
          <button
            type="button"
            onClick={() => setVisibleLimit((prev) => Math.min(filtered.length, prev + LOAD_MORE_MODELS_BATCH))}
            className="px-3 py-1.5 rounded-lg border border-border text-text-main hover:text-primary hover:border-primary/40 transition-colors"
          >
            Show more ({filtered.length - visibleEntries.length} remaining)
          </button>
        </div>
      )}

      {compatEntry && <CompatibilityModal entry={compatEntry} onClose={() => setCompatEntry(null)} />}
      {confirmDisable && (
        <ConfirmModal
          isOpen
          title="Disable model?"
          message={`${confirmDisable.fullModel} will be removed from model selectors and excluded from combo fallback. It stays stored and can be re-enabled later.`}
          confirmText="Disable"
          onClose={() => setConfirmDisable(null)}
          onConfirm={() => handleDisable(confirmDisable)}
        />
      )}
    </div>
  );
}
