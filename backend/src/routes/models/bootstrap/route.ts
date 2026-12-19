import {
  getProviderConnections,
  getProviderNodes,
  getCustomModels,
  getModelAliases,
} from "../../../models/index.js";
import { getDisabledModels } from "../../../lib/disabledModelsDb.js";
import { getBlockedModels } from "../../../lib/modelBlocksDb.js";
import { getSyncedModels } from "../../../lib/models/modelSync.js";
import { getLeanModelTestResults } from "../../../lib/models/modelTestRepo.js";
import { getAllCapabilitiesSummary } from "../../../lib/models/modelMetadata.js";
import {
  isOpenAICompatibleProvider,
  isAnthropicCompatibleProvider,
  isCustomEmbeddingProvider,
} from "../../../shared/constants/providers.js";

export const dynamic = "force-dynamic";

// GET /api/models/bootstrap - Single payload for the Models catalog page.
export async function GET_handler(_req, res) {
  try {
    const [
      connections,
      nodes,
      customModels,
      syncedRaw,
      aliases,
      disabled,
      blocked,
      testResults,
      capabilities,
    ] = await Promise.all([
      getProviderConnections(),
      getProviderNodes().catch(() => []),
      getCustomModels(),
      getSyncedModels(null),
      getModelAliases(),
      getDisabledModels(),
      getBlockedModels(),
      getLeanModelTestResults(),
      getAllCapabilitiesSummary(),
    ]);

    const nodeNameMap: Record<string, string> = {};
    for (const node of nodes || []) {
      if (node?.id && node?.name) nodeNameMap[node.id] = node.name;
    }

    const safeConnections = (connections || []).map((c) => {
      const isCustom = isOpenAICompatibleProvider(c.provider)
        || isAnthropicCompatibleProvider(c.provider)
        || isCustomEmbeddingProvider(c.provider);
      const providerName = isCustom
        ? (nodeNameMap[c.provider] || c.providerSpecificData?.nodeName || null)
        : null;
      const name = isCustom
        ? (c.name || providerName || c.provider)
        : c.name;
      return {
        ...c,
        name,
        ...(isCustom ? { providerName: providerName || c.provider } : {}),
        apiKey: undefined,
        accessToken: undefined,
        refreshToken: undefined,
        idToken: undefined,
      };
    });

    const syncedModels = Object.values(syncedRaw || {})
      .filter((m: any) => m && m.id && !m.stale)
      .map((m: any) => ({
        id: m.id,
        name: m.name || m.id,
        type: m.type || "llm",
        storageAlias: m.storageAlias,
        providerAlias: m.storageAlias,
        fullModel: m.fullModel || `${m.storageAlias}/${m.id}`,
        isFree: !!m.isFree,
        contextLength: m.contextLength ?? null,
        manual: !!m.manual,
        source: m.source || "synced",
      }));

    return res.json({
      connections: safeConnections,
      nodes: nodes || [],
      customModels: customModels || [],
      syncedModels,
      aliases: aliases || {},
      disabled: disabled || {},
      blocked: blocked || {},
      testResults: testResults || {},
      capabilities: capabilities || {},
    });
  } catch (error) {
    console.error("[models/bootstrap] failed:", error);
    return res.status(500).json({ error: "Failed to load models catalog" });
  }
}
