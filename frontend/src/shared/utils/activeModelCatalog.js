import { AI_PROVIDERS, getProviderAlias, getProviderByAlias } from "@/shared/constants/providers";
import { getModelsByProviderId } from "@/shared/constants/models";
import { classifyModelCategory, isModelBlocked, isModelHidden } from "./modelEligibility";
import { getProviderDisplayName } from "./providerNaming";

// Providers that need no connection/API key to be used. Derived from the
// provider registry so newly added no-auth providers (search, local TTS, ...)
// are picked up automatically.
export const READY_NO_AUTH_PROVIDER_IDS = new Set(
  Object.entries(AI_PROVIDERS || {})
    .filter(([, provider]) => provider?.noAuth === true)
    .map(([id]) => id)
);

export function normalizeProviderKey(value) {
  return String(value || "").trim().toLowerCase().replace(/[^a-z0-9]/g, "");
}

function providerTokens(provider = {}) {
  return [
    provider.providerId,
    provider.provider,
    provider.providerSlug,
    provider.slug,
    provider.providerAlias,
    provider.alias,
    provider.prefix,
    provider.providerName,
    provider.name,
    provider.id,
  ].filter(Boolean);
}

function buildProviderIndex(connections, providerNodes) {
  const records = new Map();
  const aliases = new Map();
  const addAlias = (value, record, replace = false) => {
    const token = normalizeProviderKey(value);
    if (token && (replace || !aliases.has(token))) aliases.set(token, record);
  };
  const makeRecord = ({ id, alias, name, slug, node, connection, isConnected = false }) => {
    const key = normalizeProviderKey(id || alias || slug || name);
    if (!key) return null;
    let record = records.get(key);
    if (!record) {
      record = {
        providerKey: key,
        providerId: id || alias || slug || name,
        providerAlias: alias || id || slug || name,
        providerName: name || id || alias || slug,
        providerSlug: slug || id || alias,
        node: node || null,
        connection: connection || null,
        isConnected: !!isConnected,
        aliases: new Set(),
      };
      records.set(key, record);
    } else {
      record.node ||= node || null;
      record.connection ||= connection || null;
      record.isConnected ||= !!isConnected;
      if (name && (!record.providerName || record.providerName === record.providerId)) record.providerName = name;
      if (alias && record.providerAlias === record.providerId) record.providerAlias = alias;
    }
    return record;
  };
  const register = (record, values, replace = false) => {
    if (!record) return;
    for (const value of values) {
      if (!value) continue;
      record.aliases.add(normalizeProviderKey(value));
      addAlias(value, record, replace);
    }
  };

  for (const [id, provider] of Object.entries(AI_PROVIDERS)) {
    const record = makeRecord({
      id,
      alias: provider.alias || id,
      name: provider.name || id,
      slug: provider.slug || id,
      isConnected: READY_NO_AUTH_PROVIDER_IDS.has(id),
    });
    register(record, [id, provider.alias, provider.slug], true);
    register(record, [provider.name]);
  }

  for (const node of providerNodes || []) {
    if (!node?.id) continue;
    const record = makeRecord({
      id: node.id,
      alias: node.prefix || node.id,
      name: node.name || node.id,
      slug: node.slug || node.id,
      node,
    });
    register(record, [node.id, node.prefix, node.slug], true);
    register(record, [node.name]);
  }

  for (const connection of connections || []) {
    if (!connection) continue;
    const tokens = providerTokens(connection);
    const matched = tokens.map((token) => aliases.get(normalizeProviderKey(token))).find(Boolean);
    const node = (providerNodes || []).find((entry) => (
      normalizeProviderKey(entry.id) === normalizeProviderKey(connection.provider)
      || normalizeProviderKey(entry.prefix) === normalizeProviderKey(connection.providerSpecificData?.prefix)
      || normalizeProviderKey(entry.name) === normalizeProviderKey(connection.providerName)
    ));
    const customId = connection.providerId || connection.provider || node?.id
      || connection.providerSlug || connection.providerName || connection.id;
    const record = matched || makeRecord({
      id: customId,
      alias: node?.prefix || connection.providerSpecificData?.prefix || customId,
      name: connection.providerName || node?.name || connection.providerSpecificData?.nodeName || connection.name || customId,
      slug: connection.providerSlug || node?.slug || customId,
      node,
      connection,
    });
    if (!record) continue;
    record.isConnected ||= connection.isActive === true;
    record.connection ||= connection;
    record.node ||= node || null;
    register(record, tokens, true);
    if (node) register(record, [node.id, node.prefix, node.name], true);
  }

  const resolve = (values) => {
    for (const value of values) {
      const record = aliases.get(normalizeProviderKey(value));
      if (record) return record;
    }
    return null;
  };
  return { records, aliases, resolve };
}

function testStatusFor(fullModel, providerId, providerAlias, id, testResults) {
  const record = testResults?.[fullModel]
    || testResults?.[`${providerAlias}/${id}`]
    || testResults?.[`${providerId}/${id}`];
  if (record === "ok" || record?.status === "passed" || record?.status === "ok") return "passed";
  if (record === "error") return "failed";
  return record?.status || "untested";
}

