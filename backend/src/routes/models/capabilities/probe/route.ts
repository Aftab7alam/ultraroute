import { getProviderConnections } from "../../../../lib/localDb.js";
import { getSyncedModels } from "../../../../lib/models/modelSync.js";
import { resolveModelKind } from "../../../../lib/models/modelKind.js";
import {
  MAX_CAPABILITY_MODELS,
  probeModelCapabilities,
} from "../../../../lib/models/capabilityProbes.js";
import { bulkGetMetadata } from "../../../../lib/models/modelMetadata.js";
import { PROVIDER_MODELS } from "../../../../../open-sse/config/providerModels.js";
import { AI_PROVIDERS, getProviderAlias } from "../../../../shared/constants/providers.js";

function isChat(modelId, providerId, provider, providerModels) {
  return resolveModelKind({ modelId, providerId, provider, providerModels }) === "chat";
}

async function collectConnectedChatModels(requested) {
  const connections = await getProviderConnections({ isActive: true }).catch(() => []);
  const connected = new Set((connections || []).map((c) => c.provider).filter(Boolean));
  if (connected.size === 0) return [];

  if (Array.isArray(requested) && requested.length > 0) {
    return requested
      .map((model) => String(model || "").trim())
      .filter(Boolean)
      .filter((fullModel) => {
        const slash = fullModel.indexOf("/");
        const alias = slash > 0 ? fullModel.slice(0, slash) : "";
        const modelId = slash > 0 ? fullModel.slice(slash + 1) : fullModel;
        const providerId = Object.keys(AI_PROVIDERS).find((id) => (getProviderAlias(id) || id) === alias) || alias;
        if (!connected.has(providerId)) return false;
        const providerModels = PROVIDER_MODELS[alias] || PROVIDER_MODELS[providerId] || [];
        return isChat(modelId, providerId, AI_PROVIDERS[providerId], providerModels);
      })
      .slice(0, MAX_CAPABILITY_MODELS);
  }

  const out = new Set();
  const synced = await getSyncedModels(null).catch(() => ({}));
  for (const record of Object.values(synced || {})) {
    if (!record?.id || record.stale) continue;
    const alias = record.storageAlias || record.providerAlias;
    if (!alias) continue;
    const providerId = Object.keys(AI_PROVIDERS).find((id) => (getProviderAlias(id) || id) === alias) || alias;
    if (!connected.has(providerId)) continue;
    const providerModels = PROVIDER_MODELS[alias] || PROVIDER_MODELS[providerId] || [];
    if (!isChat(record.id, providerId, AI_PROVIDERS[providerId], providerModels)) continue;
    out.add(`${alias}/${record.id}`);
    if (out.size >= MAX_CAPABILITY_MODELS) return [...out];
  }

  for (const providerId of connected) {
    const alias = getProviderAlias(providerId) || providerId;
    const models = PROVIDER_MODELS[alias] || PROVIDER_MODELS[providerId] || [];
    for (const model of models) {
      if (!model?.id) continue;
      if (!isChat(model.id, providerId, AI_PROVIDERS[providerId], models)) continue;
      out.add(`${alias}/${model.id}`);
      if (out.size >= MAX_CAPABILITY_MODELS) return [...out];
    }
  }
  return [...out];
}

/**
 * PUT /api/models/capabilities/probe
 * Body: { models?: string[] }
 *
 * Bounded to 25 chat models of connected providers, 3s per probe, sequential
 * per provider with a 250ms gap. Already-probed capabilities are skipped, so a
 * repeat run never downgrades an existing result.
 */
export async function PUT_handler(req, res) {
  try {
    const models = await collectConnectedChatModels(req.body?.models);
    if (models.length === 0) {
      return res.json({ probed: 0, models: [], message: "No connected chat models to probe" });
    }
    // Derive the origin from the request: never hardcode a port.
    const baseUrl = `${req.protocol}://${req.get("host")}`;
    const records = await bulkGetMetadata(models);
    const existing = {};
    for (const model of models) existing[model] = records[model]?.capabilities || {};
    const results = await probeModelCapabilities(models, { baseUrl, existing });
    return res.json({ probed: results.length, models: results });
  } catch (error) {
    console.error("[API] Capability probe failed:", error);
    return res.status(500).json({ error: "Capability probe failed" });
  }
}
