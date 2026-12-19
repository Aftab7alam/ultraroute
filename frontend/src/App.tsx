import { BrowserRouter, Routes, Route, Navigate } from "react-router-dom";
import { Suspense, lazy, useEffect, useState } from "react";
import { DashboardLayout } from "@/shared/components/layouts";

// Lazy-loaded pages (code splitting — loads each page only when needed)
const Landing         = lazy(() => import("./pages/landing/page"));
const Login           = lazy(() => import("./pages/login/page"));
const Callback        = lazy(() => import("./pages/callback/page"));
const Dashboard       = lazy(() => import("./pages/page"));
const Providers       = lazy(() => import("./pages/providers/page"));
const Playground      = lazy(() => import("./pages/playground/page"));
const ModelTester     = lazy(() => import("./pages/model-tester/page"));
const Models          = lazy(() => import("./pages/models/page"));
const ProviderDetail  = lazy(() => import("./pages/providers/[id]/page"));
const ProviderHealth  = lazy(() => import("./pages/providers/health/page"));
const ProvidersNew    = lazy(() => import("./pages/providers/new/page"));
const Usage           = lazy(() => import("./pages/usage/page"));
const Quota           = lazy(() => import("./pages/quota/page"));
const ProxyPools      = lazy(() => import("./pages/proxy-pools/page"));
const Combos          = lazy(() => import("./pages/combos/page"));
const Endpoint        = lazy(() => import("./pages/endpoint/page"));
const Translator      = lazy(() => import("./pages/translator/page"));
const CliTools        = lazy(() => import("./pages/cli-tools/page"));
const CliToolDetail   = lazy(() => import("./pages/cli-tools/[toolId]/page"));
const Automation      = lazy(() => import("./pages/automation/page"));
const BasicChat       = lazy(() => import("./pages/basic-chat/page"));
const Mitm            = lazy(() => import("./pages/mitm/page"));
const Profile         = lazy(() => import("./pages/profile/page"));
const Docs            = lazy(() => import("./pages/docs/page"));
const Skills          = lazy(() => import("./pages/skills/page"));
const ConsoleLog      = lazy(() => import("./pages/console-log/page"));
const MediaProviders  = lazy(() => import("./pages/media-providers/web/page"));
const MediaProviderKind  = lazy(() => import("./pages/media-providers/[kind]/page"));
const MediaProviderKindId = lazy(() => import("./pages/media-providers/[kind]/[id]/page"));
const MediaProviderComboDetail = lazy(() => import("./pages/media-providers/combo/[id]/page"));
const WeavyPool          = lazy(() => import("./pages/providers/weavy/pool/page"));
const AmmailTutorial     = lazy(() => import("./pages/automation/ammail-tutorial/page"));

// Auth guard — confirm dashboard session with backend
function RequireAuth({ children }: { children: React.ReactNode }) {
  const hasLocalFlag =
    document.cookie.includes("9r_session") ||
    localStorage.getItem("9r_authed") === "1";
  const [status, setStatus] = useState<"checking" | "authed" | "unauthed">(
    hasLocalFlag ? "checking" : "unauthed"
  );

  useEffect(() => {
    if (!hasLocalFlag) return;
    let cancelled = false;
    const token = localStorage.getItem("9r_session_token");
    fetch("/api/auth/status", {
      cache: "no-store",
      ...(token ? { headers: { "x-9r-session": token } } : {}),
    })
      .then((res) => (res.ok ? res.json() : null))
      .then((data) => {
        if (cancelled) return;
        if (data && (data.requireLogin === false || data.isLoggedIn)) {
          setStatus("authed");
        } else {
          localStorage.removeItem("9r_authed");
          localStorage.removeItem("9r_session_token");
          setStatus("unauthed");
        }
      })
      .catch(() => {
        if (!cancelled) setStatus("authed");
      });
    return () => {
      cancelled = true;
    };
  }, [hasLocalFlag]);

  if (status === "unauthed") return <Navigate to="/login" replace />;
  if (status === "checking") return <LoadingFallback />;
  return <>{children}</>;
}

function LoadingFallback() {
  // Only used for the public routes (login/landing) and the very first paint.
  // Styled with the app's own tokens so there is no unstyled white flash.
  return (
    <div
      className="flex min-h-screen w-full items-center justify-center bg-bg text-text-muted"
      role="status"
      aria-live="polite"
      aria-busy="true"
    >
      <span className="material-symbols-outlined animate-spin">progress_activity</span>
    </div>
  );
}

export default function App() {
  return (
    <BrowserRouter>
      <Suspense fallback={<LoadingFallback />}>
        <Routes>
          {/* Public */}
          <Route path="/"       element={<Navigate to="/login" replace />} />
          <Route path="/login"  element={<Login />} />
          <Route path="/callback" element={<Callback />} />

          {/* Protected dashboard */}
          <Route path="/dashboard" element={<RequireAuth><DashboardLayout /></RequireAuth>}>
            <Route index element={<Dashboard />} />
            <Route path="providers"       element={<Providers />} />
            <Route path="playground"      element={<Playground />} />
            <Route path="model-tester"    element={<ModelTester />} />
            <Route path="models"          element={<Models />} />
            <Route path="providers/new"   element={<ProvidersNew />} />
            <Route path="providers/health" element={<ProviderHealth />} />
            <Route path="providers/weavy/pool" element={<WeavyPool />} />
            <Route path="providers/:id"   element={<ProviderDetail />} />
            <Route path="usage"           element={<Usage />} />
            <Route path="quota"           element={<Quota />} />
            {/* Pricing settings page omitted in v2 currently */}
            <Route path="proxy-pools"     element={<ProxyPools />} />
            <Route path="combos"          element={<Combos />} />
            <Route path="endpoint"        element={<Endpoint />} />
            <Route path="translator"      element={<Translator />} />
            <Route path="cli-tools"       element={<CliTools />} />
            <Route path="cli-tools/:toolId" element={<CliToolDetail />} />
            <Route path="automation"      element={<Automation />} />
            <Route path="automation/ammail-tutorial" element={<AmmailTutorial />} />
            <Route path="basic-chat"      element={<BasicChat />} />
            <Route path="mitm"            element={<Mitm />} />
            <Route path="profile"         element={<Profile />} />
            <Route path="docs"            element={<Docs />} />
            <Route path="skills"          element={<Skills />} />
            <Route path="console-log"     element={<ConsoleLog />} />
            <Route path="media-providers/web" element={<MediaProviders />} />
            <Route path="media-providers/:kind" element={<MediaProviderKind />} />
            <Route path="media-providers/:kind/:id" element={<MediaProviderKindId />} />
            <Route path="media-providers/combo/:id" element={<MediaProviderComboDetail />} />
          </Route>

          {/* Fallback */}
          <Route path="*" element={<Navigate to="/" replace />} />
        </Routes>
      </Suspense>
    </BrowserRouter>
  );
}
