/**
 * Shared external URL validation helper for user-configurable provider endpoints
 * (e.g., self-hosted GitLab Duo base URLs).
 */

function isPrivateOrLoopbackHost(hostname) {
  const host = String(hostname || "").toLowerCase().replace(/^\[|\]$/g, "");
  if (!host) return true;
  if (host === "localhost" || host.endsWith(".localhost") || host.endsWith(".local")) return true;
  if (host === "::1" || host === "0.0.0.0" || host === "::") return true;

  // IPv4 literal check
  const ipv4Match = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(host);
  if (ipv4Match) {
    const octets = ipv4Match.slice(1).map(Number);
    if (octets.some((n) => n < 0 || n > 255)) return true;
    const [a, b] = octets;
    if (a === 10) return true;
    if (a === 127) return true;
    if (a === 169 && b === 254) return true;
    if (a === 172 && b >= 16 && b <= 31) return true;
    if (a === 192 && b === 168) return true;
    if (a === 0) return true;
  }

  // IPv6 private / link-local ranges
  if (host.startsWith("fe80:") || host.startsWith("fc") || host.startsWith("fd")) return true;
  if (host.startsWith("::ffff:")) {
    const mapped = host.slice("::ffff:".length);
    const hexPair = /^([0-9a-f]{1,4}):([0-9a-f]{1,4})$/.exec(mapped);
    if (hexPair) {
      const hi = parseInt(hexPair[1], 16);
      const lo = parseInt(hexPair[2], 16);
      const dotted = `${(hi >> 8) & 0xff}.${hi & 0xff}.${(lo >> 8) & 0xff}.${lo & 0xff}`;
      return isPrivateOrLoopbackHost(dotted);
    }
    return isPrivateOrLoopbackHost(mapped);
  }

  return false;
}

/**
 * Validate and normalize a user-supplied external base URL.
 * Rejects non-http(s) schemes and loopback/private/link-local addresses.
 * @param {string} rawUrl
 * @param {string} fallbackUrl
 * @returns {{ ok: true, baseUrl: string } | { ok: false, error: string }}
 */
export function validateExternalBaseUrl(rawUrl, fallbackUrl = "") {
  const candidate = String(rawUrl || fallbackUrl || "").trim().replace(/\/+$/, "");
  if (!candidate) {
    return { ok: false, error: "Base URL is required" };
  }
  let parsed;
  try {
    parsed = new URL(candidate);
  } catch {
    return { ok: false, error: "Invalid base URL" };
  }
  if (parsed.protocol !== "https:" && parsed.protocol !== "http:") {
    return { ok: false, error: "Base URL must use https:// or http://" };
  }
  if (parsed.username || parsed.password) {
    return { ok: false, error: "Base URL must not include embedded credentials" };
  }
  if (isPrivateOrLoopbackHost(parsed.hostname)) {
    return { ok: false, error: "Base URL host is not allowed" };
  }
  return { ok: true, baseUrl: `${parsed.origin}${parsed.pathname}`.replace(/\/+$/, "") };
}
