import { getProviderConnections } from "../../../lib/localDb.js";
import { getBlockedModels, getDisabledModels } from "../../../lib/db/index.js";
import { getModelTestResults } from "../../../lib/models/modelTestRepo.js";
import { getMetadataSources, getModelMetadata } from "../../../lib/models/modelMetadata.js";
import { resolveModelKind } from "../../../lib/models/modelKind.js";
import { PROVIDER_MODELS } from "../../../../open-sse/config/providerModels.js";
import { AI_PROVIDERS, FREE_PROVIDERS, getProviderAlias } from "../../../shared/constants/providers.js";
import { activeLocks, buildReadiness, maskSecret, probeCurl } from "../../../lib/models/compatibility.js";

function splitFullModel(fullModel) {
  const s = String(fullModel || "");
  const slash = s.indexOf("/");
  if (slash <= 0) return { alias: "", id: s };
  return { alias: s.slice(0, slash), id: s.slice(slash + 1) };
}

function getProviderEntry(alias, providerId) {
  return AI_PROVIDERS[providerId]
    || Object.values(AI_PROVIDERS).find((p) => p.alias === alias || p.id === providerId)
    || FREE_PROVIDERS[providerId]
    || Object.values(FREE_PROVIDERS).find((p) => p.alias === alias || p.id === providerId)
    || null;
}

function providerIdFor(alias) {
  return Object.keys(AI_PROVIDERS).find((id) => (getProviderAlias(id) || id) === alias)
    || Object.keys(FREE_PROVIDERS).find((id) => (getProviderAlias(id) || id) === alias)
    || alias;
}


/**
 * GET /api/models/compatibility?fullModel=alias/model&kind=&hidden=
 *
 * Everything the compatibility modal needs, computed honestly: readiness has a
 * single reason sentence, unknown metadata stays null, and secrets are masked.
 */
export async function GET(req, res) {
  try {
    const fullModel = String(req.query.fullModel || "").trim();
    if (!fullModel || !fullModel.includes("/")) {
      return res.status(400).json({ error: "fullModel is required as alias/model" });
    }
    const { alias, id: modelId } = splitFullModel(fullModel);
    const providerId = providerIdFor(alias);
    const provider = getProviderEntry(alias, providerId);
    const providerModels = PROVIDER_MODELS[alias] || PROVIDER_MODELS[providerId] || [];
    const kind = String(req.query.kind || "").trim()
      || resolveModelKind({
        modelId,
        providerId,
        provider: provider || {},
        providerModels,
      });
    const hidden = req.query.hidden === "1" || req.query.hidden === "true";

    const [connectionsAll, disabled, blocked, results, metadata] = await Promise.all([
      getProviderConnections({ provider: providerId }).catch(() => []),
      getDisabledModels().catch(() => ({})),
      getBlockedModels().catch(() => ({})),
      getModelTestResults().catch(() => ({})),
      getModelMetadata(fullModel).catch(() => null),
    ]);

    const connections = (connectionsAll || []).filter((c) => c?.isActive !== false);
    const disabledList = [...(disabled?.[alias] || []), ...(disabled?.[providerId] || [])];
    const blockedList = [...(blocked?.[alias] || []), ...(blocked?.[providerId] || [])];
    const readiness = buildReadiness({
      hidden,
      blocked: blockedList.includes(modelId),
      disabled: disabledList.includes(modelId),
      connections,
      modelId,
      provider,
      providerId,
    });

    const history = [];
    for (const [key, value] of Object.entries(results || {})) {
      if (key !== fullModel && !key.startsWith(`${fullModel}::`)) continue;
      history.push({ ...value, key });
    }
    history.sort((a, b) => new Date(b.testedAt || 0) - new Date(a.testedAt || 0));
    const probeHistory = history.slice(0, 5);
    const lastProbe = results?.[`${fullModel}::${kind}`]
      || results?.[`${fullModel}::llm`]
      || results?.[fullModel]
      || probeHistory[0]
      || null;

    const locks = connections.flatMap((connection) => activeLocks(connection, modelId).map((lock) => ({
      ...lock,
      connectionId: connection.id,
      connectionName: connection.name || connection.email || connection.id,
    })));

    const primary = connections[0] || null;
    const secret = primary?.apiKey || primary?.accessToken || null;
    const baseUrl = `${req.protocol}://${req.get("host")}`;

    return res.json({
      model: {
        fullModel,
        providerAlias: alias,
        providerId,
        id: modelId,
        name: modelId,
        kind,
      },
      metadata,
      metadataSources: getMetadataSources(metadata),
      provider: provider ? {
        id: provider.id,
        alias: provider.alias,
        name: provider.name,
        noAuth: !!provider.noAuth,
        website: provider.website || null,
        notice: provider.notice || null,
      } : {
        id: providerId,
        alias,
        name: providerId,
        noAuth: false,
        website: null,
        notice: null,
      },
      readiness,
      lastProbe,
      probeHistory,
      connections: connections.map((connection) => ({
        id: connection.id,
        name: connection.name || connection.email || connection.id,
        authType: connection.authType || null,
        isActive: connection.isActive !== false,
        testStatus: connection.testStatus || null,
        lastError: connection.lastError || null,
        lastTested: connection.lastTested || null,
        // Masked: never expose a full apiKey/accessToken.
        maskedKey: maskSecret(connection.apiKey || connection.accessToken),
        usage: {
          lastBalance: connection.last_balance ?? null,
          rateLimitedUntil: connection.rateLimitedUntil ?? null,
          coolingUntil: connection.cooling_until ?? null,
          consecutiveUseCount: connection.consecutiveUseCount ?? null,
        },
        locks: activeLocks(connection, modelId),
      })),
      locks,
      usage: connections.length === 0 ? null : {
        connections: connections.length,
        lastBalance: primary?.last_balance ?? null,
        rateLimitedUntil: primary?.rateLimitedUntil ?? null,
      },
      probe: {
        kind,
        curl: probeCurl(baseUrl, kind, fullModel, secret),
      },
    });
  } catch (error) {
    console.error("[API] Compatibility lookup failed:", error);
    return res.status(500).json({ error: "Compatibility lookup failed" });
  }
}
