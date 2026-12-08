import { jobSnapshot, pauseTestJob } from "../../../../../lib/models/testBatch.js";

export async function POST_handler(req, res, { params }) {
  try {
    const { jobId } = await params;
    const job = pauseTestJob(jobId);
    if (!job) return res.status(404).json({ error: "Test job not found or finished" });
    return res.json(jobSnapshot(job));
  } catch (error) {
    return res.status(500).json({ error: "Failed to pause test job" });
  }
}
