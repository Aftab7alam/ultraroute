
import { getSettings } from "../../../lib/localDb.js";
import { isOidcConfigured } from "../../../lib/auth/oidc.js";
import { extractDashboardToken, getDashboardAuthSession } from "../../../lib/auth/dashboardSession.js";

export async function GET(req, res) {
  try {
    const settings = await getSettings();
    const session = await getDashboardAuthSession(extractDashboardToken(req));
    const requireLogin = settings.requireLogin !== false;
    const authMode = settings.authMode || "password";
    const oidcName = String(session?.oidcName || "").trim();
    const oidcEmail = String(session?.oidcEmail || "").trim();
    const displayName = oidcName || oidcEmail || (session?.oidc ? "OIDC user" : "Password user");
    const loginMethod = session?.oidc ? "OIDC" : "Password";
    const initialPasswordConfigured = !!process.env.INITIAL_PASSWORD;

    return res.json({
      requireLogin,
      authMode,
      oidcConfigured: isOidcConfigured(settings),
      oidcLoginLabel: (settings.oidcLoginLabel || "Sign in with OIDC").trim() || "Sign in with OIDC",
      hasPassword: !!settings.password,
      initialPasswordConfigured,
      passwordConfigured: !!settings.password || initialPasswordConfigured,
      displayName,
      loginMethod,
      oidcName: oidcName || null,
      oidcEmail: oidcEmail || null,
      oidcLogin: !!session?.oidc,
      isLoggedIn: !!session,
    });
  } catch {
    // DB unavailable — degraded response, but env-derived state must stay
    // truthful: INITIAL_PASSWORD comes from process.env, not the database, so
    // a DB hiccup must never make the login page claim password login is not
    // configured. (Regression: this catch used to hardcode all-false.)
    const initialPasswordConfigured = !!process.env.INITIAL_PASSWORD;
    return res.json({
      requireLogin: true,
      authMode: "password",
      oidcConfigured: false,
      oidcLoginLabel: "Sign in with OIDC",
      hasPassword: false,
      initialPasswordConfigured,
      passwordConfigured: initialPasswordConfigured,
      displayName: "Password user",
      loginMethod: "Password",
      oidcName: null,
      oidcEmail: null,
      oidcLogin: false,
      isLoggedIn: false,
    });
  }
}
