import {
  getProviderConnections,
  updateProviderConnection,
} from "../../../lib/localDb.js";
import {
  isCompatibleProviderId,
  buildConnectionCurl,
  checkReachability,
  connectionDisplayName,
  connectionHealthState,
  describeConnectionBaseUrl,
  getConnectionCooldowns,
  getTokenState,
  pickProbeModel,
  probeCompatibleCompletion,
  providerDisplayName,
  summarizeProviderHealth,
  truncateMessage,
} from "../../../lib/providers/health.js";
import { getSyncedModels } from "../../../lib/models/modelSync.js";
import { resolveConnectionProxyConfig } from "../../../lib/network/connectionProxy.js";
import { AI_PROVIDERS, getProviderAlias } from "../../../shared/constants/providers.js";
import { pingModelByKind } from "../../models/test/ping.js";
import { testSingleConnection, fetchWithConnectionProxy } from "../[id]/test/testUtils.js";

const LADDER_CONCURRENCY = 3;

function snapshotConnection(connection, now = Date.now()) {
  const baseUrl = describeConnectionBaseUrl(connection);
  return {
    id: connection.id,
    provider: connection.provider,
    providerName: providerDisplayName(connection.provider, [connection]),
    name: connectionDisplayName(connection),
    email: connection.email || null,
    authType: connection.authType || null,
    isActive: connection.isActive !== false,
    state: connectionHealthState(connection, now),
    testStatus: connection.testStatus || "unknown",
    lastError: truncateMessage(connection.lastError),
    lastErrorAt: connection.lastErrorAt || null,
    baseUrl: baseUrl.normalized || baseUrl.configured || null,
    baseUrlConfigured: baseUrl.configured || null,
    baseUrlNormalized: baseUrl.normalized || null,
    baseUrlChanged: baseUrl.changed,
    baseUrlValid: baseUrl.valid,
    baseUrlKind: baseUrl.kind,
    token: getTokenState(connection, now),
    cooldowns: getConnectionCooldowns(connection, now),
    curl: buildConnectionCurl(connection, baseUrl),
  };
}

function summarizeProviders(providers) {
  const connections = providers.flatMap((provider) => provider.connections);
  const count = (state) => connections.filter((connection) => connection.state === state).length;
  return {
    providers: providers.length,
    connections: connections.length,
    ok: count("ok"),
    warning: count("warning"),
    error: count("error"),
    unknown: count("unknown"),
  };
}

// GET /api/providers/health - static per-connection snapshot (no network)
export async function GET(req, res) {
  try {
    const connections = await getProviderConnections();
    const now = Date.now();
    const groups = new Map();

    for (const connection of connections) {
      const provider = connection.provider;
      if (!groups.has(provider)) groups.set(provider, []);
      groups.get(provider).push(connection);
    }

    const providers = [...groups.entries()]
      .map(([provider, providerConnections]) => ({
        provider,
        name: providerDisplayName(provider, providerConnections),
        health: summarizeProviderHealth(providerConnections, now),
        connections: providerConnections.map((connection) => snapshotConnection(connection, now)),
      }))
      .sort((a, b) => a.name.localeCompare(b.name));

    return res.json({
      generatedAt: new Date(now).toISOString(),
      summary: summarizeProviders(providers),
      providers,
    });
  } catch (error) {
    console.log("Error reading provider health:", error);
    return res.status(500).json({ error: "Failed to read provider health" });
  }
}

async function resolveProbeModel(connection) {
  const direct = pickProbeModel(connection);
  if (direct) return direct;
  if (!isCompatibleProviderId(connection.provider)) return null;
  // Compatible nodes store discovered models in the sync KV, not on the
  // connection row, so fall back to the first non-stale synced model.
  try {
    const synced = await getSyncedModels(connection.provider);
    const first = Object.values(synced).find((record) => record && !record.stale);
    return first?.id || null;
  } catch {
    return null;
  }
}