export function buildActiveModelCatalog({
  providerIds = Object.keys(AI_PROVIDERS),
  providerFilter = "all",
  connections = [],
  providerNodes = [],
  customModels = [],
  syncedModels = [],
  modelAliases = {},
  testResults = {},
  hiddenMap = {},
  disabledMap = {},
  blocksMap = {},
} = {}) {
  const providerIndex = buildProviderIndex(connections, providerNodes);
  const nodeNames = Object.fromEntries((providerNodes || [])
    .filter((node) => node?.id && node?.name)
    .map((node) => [node.id, node.name]));
  const connectedProviderKeys = new Set(
    [...providerIndex.records.values()]
      .filter((record) => record.isConnected)
      .map((record) => record.providerKey)
  );
  const hardcodedByAlias = new Map();
  const staticEntries = [];

  for (const providerId of providerIds) {
    const alias = getProviderAlias(providerId);
    let models = [];
    try {
      models = getModelsByProviderId(providerId) || [];
    } catch (error) {
      console.error(`Could not load static models for ${providerId}:`, error);
    }
    hardcodedByAlias.set(alias, new Set(models.map((model) => model.id)));
    for (const model of models) {
      staticEntries.push({ providerId, providerAlias: alias, model, source: "static" });
    }
  }

  const customKeys = new Set((customModels || []).map((model) => `${model.providerAlias}/${model.id}`));
  const syncedIds = new Set();
  const extraEntries = [];

  for (const model of syncedModels || []) {
    const storageAlias = model.storageAlias || model.providerAlias;
    if (!storageAlias || !model.id || model.stale) continue;
    const fullModel = model.fullModel || `${storageAlias}/${model.id}`;
    if (hardcodedByAlias.get(storageAlias)?.has(model.id) || customKeys.has(`${storageAlias}/${model.id}`)) continue;
    syncedIds.add(fullModel);
    extraEntries.push({
      providerId: getProviderByAlias(storageAlias)?.id || storageAlias,
      providerAlias: storageAlias,
      model: { ...model, id: model.id, name: model.name || model.id, isCustom: true },
      fullModel,
      source: "synced",
    });
  }

  for (const model of customModels || []) {
    if (!model?.providerAlias || !model.id) continue;
    extraEntries.push({
      providerId: getProviderByAlias(model.providerAlias)?.id || model.providerAlias,
      providerAlias: model.providerAlias,
      model: { ...model, name: model.name || model.id, isCustom: true },
      fullModel: `${model.providerAlias}/${model.id}`,
      source: "custom",
    });
  }

  const aliasEntries = [];
  for (const [aliasName, fullModel] of Object.entries(modelAliases || {})) {
    if (typeof fullModel !== "string" || !fullModel.includes("/")) continue;
    const slash = fullModel.indexOf("/");
    const providerAlias = fullModel.slice(0, slash);
    const id = fullModel.slice(slash + 1);
    if (!id || hardcodedByAlias.get(providerAlias)?.has(id) || syncedIds.has(fullModel)) continue;
    aliasEntries.push({
      providerId: getProviderByAlias(providerAlias)?.id || providerAlias,
      providerAlias,
      model: { id, name: aliasName, isCustom: true, isFree: /free/i.test(id) },
      fullModel,
      source: "alias",
    });
  }

  const seen = new Set();
  const entries = [];
  for (const entry of [...staticEntries, ...extraEntries, ...aliasEntries]) {
    const fullModel = entry.fullModel || `${entry.providerAlias}/${entry.model.id}`;
    if (seen.has(fullModel)) continue;
    seen.add(fullModel);
    const { providerId, providerAlias, model } = entry;
    const prefix = fullModel.slice(0, fullModel.indexOf("/"));
    const record = providerIndex.resolve([
      model.connectionId,
      model.providerId,
      model.providerSlug,
      providerId,
      providerAlias,
      prefix,
      model.providerName,
    ]);
    const provider = AI_PROVIDERS[providerId] || getProviderByAlias(providerAlias) || {};
    const connection = record?.connection || (connections || []).find((item) => item.provider === providerId) || null;
    const node = record?.node || (providerNodes || []).find((item) => item.id === providerId) || null;
    const displayName = record?.providerName
      || getProviderDisplayName(providerId, { nodeNames, connection, node, providerNodes });
    const hidden = isModelHidden(providerId, providerAlias, model.id, hiddenMap);
    const disabled = isModelHidden(providerId, providerAlias, model.id, disabledMap);
    const blocked = isModelBlocked(providerId, providerAlias, model.id, blocksMap);
    const key = fullModel;
    const providerKey = record?.providerKey || normalizeProviderKey(providerId || providerAlias);

    entries.push({
      key,
      value: fullModel,
      providerKey,
      providerId,
      providerAlias,
      providerSlug: record?.providerSlug || provider.slug || providerId,
      providerName: displayName || providerId || providerAlias,
      id: model.id,
      fullModel,
      name: model.name || model.id,
      kind: model.type || model.kinds?.[0] || "llm",
      category: classifyModelCategory(model, provider),
      isFree: !!model.isFree,
      isCustom: !!model.isCustom || entry.source !== "static",
      hidden,
      disabled,
      blocked,
      hasConnection: connectedProviderKeys.has(providerKey),
      testStatus: testStatusFor(fullModel, providerId, providerAlias, model.id, testResults),
      testRecord: testResults?.[fullModel] || testResults?.[`${providerAlias}/${model.id}`] || null,
      source: entry.source,
    });
  }

  if (providerFilter === "all") return entries;
  if (providerFilter === "connected") return entries.filter((entry) => entry.hasConnection);

  const selected = normalizeProviderKey(providerFilter);
  const selectedRecord = providerIndex.resolve([providerFilter]);
  const selectedKey = selectedRecord?.providerKey || selected;
  return entries.filter((entry) => entry.providerKey === selectedKey);
}
