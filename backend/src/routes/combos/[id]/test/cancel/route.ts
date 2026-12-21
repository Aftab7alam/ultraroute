import { cancelComboTest } from "../../../../../lib/models/comboTest.js";

// POST /api/combos/:id/test/cancel - Cancel an in-progress combo test
export async function POST_handler(req, res, { params }) {
  try {
    const { id } = await params;
    const cancelled = cancelComboTest(id);
    return res.json({ cancelled });
  } catch (error) {
    console.log("Error cancelling combo test:", error);
    return res.status(500).json({ error: "Failed to cancel combo test" });
  }
}
