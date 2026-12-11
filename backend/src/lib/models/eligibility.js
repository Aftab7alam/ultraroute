import { getBlockedModels } from "../db/index.js";
import { getDisabledModels } from "../db/index.js";
import { getCustomModels, getModelAliases } from "../db/index.js";
import { getModelTestResults } from "./modelTestRepo.js";
import { getProviderConnections } from "../localDb.js";
import { getSyncedModels } from "./modelSync.js";
import { PROVIDER_MODELS, PROVIDER_ID_TO_ALIAS } from "../../../open-sse/config/providerModels.js";
import { AI_PROVIDERS, FREE_PROVIDERS, getProviderAlias } from "../../shared/constants/providers.js";

const MODEL_CATEGORY_ALIASES = {
  chat: "chat",
  llm: "chat",
  image: "image",
  text2img: "image",
  texttoimage: "image",
  tts: "tts",
  texttospeech: "tts",
  stt: "stt",
  asr: "stt",
  speechtotext: "stt",
  embedding: "embedding",
  embeddings: "embedding",
  video: "video",
  websearch: "search",
  webfetch: "search",
  webfetchsearch: "search",
  search: "search",
};

function normalizeModelCategory(value) {
  const key = String(value || "").replace(/[^a-z0-9]/gi, "").toLowerCase();
  return MODEL_CATEGORY_ALIASES[key] || null;
}

/**
 * Map a requested working-list kind to its catalog category and the storage
 * kinds that satisfy it (results are keyed `fullModel::kind`).
 * Returns `null` for no filter and for unknown kinds.
 */
function resolveWorkingKind(kind) {
  const raw = String(kind || "").trim().toLowerCase();
  if (!raw) return null;
  if (raw === "imagetotext") return { category: "chat", storageKinds: ["imagetotext"] };
  const category = normalizeModelCategory(raw);
  if (!category) return null;
  if (category === "chat") return { category, storageKinds: ["llm", "chat"] };
  if (category === "search") return { category, storageKinds: ["search", "websearch"] };
  return { category, storageKinds: [category] };
}

export function classifyModelCategory(model, provider = {}) {
  const providerCategory = normalizeModelCategory(
    provider.mediaType || provider.mediaKind || provider.category
  );
  if (providerCategory) return providerCategory;

  const modelId = String(model?.id || model?.model || "");
  for (const [category, configKey] of [
    ["tts", "ttsConfig"],
    ["stt", "sttConfig"],
    ["image", "imageConfig"],
    ["embedding", "embeddingConfig"],
    ["video", "videoConfig"],
  ]) {
    const configModels = provider[configKey]?.models;
    if (Array.isArray(configModels) && configModels.some((entry) => entry?.id === modelId)) {
      return category;
    }
  }

  const serviceKinds = Array.isArray(provider.serviceKinds) ? provider.serviceKinds : [];
  const mappedKinds = [...new Set(serviceKinds.map(normalizeModelCategory).filter((kind) => kind && kind !== "chat"))];
  if (!serviceKinds.some((kind) => normalizeModelCategory(kind) === "chat") && mappedKinds.length === 1) {
    return mappedKinds[0];
  }

  const providerText = [provider.id, provider.alias, provider.name].filter(Boolean).join(" ").toLowerCase();
  if (/\b(?:google[-\s]?tts|edge[-\s]?tts|elevenlabs|aws[-\s]?polly|polly|local[-\s]?device|tortoise|coqui|playht|inworld[-\s]?tts)\b/.test(providerText)) {
    return "tts";
  }

  const explicitModelCategory = normalizeModelCategory(
    model?.mediaType || model?.category || model?.type || model?.kind || model?.kinds?.[0]
  );
  if (explicitModelCategory && explicitModelCategory !== "chat") return explicitModelCategory;

  const metadataValues = [
    model?.id,
    model?.model,
    model?.name,
    model?.displayName,
    model?.description,
    ...(Array.isArray(model?.capabilities) ? model.capabilities : []),
    ...(Array.isArray(model?.modalities) ? model.modalities : []),
    ...(Array.isArray(model?.tags) ? model.tags : []),
  ];
  const metadata = metadataValues.filter(Boolean).join(" ").toLowerCase();

  if (/\b(?:whisper|stt|asr|speech[-_\s]?to[-_\s]?text|transcription)\b/.test(metadata)) return "stt";
  if (/\b(?:tts|text[-_\s]?to[-_\s]?speech|speech|voice[-_\s]?synthesis)\b/.test(metadata)) return "tts";
  if (/\b(?:flux|dall-?e|imagen|stable[-_\s]?diffusion|sdxl|text[-_\s]?to[-_\s]?image|image[-_\s]?generation)\b/.test(metadata)) return "image";
  if (/\b(?:embed|bge|e5|embedding|vector)\b/.test(metadata)) return "embedding";
  if (/\b(?:sora|veo|kling|video|runway|seedance|hailuo)\b/.test(metadata)) return "video";
  if (/\b(?:sonar|search|perplexity|web[-_\s]?(?:fetch|search))\b/.test(metadata)) return "search";

  return "chat";
}

