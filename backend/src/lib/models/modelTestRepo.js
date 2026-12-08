import { makeKv } from "../db/helpers/kvStore.js";

const store = makeKv("modelTestResults");

export async function saveModelTestResult(fullModel, result) {
  if (!fullModel || typeof fullModel !== "string") return;
  await store.set(fullModel, {
    status: result.status,
    latencyMs: result.latencyMs ?? null,
    statusCode: result.statusCode ?? null,
    errorCode: result.errorCode ?? null,
    errorMessage: result.errorMessage ?? null,
    testedAt: result.testedAt ?? new Date().toISOString(),
  });
}

export async function getModelTestResults(providerAlias) {
  const all = await store.getAll();
  if (!providerAlias) return all;
  const prefix = `${providerAlias}/`;
  const out = {};
  for (const [key, value] of Object.entries(all)) {
    if (key.startsWith(prefix)) out[key] = value;
  }
  return out;
}

export async function clearModelTestResults(providerAlias) {
  if (!providerAlias) return;
  await store.removeByPrefix(`${providerAlias}/`);
}
