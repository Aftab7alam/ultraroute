import { removeComboTargets } from "../../../../lib/models/comboTest.js";

// POST /api/combos/:id/remove-targets - Safely remove selected indices from one combo
export async function POST_handler(req, res, { params }) {
  try {
    const { id } = await params;
    const { expectedUpdatedAt, targetIndices } = req.body || {};
    const result = await removeComboTargets(id, { expectedUpdatedAt, targetIndices });
    return res.json(result);
  } catch (error) {
    const status = [400, 404, 409].includes(error?.statusCode) ? error.statusCode : 500;
    return res.status(status).json({ error: status !== 500 ? error.message : "Failed to remove targets from combo" });
  }
}
