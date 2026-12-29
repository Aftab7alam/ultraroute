// Shared GET-JSON cache for dashboard data: short TTL + in-flight dedupe.
// Tab switches remount pages; without this every visit refires the same
// half-dozen requests. Mutations explicitly invalidate their endpoints.

const entries = new Map(); // url -> { data, expires, fetchedAt }
const inflight = new Map(); // url -> Promise
const MAX_CACHE_ENTRIES = 100;

export const CACHE_TTLS = {
  providers: 30000,
  models: 30000,
  settings: 60000,
  default: 30000,
};

function ttlFor(url) {
  if (url.includes("/api/providers")) return CACHE_TTLS.providers;
  if (url.includes("/api/models/")) return CACHE_TTLS.models;
  if (url.includes("/api/settings") || url.includes("/api/version")) return CACHE_TTLS.settings;
  return CACHE_TTLS.default;
}

function setLruEntry(url, entry) {
  if (entries.has(url)) entries.delete(url);
  entries.set(url, entry);
  while (entries.size > MAX_CACHE_ENTRIES) {
    const oldestKey = entries.keys().next().value;
    if (oldestKey === undefined) break;
    entries.delete(oldestKey);
  }
}

export function getCachedEntry(url) {
  const hit = entries.get(url);
  if (!hit) return null;
  // Touch key for LRU recency without altering expiration
  entries.delete(url);
  entries.set(url, hit);
  return { data: hit.data, expires: hit.expires, fetchedAt: hit.fetchedAt };
}

export async function cachedJson(url, { ttl, force = false } = {}) {
  const now = Date.now();
  if (!force) {
    const hit = entries.get(url);
    if (hit && hit.expires > now) {
      entries.delete(url);
      entries.set(url, hit);
      return hit.data;
    }
    const pending = inflight.get(url);
    if (pending) return pending;
  }
  const token = typeof window !== "undefined" ? localStorage.getItem("9r_session_token") : null;
  const p = fetch(url, {
    cache: "no-store",
    ...(token ? { headers: { "x-9r-session": token } } : {}),
  })
    .then(async (res) => {
      const data = await res.json().catch(() => ({}));
      return { ok: res.ok, status: res.status, data };
    })
    .then((result) => {
      // Cache successful reads only; errors always refetch.
      if (result.ok) {
        const ts = Date.now();
        setLruEntry(url, { data: result, expires: ts + (ttl ?? ttlFor(url)), fetchedAt: ts });
      }
      return result;
    })
    .finally(() => {
      if (inflight.get(url) === p) inflight.delete(url);
    });
  inflight.set(url, p);
  return p;
}

export function invalidateCache(prefix) {
  for (const key of entries.keys()) {
    if (!prefix || key.includes(prefix)) entries.delete(key);
  }
}

export function clearAllCache() {
  entries.clear();
}