function baseUrlStep(descriptor) {
  if (!descriptor.valid) {
    return {
      status: "failed",
      url: descriptor.configured || null,
      configured: descriptor.configured || null,
      changed: false,
      error: "No valid http(s) base URL configured",
    };
  }
  return {
    status: descriptor.changed ? "warning" : "ok",
    url: descriptor.normalized,
    configured: descriptor.configured || null,
    changed: descriptor.changed,
    error: null,
    detail: descriptor.changed
      ? `Normalised from ${descriptor.configured}`
      : descriptor.kind === "builtin" ? "Provider catalog URL" : "Already normalised",
  };
}

async function runCompletionStep(connection, descriptor, fetchImpl) {
  if (isCompatibleProviderId(connection.provider)) {
    if (!descriptor.valid) {
      return { status: "skipped", error: "Base URL is not valid" };
    }
    const model = await resolveProbeModel(connection);
    if (!model) {
      return {
        status: "skipped",
        error: "No model known for this connection — set a default model or sync models",
      };
    }
    return probeCompatibleCompletion({ connection, descriptor, model, fetchImpl });
  }

  const serviceKinds = AI_PROVIDERS[connection.provider]?.serviceKinds ?? ["llm"];
  if (!serviceKinds.includes("llm")) {
    return { status: "skipped", error: "This provider has no text model to complete" };
  }

  const model = await resolveProbeModel(connection);
  if (!model) {
    return { status: "skipped", error: "No model known for this provider" };
  }

  const alias = getProviderAlias(connection.provider);
  const fullModel = model.includes("/") ? model : `${alias}/${model}`;
  const probe = await pingModelByKind(fullModel, "llm");

  const answeredByOther = probe.connectionId && probe.connectionId !== connection.id
    ? `Answered by a different connection: ${probe.connectionName || probe.connectionId}`
    : null;

  return {
    status: probe.ok ? "ok" : "failed",
    httpStatus: probe.status ?? null,
    latencyMs: probe.latencyMs || 0,
    error: probe.ok ? null : truncateMessage(probe.error),
    model: fullModel,
    connectionId: probe.connectionId || null,
    connectionName: probe.connectionName || null,
    upstreamModel: probe.upstreamModel || null,
    detail: answeredByOther,
  };
}

async function runLadder(connection) {
  const descriptor = describeConnectionBaseUrl(connection);
  let effectiveProxy = null;
  try {
    effectiveProxy = await resolveConnectionProxyConfig(connection.providerSpecificData || {});
  } catch {
    // A broken proxy config must not abort the whole ladder; auth will report it.
  }
  const fetchImpl = (url, options) => fetchWithConnectionProxy(url, options, effectiveProxy);

  const reach = descriptor.valid
    ? await checkReachability(descriptor.normalized, { fetchImpl })
    : { ok: false, url: null, httpStatus: null, latencyMs: 0, error: "No valid base URL configured" };

  const reachability = {
    status: reach.ok ? "ok" : "failed",
    url: reach.url,
    httpStatus: reach.httpStatus,
    latencyMs: reach.latencyMs,
    error: reach.ok ? null : reach.error,
  };

  const baseUrl = baseUrlStep(descriptor);

  let auth;
  if (AI_PROVIDERS[connection.provider]?.noAuth) {
    auth = { status: "skipped", detail: "No authentication required" };
  } else {
    try {
      const result = await testSingleConnection(connection.id);
      auth = {
        status: result.valid ? "ok" : "failed",
        latencyMs: result.latencyMs || 0,
        error: result.valid ? null : truncateMessage(result.error),
        refreshed: !!result.refreshed,
        httpStatus: result.statusCode ?? null,
      };
    } catch (error) {
      auth = { status: "failed", error: truncateMessage(error?.message || String(error)) };
    }
  }

  let completion;
  if (auth.status === "failed") {
    completion = { status: "skipped", error: "Skipped because authentication failed" };
  } else {
    try {
      completion = await runCompletionStep(connection, descriptor, fetchImpl);
    } catch (error) {
      completion = {
        status: "failed",
        error: truncateMessage(error?.message || String(error)),
      };
    }
  }

  const steps = { reachability, baseUrl, auth, completion };
  const failed = Object.values(steps).some((step) => step.status === "failed");
  const warning = Object.values(steps).some((step) => step.status === "warning");
  const overall = failed ? "error" : warning ? "warning" : "ok";

  return {
    ...snapshotConnection(connection),
    overall,
    testedAt: new Date().toISOString(),
    steps,
    curl: buildConnectionCurl(connection, descriptor),
  };
}

