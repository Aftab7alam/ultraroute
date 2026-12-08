import { getActiveTestJob, getLastTestReportRecord, jobSnapshot } from "../../../../lib/models/testBatch.js";

export const dynamic = "force-dynamic";

// GET /api/models/test-batch/active - Resume the current background job and report.
export async function GET_handler(req, res) {
  try {
    const [job, lastModelTestReport] = await Promise.all([
      getActiveTestJob(),
      getLastTestReportRecord(),
    ]);
    return res.json({
      activeJob: job ? jobSnapshot(job) : null,
      lastModelTestReport,
    });
  } catch (error) {
    console.error("[test-batch] active status failed:", error?.message || error);
    return res.status(500).json({ error: "Failed to load batch test status" });
  }
}
