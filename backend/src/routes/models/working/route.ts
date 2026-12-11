import { getWorkingModels } from "../../../lib/models/eligibility.js";

export const dynamic = "force-dynamic";

// GET /api/models/working[?providerAlias=xxx][&kind=image]
// Centralized eligible-working-models list shared by the Models Working
// filter, the Playground working list/count, and Combos eligibility.
// working = latest test passed AND NOT hidden AND NOT blocked.
// Without ?kind the list is chat models (historical behaviour); with ?kind it
// requires the `model::kind` test result for that kind.
export async function GET_handler(req, res) {
  try {
    const { searchParams } = new URL("http://localhost" + req.originalUrl);
    const providerAlias = searchParams.get("providerAlias") || null;
    const kind = (searchParams.get("kind") || "").slice(0, 32) || null;
    const models = await getWorkingModels({ providerAlias, kind });
    return res.json({ models });
  } catch (error) {
    console.log("Error fetching working models:", error);
    return res.status(500).json({ error: "Failed to fetch working models" });
  }
}
