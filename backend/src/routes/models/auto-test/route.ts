import {
  getAutoTestStatus,
  updateAutoTestSettings,
  runAutoTest,
  cancelAutoTestRun,
} from "../../../lib/models/autoTest.js";
import { getActiveTestJob, getLastTestReportRecord } from "../../../lib/models/testBatch.js";

export const dynamic = "force-dynamic";
export const revalidate = 0;

const NO_STORE = { "Cache-Control": "no-store" };

// GET /api/models/auto-test - settings, next/last run and the live auto job.
export async function GET_handler(req, res) {
  try {
    res.set(NO_STORE);
    const status = await getAutoTestStatus();
    const [lastModelTestReport, progress] = await Promise.all([
      getLastTestReportRecord().catch(() => null),
      getActiveTestJob().catch(() => null),
    ]);
    return res.json({
      ...status,
      lastModelTestReport: lastModelTestReport ?? null,
      progress: progress ?? null,
    });
  } catch (error) {
    console.error("[auto-test] status failed:", error);
    return res.status(500).json({ error: "Could not read auto-test settings" });
  }
}

// PATCH /api/models/auto-test - save any subset of the sheet's fields.
export async function PATCH_handler(req, res) {
  try {
    res.set(NO_STORE);
    await updateAutoTestSettings(req.body || {});
    return res.json(await getAutoTestStatus());
  } catch (error) {
    console.error("[auto-test] save failed:", error);
    return res.status(500).json({ error: "Could not save auto-test settings" });
  }
}

// POST /api/models/auto-test - { action: "run" | "cancel" }
export async function POST_handler(req, res) {
  try {
    res.set(NO_STORE);
    const action = String(req.body?.action || "run");
    if (action === "cancel") {
      const cancelled = await cancelAutoTestRun();
      return res.json({ cancelled, ...(await getAutoTestStatus()) });
    }
    if (action !== "run") {
      return res.status(400).json({ error: "Unknown action" });
    }
    const result = await runAutoTest({ trigger: "manual" });
    if (!result.started) {
      // 409 is also what createTestJob reports for a concurrent batch; the UI
      // shows the reason either way.
      return res.status(409).json({ ...result, ...(await getAutoTestStatus()) });
    }
    return res.status(202).json({ ...result, ...(await getAutoTestStatus()) });
  } catch (error) {
    console.error("[auto-test] action failed:", error);
    return res.status(500).json({ error: "Could not run auto test" });
  }
}
