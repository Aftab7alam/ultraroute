import { getCombos } from "../../../lib/localDb.js";
import { getModelTestResults } from "../../../lib/models/modelTestRepo.js";
import { getComboTargetHealth } from "../../../../open-sse/services/combo.js";

export async function GET_handler(req, res) {
  try {
    const [combos, testResults] = await Promise.all([
      getCombos(),
      getModelTestResults(),
    ]);
    return res.json(getComboTargetHealth(combos, testResults));
  } catch (error) {
    return res.status(500).json({ error: "Failed to fetch combo target health" });
  }
}