async function mapWithConcurrency(items, limit, worker) {
  const results = new Array(items.length);
  let cursor = 0;
  const runners = Array.from({ length: Math.min(limit, items.length) }, async () => {
    while (cursor < items.length) {
      const index = cursor;
      cursor += 1;
      results[index] = await worker(items[index], index);
    }
  });
  await Promise.all(runners);
  return results;
}

// POST /api/providers/health
//   { action: "run", connectionIds?: [] }         run the 4-step ladder
//   { action: "fix-base-url", connectionIds?: [] } normalize stored base URLs
export async function POST_handler(req, res) {
  try {
    const body = req.body || {};
    const action = body.action || "run";
    const requestedIds = Array.isArray(body.connectionIds)
      ? body.connectionIds
      : body.connectionId ? [body.connectionId] : null;

    const allConnections = await getProviderConnections();
    const connections = requestedIds
      ? allConnections.filter((connection) => requestedIds.includes(connection.id))
      : allConnections;

    if (action === "fix-base-url") {
      const results = [];
      for (const connection of connections) {
        const descriptor = describeConnectionBaseUrl(connection);
        if (!descriptor.compatible) {
          results.push({
            connectionId: connection.id,
            updated: false,
            reason: "Built-in providers use fixed catalog URLs",
          });
          continue;
        }
        if (!descriptor.valid) {
          results.push({
            connectionId: connection.id,
            updated: false,
            reason: "Base URL is missing or is not a valid http(s) URL",
          });
          continue;
        }
        if (!descriptor.changed) {
          results.push({
            connectionId: connection.id,
            updated: false,
            unchanged: true,
            baseUrl: descriptor.normalized,
          });
          continue;
        }
        try {
          await updateProviderConnection(connection.id, {
            providerSpecificData: {
              ...(connection.providerSpecificData || {}),
              baseUrl: descriptor.normalized,
            },
          });
          results.push({
            connectionId: connection.id,
            updated: true,
            from: descriptor.configured,
            to: descriptor.normalized,
          });
        } catch (error) {
          results.push({
            connectionId: connection.id,
            updated: false,
            reason: truncateMessage(error?.message || String(error)),
          });
        }
      }
      return res.json({
        action,
        results,
        updated: results.filter((result) => result.updated).length,
        checkedAt: new Date().toISOString(),
      });
    }

    if (action !== "run") {
      return res.status(400).json({ error: "Invalid action. Use: run, fix-base-url" });
    }

    const results = await mapWithConcurrency(connections, LADDER_CONCURRENCY, async (connection) => {
      try {
        return await runLadder(connection);
      } catch (error) {
        return {
          ...snapshotConnection(connection),
          overall: "error",
          testedAt: new Date().toISOString(),
          steps: {
            reachability: { status: "failed", error: truncateMessage(error?.message || String(error)) },
            baseUrl: { status: "skipped" },
            auth: { status: "skipped" },
            completion: { status: "skipped" },
          },
          curl: null,
        };
      }
    });

    const count = (state) => results.filter((result) => result.overall === state).length;
    return res.json({
      action,
      testedAt: new Date().toISOString(),
      summary: {
        total: results.length,
        ok: count("ok"),
        warning: count("warning"),
        error: count("error"),
      },
      results,
    });
  } catch (error) {
    console.log("Error running provider health:", error);
    return res.status(500).json({ error: "Provider health check failed" });
  }
}
