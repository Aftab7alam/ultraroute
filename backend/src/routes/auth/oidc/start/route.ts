
import {
  buildOidcAuthorizationUrl,
  createOidcNonce,
  createOidcState,
  createPkcePair,
  fetchOidcDiscovery,
  getOidcRuntimeConfig,
  getPublicOrigin,
} from "../../../../lib/auth/oidc.js";
import { shouldUseSecureCookie } from "../../../../lib/auth/dashboardSession.js";

export async function GET_handler(req, res) {
  try {
    const config = await getOidcRuntimeConfig();
    if (!config) {
      return res.redirect(new URL("/login?error=oidc_not_configured", getPublicOrigin(req)).toString());
    }

    const discovery = await fetchOidcDiscovery(config.issuerUrl);
    const state = createOidcState();
    const nonce = createOidcNonce();
    const { verifier, challenge } = createPkcePair();
    const redirectUri = `${getPublicOrigin(req)}/api/auth/oidc/callback`;
    const authUrl = buildOidcAuthorizationUrl({
      authorizationEndpoint: discovery.authorization_endpoint,
      clientId: config.clientId,
      redirectUri,
      scopes: config.scopes,
      state,
      nonce,
      codeChallenge: challenge,
    });

    const baseOptions = {
      httpOnly: true,
      secure: shouldUseSecureCookie(req),
      sameSite: "lax",
      path: "/",
      maxAge: 10 * 60,
    };
    res.cookie("oidc_state", state, baseOptions);
    res.cookie("oidc_nonce", nonce, baseOptions);
    res.cookie("oidc_code_verifier", verifier, baseOptions);

    return res.redirect(authUrl);
  } catch (error) {
    return res.redirect(new URL(`/login?error=${encodeURIComponent(error.message || "oidc_start_failed")}`, getPublicOrigin(req)).toString());
  }
}
