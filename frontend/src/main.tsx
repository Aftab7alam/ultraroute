import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import App from "./App";
import "./globals.css";

// Attach the dashboard session token header on same-origin API calls so auth
// continues to work in cross-origin preview iframes even if third-party cookies are blocked.
if (typeof window !== "undefined" && typeof window.fetch === "function") {
  const originalFetch = window.fetch.bind(window);
  const wrappedFetch: typeof window.fetch = (input, init) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const isSameOriginApi =
      url.startsWith("/api") ||
      url.startsWith("/v1") ||
      url.startsWith("/v1beta") ||
      url.startsWith(`${window.location.origin}/api`) ||
      url.startsWith(`${window.location.origin}/v1`) ||
      url.startsWith(`${window.location.origin}/v1beta`);

    if (isSameOriginApi) {
      const token = localStorage.getItem("9r_session_token");
      if (token) {
        const headers = new Headers(
          init?.headers || (input instanceof Request ? input.headers : undefined)
        );
        if (!headers.has("x-9r-session")) {
          headers.set("x-9r-session", token);
        }
        return originalFetch(input, { ...init, headers });
      }
    }
    return originalFetch(input, init);
  };

  try {
    Object.defineProperty(window, "fetch", {
      value: wrappedFetch,
      configurable: true,
      writable: true,
    });
  } catch {
    // Ignore if the host environment locks window.fetch as non-configurable
  }
}

const root = document.getElementById("root");
if (!root) throw new Error("Root element not found");

createRoot(root).render(
  <StrictMode>
    <App />
  </StrictMode>
);
