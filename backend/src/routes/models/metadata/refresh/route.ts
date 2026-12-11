import { catalogEnrichmentEnabled, enrichModelsWithCatalog, getCatalogStatus } from "../../../../lib/models/modelCatalog.js";

/**
 * POST /api/models/metadata/refresh
 *
 * Operator-triggered, bounded catalog refresh. When MODEL_CATALOG_ENRICH=off
 * this makes no outbound call and reports `enabled: false`.
 */
export async function POST_handler(req, res) {
  try {
    if (!catalogEnrichmentEnabled()) {
      return res.json({
        enabled: false,
        enriched: 0,
        fromProvider: 0,
        fromCatalog: 0,
        unknown: 0,
        sources: [],
        message: "Catalog enrichment is disabled (MODEL_CATALOG_ENRICH=off)",
      });
    }
    const result = await enrichModelsWithCatalog({ force: req.body?.force !== false });
    return res.json({ ...result, catalog: await getCatalogStatus() });
  } catch (error) {
    console.error("[API] Catalog refresh failed:", error);
    return res.status(500).json({ error: "Catalog refresh failed" });
  }
}