/**
 * Centralized server-side model eligibility.
 *
 * Two independent flags (both keyed `{providerAliasOrId: [modelId]}`):
 * - disabled (disabledModels kv scope): excluded from selectors and working lists.
 * - blocked (modelBlocks kv scope): removed from lists AND rejected at request time.
 *
 * Test status comes from modelTestRepo keyed by full "alias/model" string:
 * ok (passed) | error (failed/timeout) | untested (no record).
 */

export function splitModelRef(fullModel) {
  const s = String(fullModel || "");
  const slash = s.indexOf("/");
  if (slash <= 0) return { alias: "", id: s };
  return { alias: s.slice(0, slash), id: s.slice(slash + 1) };
}

export function isModelBlocked(provider, modelId, alias, blocks) {
  if (!blocks) return false;
  const keys = new Set([provider, alias].filter(Boolean));
  for (const key of keys) {
    const list = blocks[key];
    if (Array.isArray(list) && list.includes(modelId)) return true;
  }
  return false;
}

export function isModelHidden(provider, modelId, alias, hidden) {
  if (!hidden) return false;
  const keys = new Set([provider, alias].filter(Boolean));
  for (const key of keys) {
    const list = hidden[key];
    if (Array.isArray(list) && list.includes(modelId)) return true;
  }
  return false;
}

export async function loadBlocks() {
  try {
    return await getBlockedModels();
  } catch {
    return {};
  }
}

export async function loadModelRestrictions() {
  const [blocked, disabled] = await Promise.all([getBlockedModels(), getDisabledModels()]);
  return { blocked, disabled };
}

/**
 * Filter combo member model strings, dropping disabled and blocked ones.
 * @returns {{ eligible: string[], blocked: string[] }}
 */
export function partitionComboModels(models, blocks, disabled = {}, getModelRef = (model) => model) {
  const eligible = [];
  const blocked = [];
  for (const model of models || []) {
    const { alias, id } = splitModelRef(getModelRef(model));
    if (isModelBlocked(alias, id, alias, blocks) || isModelHidden(alias, id, alias, disabled)) blocked.push(model);
    else eligible.push(model);
  }
  return { eligible, blocked };
}

export async function getEligibleComboModels(models, getModelRef) {
  const { blocked: blocks, disabled } = await loadModelRestrictions();
  return partitionComboModels(models, blocks, disabled, getModelRef);
}

/**
 * Centralized eligible-working-models query.
 * THE shared definition used by the Models Working filter, the Playground
 * working list/count, and Combos eligibility:
 * working = latest test passed AND NOT disabled AND NOT blocked.
 *
 * Universe mirrors the Models page default view (connected providers +
 * no-auth free providers): static catalog + custom models + user aliases,
 * keyed by full "alias/upstream-id" exactly like test records.
 * Live-discovered-only models are covered because tests are keyed by the
 * same full-model strings the router resolves.
 *
 * @param {object} [options]
 * @param {string} [options.providerAlias] - scope to one provider alias
 * @param {string} [options.kind] - restrict to one kind ("image", "stt", ...);
 *   without it only chat models are returned, matching the historical list.
 * @returns {Promise<Array<{provider, alias, id, fullModel, name, testedAt, kind}>>}
 */
