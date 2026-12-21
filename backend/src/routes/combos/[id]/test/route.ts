import {
  getComboTestResult,
  isComboTestRunning,
  runComboTest,
} from "../../../../lib/models/comboTest.js";

// GET /api/combos/:id/test - Load latest saved test result for a combo
export async function GET_handler(req, res, { params }) {
  try {
    const { id } = await params;
    const result = await getComboTestResult(id);
    return res.json({
      running: isComboTestRunning(id),
      result,
    });
  } catch (error) {
    console.log("Error loading combo test result:", error);
    return res.status(500).json({ error: "Failed to load combo test result" });
  }
}

// POST /api/combos/:id/test - Directly probe every target in a combo
export async function POST_handler(req, res, { params }) {
  try {
    const { id } = await params;
    const { confirmPaidProbes, concurrency, timeoutMs, connectionId } = req.body || {};
    const result = await runComboTest(id, {
      confirmPaidProbes: confirmPaidProbes === true,
      concurrency,
      timeoutMs,
      connectionId,
    });
    if (result?.requiresPaidConfirmation) {
      return res.status(400).json(result);
    }
    return res.json(result);
  } catch (error) {
    const status = [400, 404, 409].includes(error?.statusCode) ? error.statusCode : 500;
    return res.status(status).json({ error: status !== 500 ? error.message : "Failed to test combo" });
  }
}
