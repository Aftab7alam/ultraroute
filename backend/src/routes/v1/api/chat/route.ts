import { handleChat } from "../../../../sse/handlers/chat.js";
import { initTranslators } from "../../../../../open-sse/translator/index.js";
import { transformToOllama } from "../../../../../open-sse/utils/ollamaTransform.js";

let initialized = false;

async function ensureInitialized() {
  if (!initialized) {
    await initTranslators();
    initialized = true;
  }
}

export async function OPTIONS() {
  return new Response(null, {
    headers: {
      "Access-Control-Allow-Origin": "*",
      "Access-Control-Allow-Methods": "GET, POST, OPTIONS",
      "Access-Control-Allow-Headers": "*"
    }
  });
}

export async function POST_handler(req, res) {
  await ensureInitialized();

  const body = req.body && typeof req.body === "object" ? req.body : {};
  const modelName = body.model || "llama3.2";

  const fullUrl = `${req.protocol}://${req.get("host")}${req.originalUrl}`;
  const webReq = new Request(fullUrl, {
    method: req.method,
    headers: new Headers(req.headers),
    body: JSON.stringify(body)
  });

  const response = await handleChat(webReq);
  return transformToOllama(response, modelName);
}

