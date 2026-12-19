import { buildCompatibleImagesUrl } from "../../../src/lib/net/compatibleUrl.js";
import createOpenAIAdapter from "./openai.js";

const baseAdapter = createOpenAIAdapter("openai");

export default {
  ...baseAdapter,
  buildUrl: (_model, creds) => {
    const rawBaseUrl = creds?.providerSpecificData?.baseUrl || creds?.baseUrl || "https://api.openai.com/v1";
    return buildCompatibleImagesUrl(rawBaseUrl) || "https://api.openai.com/v1/images/generations";
  },
  buildBody: (model, body) => {
    const { prompt, n = 1, size, quality, style, response_format, output_format, background } = body;
    const req = { model, prompt, n };
    if (size) req.size = size;
    if (quality) req.quality = quality;
    if (style) req.style = style;
    if (response_format) req.response_format = response_format;
    if (output_format) req.output_format = output_format;
    if (background) req.background = background;
    return req;
  },
};
