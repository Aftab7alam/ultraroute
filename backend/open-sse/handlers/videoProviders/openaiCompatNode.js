import { buildCompatibleVideoUrl } from "../../../src/lib/net/compatibleUrl.js";

function extractUrls(payload) {
  const urls = [];
  const pushUrl = (value) => {
    if (typeof value === "string" && value.trim() && !urls.includes(value)) {
      urls.push(value.trim());
    }
  };

  if (Array.isArray(payload?.data)) {
    for (const item of payload.data) {
      pushUrl(item?.url || item?.video_url || item?.videoUrl);
    }
  }
  pushUrl(payload?.url);
  pushUrl(payload?.video_url);
  pushUrl(payload?.videoUrl);
  pushUrl(payload?.output?.url);
  pushUrl(payload?.output?.video_url);
  return urls;
}

export default {
  async generate(credentials, prompt, body = {}) {
    const rawBaseUrl = credentials?.providerSpecificData?.baseUrl || credentials?.baseUrl || "https://api.openai.com/v1";
    const key = credentials?.apiKey || credentials?.accessToken;
    const headers = { "Content-Type": "application/json" };
    if (key) headers["Authorization"] = `Bearer ${key}`;

    const reqBody = {
      model: body.model,
      prompt,
    };
    if (body.size) reqBody.size = body.size;
    if (body.duration) reqBody.duration = body.duration;
    if (body.aspect_ratio) reqBody.aspect_ratio = body.aspect_ratio;
    if (body.resolution) reqBody.resolution = body.resolution;
    if (body.image_url || body.imageReference) reqBody.image_url = body.image_url || body.imageReference;
    if (body.video_url || body.videoReference) reqBody.video_url = body.video_url || body.videoReference;

    const endpoints = [
      buildCompatibleVideoUrl(rawBaseUrl, "/video/generations"),
      buildCompatibleVideoUrl(rawBaseUrl, "/videos/generations"),
    ].filter(Boolean);

    let lastError = null;
    for (let i = 0; i < endpoints.length; i += 1) {
      const res = await fetch(endpoints[i], {
        method: "POST",
        headers,
        body: JSON.stringify(reqBody),
      });

      if (res.status === 404 && i + 1 < endpoints.length) {
        lastError = `HTTP 404 on ${endpoints[i]}`;
        continue;
      }

      const rawText = await res.text().catch(() => "");
      let parsed = null;
      try { parsed = rawText ? JSON.parse(rawText) : null; } catch {}

      if (!res.ok) {
        const msg = parsed?.error?.message || parsed?.error || parsed?.message || rawText || `HTTP ${res.status}`;
        const err = new Error(typeof msg === "string" ? msg : JSON.stringify(msg));
        err.status = res.status;
        throw err;
      }

      const urls = extractUrls(parsed);
      const genId = parsed?.id || parsed?.jobId || parsed?.job_id || parsed?.taskId || parsed?.task_id || "";
      const status = parsed?.status || (urls.length > 0 ? "completed" : "queued");
      if (!genId && urls.length === 0 && !parsed?.status) {
        throw new Error("Provider returned no video URL, task ID, or status");
      }

      return {
        urls,
        genId,
        status,
        raw: parsed,
      };
    }

    throw new Error(lastError || "Video generation endpoint not available");
  },
};