export async function getWorkingModels(options = {}) {
  const { providerAlias = null, kind = null } = options || {};
  // An explicitly requested but unknown kind must not silently fall back to chat.
  if (String(kind || "").trim() && !resolveWorkingKind(kind)) return [];
  const workingKind = resolveWorkingKind(kind);
  const [connections, customModels, modelAliases, disabled, blocks, results, synced] = await Promise.all([
    getProviderConnections().catch(() => []),
    getCustomModels().catch(() => []),
    getModelAliases().catch(() => ({})),
    getDisabledModels(),
    loadBlocks(),
    getModelTestResults().catch(() => ({})),
    // Sync-discovered models (OpenAI/Anthropic-compatible nodes have no static
    // catalog — without this their models could never appear as working).
    getSyncedModels(null).catch(() => ({})),
  ]);

  const connected = new Set(
    (connections || []).filter((c) => c?.isActive !== false).map((c) => c.provider || c.id)
  );
  const eligibleProvider = (pid) => connected.has(pid) || FREE_PROVIDERS[pid]?.noAuth;

  const requestedCategory = workingKind ? workingKind.category : "chat";

  const resultRecordFor = (fullModel) => {
    if (!workingKind) return results[fullModel];
    for (const storageKind of workingKind.storageKinds) {
      const record = results[`${fullModel}::${storageKind}`];
      if (record) return record;
    }
    return null;
  };

  const out = new Map(); // fullModel -> entry (dedupe across sources)
  const consider = (providerId, modelId, name, modelMeta) => {
    if (!modelId) return;
    const alias = getProviderAlias(providerId) || providerId;
    if (providerAlias && alias !== providerAlias) return;
    const fullModel = `${alias}/${modelId}`;
    if (out.has(fullModel)) return;
    if (isModelHidden(providerId, modelId, alias, disabled)) return;
    if (isModelBlocked(providerId, modelId, alias, blocks)) return;
    const category = classifyModelCategory(modelMeta || { id: modelId }, AI_PROVIDERS[providerId]);
    if (category !== requestedCategory) return;
    const rec = resultRecordFor(fullModel);
    if (rec?.status !== "passed") return;
    out.set(fullModel, {
      provider: providerId,
      alias,
      id: modelId,
      fullModel,
      name: name || modelId,
      testedAt: rec.testedAt || null,
      kind: category,
    });
  };

  for (const pid of Object.keys(AI_PROVIDERS)) {
    if (!eligibleProvider(pid)) continue;
    const palias = getProviderAlias(pid) || pid;
    for (const m of PROVIDER_MODELS[palias] || PROVIDER_MODELS[pid] || []) {
      consider(pid, m.id, m.name || m.id, m);
    }
  }
  for (const m of customModels || []) {
    const pid = Object.keys(AI_PROVIDERS).find((id) => (getProviderAlias(id) || id) === m.providerAlias)
      || m.providerAlias;
    if (!eligibleProvider(pid)) continue;
    consider(pid, m.id, m.name || m.id, m);
  }
  // Sync-discovered catalog: keyed "storageAlias|modelId". Compatible-provider
  // nodes store models under the node id (providerId === storageAlias), so the
  // connection check below works unchanged.
  for (const record of Object.values(synced || {})) {
    if (!record || !record.id || record.stale) continue;
    const storageAlias = record.storageAlias || record.providerAlias;
    if (!storageAlias) continue;
    const pid = Object.keys(AI_PROVIDERS).find((k) => (getProviderAlias(k) || k) === storageAlias) || storageAlias;
    if (!eligibleProvider(pid)) continue;
    consider(pid, record.id, record.name || record.id, record);
  }

  for (const [aliasName, fullModel] of Object.entries(modelAliases || {})) {
    if (typeof fullModel !== "string" || !fullModel.includes("/")) continue;
    const { alias, id } = splitModelRef(fullModel);
    if (!id) continue;
    const pid = Object.keys(AI_PROVIDERS).find((k) => (getProviderAlias(k) || k) === alias) || alias;
    if (!eligibleProvider(pid)) continue;
    if (!out.has(fullModel)) {
      consider(pid, id, aliasName, { id });
    }
  }

  return [...out.values()].sort((a, b) => a.name.localeCompare(b.name));
}
