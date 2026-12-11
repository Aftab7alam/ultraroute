import { CAPABILITY_NAMES } from "../../../lib/models/capabilityProbes.js";
import { bulkGetMetadata } from "../../../lib/models/modelMetadata.js";

const MAX_IDS = 200;

function parseIds(raw) {
  const value = Array.isArray(raw) ? raw.join(",") : String(raw || "");
  return [...new Set(value.split(",").map((id) => id.trim()).filter(Boolean))].slice(0, MAX_IDS);
}

/**
 * GET /api/models/capabilities?ids=alias/model
 *
 * Unprobed capabilities are returned as null — the UI renders them as
 * "not verified", never as supported or unsupported.
 */
export async function GET(req, res) {
  try {
    const ids = parseIds(req.query.ids ?? req.query.id);
    if (ids.length === 0) return res.json({ capabilities: {} });
    const records = await bulkGetMetadata(ids);
    const capabilities = {};
    for (const id of ids) {
      const source = records[id]?.capabilities || {};
      const view = {};
      for (const name of CAPABILITY_NAMES) {
        const entry = source[name];
        view[name] = entry && typeof entry.supported === "boolean"
          ? {
            supported: entry.supported,
            source: entry.source || null,
            fetchedAt: entry.fetchedAt || null,
            note: entry.note || null,
          }
          : null;
      }
      capabilities[id] = view;
    }
    return res.json({ capabilities });
  } catch (error) {
    console.error("[API] Failed to read capabilities:", error);
    return res.status(500).json({ error: "Failed to read capabilities" });
  }
}
