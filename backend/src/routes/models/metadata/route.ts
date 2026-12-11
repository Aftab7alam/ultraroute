import { bulkGetMetadata, getMetadataSources } from "../../../lib/models/modelMetadata.js";

const MAX_IDS = 200;

function parseIds(raw) {
  const value = Array.isArray(raw) ? raw.join(",") : String(raw || "");
  return [...new Set(value.split(",").map((id) => id.trim()).filter(Boolean))].slice(0, MAX_IDS);
}

/**
 * GET /api/models/metadata?ids=alias/model,alias/model
 *
 * Every field is `{ value, source, fetchedAt }`. A missing field is null and
 * must be rendered as "unknown" — never replaced with a default.
 */
export async function GET(req, res) {
  try {
    const ids = parseIds(req.query.ids ?? req.query.id);
    if (ids.length === 0) return res.json({ metadata: {}, sources: {} });
    const records = await bulkGetMetadata(ids);
    const sources = {};
    for (const id of ids) sources[id] = getMetadataSources(records[id]);
    return res.json({ metadata: records, sources });
  } catch (error) {
    console.error("[API] Failed to read model metadata:", error);
    return res.status(500).json({ error: "Failed to read model metadata" });
  }
}
