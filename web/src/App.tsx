import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { lazy, Suspense, useState, type ReactNode } from "react";
import { BrowserRouter, Navigate, Route, Routes, useLocation } from "react-router-dom";
import { Toaster } from "sonner";
import { ApiError } from "./api";
import { AuthProvider, useAuth } from "./auth";
import { LanguageProvider, useT } from "./i18n";
import { Shell } from "./layout/Shell";
import { useDarkTheme } from "./theme";
import { DashboardPage } from "./pages/Dashboard";
import { LoginPage, SetupPage } from "./pages/AuthPages";

const AgentConsentPage = lazy(() =>
  import("./pages/AgentConsentPage").then((m) => ({ default: m.AgentConsentPage })),
);
const AgentsPage = lazy(() =>
  import("./pages/AgentsPage").then((m) => ({ default: m.AgentsPage })),
);
const AccessAdminPage = lazy(() =>
  import("./pages/AccessAdminPage").then((m) => ({ default: m.AccessAdminPage })),
);
const AccessPortalPage = lazy(() =>
  import("./pages/AccessPortalPage").then((m) => ({ default: m.AccessPortalPage })),
);
const AccountPage = lazy(() =>
  import("./pages/AccountPage").then((m) => ({ default: m.AccountPage })),
);
const AlertsPage = lazy(() =>
  import("./pages/AlertsPage").then((m) => ({ default: m.AlertsPage })),
);
const AuditPage = lazy(() => import("./pages/AuditPage").then((m) => ({ default: m.AuditPage })));
const BackupsPage = lazy(() =>
  import("./pages/BackupsPage").then((m) => ({ default: m.BackupsPage })),
);
const CachePoliciesPage = lazy(() =>
  import("./pages/CachePoliciesPage").then((m) => ({ default: m.CachePoliciesPage })),
);
const CloudflarePanel = lazy(() =>
  import("./pages/CloudflarePanel").then((m) => ({ default: m.CloudflarePanel })),
);
const DomainsPage = lazy(() =>
  import("./pages/DomainsPage").then((m) => ({ default: m.DomainsPage })),
);
const StaticPagesPage = lazy(() =>
  import("./pages/StaticPagesPage").then((m) => ({ default: m.StaticPagesPage })),
);
const CertificatesPage = lazy(() =>
  import("./pages/CertificatesPage").then((m) => ({ default: m.CertificatesPage })),
);
const GitHubCallbackPage = lazy(() =>
  import("./pages/GitHubCallbackPage").then((m) => ({ default: m.GitHubCallbackPage })),
);
const GitProvidersPage = lazy(() =>
  import("./pages/GitProvidersPage").then((m) => ({ default: m.GitProvidersPage })),
);
const LoadPage = lazy(() => import("./pages/LoadPage").then((m) => ({ default: m.LoadPage })));
const LogsPage = lazy(() => import("./pages/LogsPage").then((m) => ({ default: m.LogsPage })));
const MonitoringPage = lazy(() =>
  import("./pages/MonitoringPage").then((m) => ({ default: m.MonitoringPage })),
);
const StatisticsPage = lazy(() =>
  import("./pages/StatisticsPage").then((m) => ({ default: m.StatisticsPage })),
);
const ProjectsPage = lazy(() =>
  import("./pages/ProjectsPage").then((m) => ({ default: m.ProjectsPage })),
);
const DatabaseInventoryPage = lazy(() =>
  import("./pages/DatabaseInventoryPage").then((m) => ({ default: m.DatabaseInventoryPage })),
);
const RegistriesPage = lazy(() =>
  import("./pages/RegistriesPage").then((m) => ({ default: m.RegistriesPage })),
);
const DyminiPanelImagePage = lazy(() =>
  import("./pages/DyminiPanelImagePage").then((m) => ({ default: m.DyminiPanelImagePage })),
);
const S3DestinationsPage = lazy(() =>
  import("./pages/S3DestinationsPage").then((m) => ({ default: m.S3DestinationsPage })),
);
const ServersPage = lazy(() =>
  import("./pages/ServersPage").then((m) => ({ default: m.ServersPage })),
);
const BuildersPage = lazy(() =>
  import("./pages/BuildersPage").then((m) => ({ default: m.BuildersPage })),
);
const ComposeDatabasePage = lazy(() =>
  import("./pages/ComposeDatabasePage").then((m) => ({ default: m.ComposeDatabasePage })),
);
const ServicePage = lazy(() =>
  import("./pages/ServicePage").then((m) => ({ default: m.ServicePage })),
);
const SecurityPage = lazy(() =>
  import("./pages/SecurityPage").then((m) => ({ default: m.SecurityPage })),
);
const SecurityRateLimitsPage = lazy(() =>
  import("./pages/SecurityRateLimitsPage").then((m) => ({ default: m.SecurityRateLimitsPage })),
);
const SecuritySslPage = lazy(() =>
  import("./pages/SecuritySslPage").then((m) => ({ default: m.SecuritySslPage })),
);
const SecurityChecksPage = lazy(() =>
  import("./pages/SecurityChecksPage").then((m) => ({ default: m.SecurityChecksPage })),
);
const EdgeProxyPage = lazy(() =>
  import("./pages/EdgeProxyPage").then((m) => ({ default: m.EdgeProxyPage })),
);
const SystemPage = lazy(() =>
  import("./pages/SystemPage").then((m) => ({ default: m.SystemPage })),
);
const SystemHealthPage = lazy(() =>
  import("./pages/SystemHealthPage").then((m) => ({ default: m.SystemHealthPage })),
);
const SystemBackupsPage = lazy(() =>
  import("./pages/SystemBackupsPage").then((m) => ({ default: m.SystemBackupsPage })),
);
const TemplatesPage = lazy(() =>
  import("./pages/TemplatesPage").then((m) => ({ default: m.TemplatesPage })),
);
const PluginsPage = lazy(() =>
  import("./pages/PluginsPage").then((m) => ({ default: m.PluginsPage })),
);
const TokensPage = lazy(() =>
  import("./pages/TokensPage").then((m) => ({ default: m.TokensPage })),
);
const UsersPage = lazy(() => import("./pages/UsersPage").then((m) => ({ default: m.UsersPage })));

/** Redirect legacy flat URLs to their new tiered routes while keeping query strings & hashes. */
function RedirectWithSearch({ to }: { to: string }) {
  const { search, hash } = useLocation();
  return <Navigate to={`${to}${search}${hash}`} replace />;
}

function Guard({ children }: { children: ReactNode }) {
  const { user, loading, needsSetup } = useAuth();
  const t = useT();
  const location = useLocation();
  if (loading) {
    return <p className="p-6 text-sm text-muted">{t("Loading Dymini Panel…")}</p>;
  }
  if (needsSetup) {
    return <Navigate to="/setup" replace />;
  }
  if (!user) {
    // `dymini-panel login` sends people to /tokens?cli_request=…; bring them back there after sign-in.
    const target = location.pathname + location.search;
    const next = target !== "/" ? `?next=${encodeURIComponent(target)}` : "";
    return <Navigate to={`/login${next}`} replace />;
  }
  return children;
}

function AppRoutes() {
  return (
    <Routes>
      <Route path="/setup" element={<SetupPage />} />
      <Route path="/login" element={<LoginPage />} />
      <Route
        path="/access"
        element={
          <Suspense fallback={null}>
            <AccessPortalPage />
          </Suspense>
        }
      />
      <Route
        element={
          <Guard>
            <Shell />
          </Guard>
        }
      >
        {/* Overview */}
        <Route index element={<DashboardPage />} />

        {/* Projects */}
        <Route path="projects" element={<ProjectsPage />} />
        <Route path="projects/databases" element={<DatabaseInventoryPage />} />
        <Route path="projects/templates" element={<TemplatesPage />} />
        <Route path="projects/plugins" element={<PluginsPage />} />
        <Route path="services/:id" element={<ServicePage />} />
        <Route path="services/:id/compose/database" element={<ComposeDatabasePage />} />

        {/* Infrastructure */}
        <Route path="infrastructure" element={<Navigate to="/infrastructure/servers" replace />} />
        <Route path="infrastructure/servers" element={<ServersPage />} />
        <Route path="infrastructure/builders" element={<BuildersPage />} />
        <Route path="infrastructure/git" element={<GitProvidersPage />} />
        <Route path="infrastructure/registries" element={<RegistriesPage />} />
        <Route path="git/github" element={<GitHubCallbackPage />} />

        {/* Observe */}
        <Route path="observe" element={<Navigate to="/observe/monitoring" replace />} />
        <Route path="observe/monitoring" element={<MonitoringPage />} />
        <Route path="observe/statistics" element={<StatisticsPage />} />
        <Route path="observe/load" element={<LoadPage />} />
        <Route path="observe/logs" element={<LogsPage />} />
        <Route path="observe/alerts" element={<AlertsPage />} />

        {/* Storage */}
        <Route path="storage" element={<Navigate to="/storage/s3" replace />} />
        <Route path="storage/s3" element={<S3DestinationsPage />} />
        <Route path="storage/images" element={<DyminiPanelImagePage />} />
        <Route path="storage/backups" element={<BackupsPage />} />

        {/* Network */}
        <Route path="network" element={<Navigate to="/network/domains" replace />} />
        <Route path="network/domains" element={<DomainsPage />} />
        <Route path="network/static-pages" element={<StaticPagesPage />} />
        <Route path="network/certificates" element={<CertificatesPage />} />
        <Route path="network/cache" element={<CachePoliciesPage />} />

        {/* Security */}
        <Route path="security" element={<SecurityPage />} />
        <Route path="security/rate-limits" element={<SecurityRateLimitsPage />} />
        <Route path="security/cloudflare" element={<CloudflarePanel />} />
        <Route path="security/ssl" element={<SecuritySslPage />} />
        <Route path="security/checks" element={<SecurityChecksPage />} />

        {/* Access & IAM */}
        <Route path="access-control" element={<Navigate to="/access-control/users" replace />} />
        <Route path="access-control/users" element={<UsersPage />} />
        <Route path="access-control/portal" element={<AccessAdminPage />} />
        <Route path="access-control/tokens" element={<TokensPage />} />
        <Route path="access-control/agents" element={<AgentsPage />} />
        <Route path="access-control/audit" element={<AuditPage />} />
        <Route path="mcp/consent" element={<AgentConsentPage />} />

        {/* System */}
        <Route path="system" element={<SystemPage />} />
        <Route path="system/backups" element={<SystemBackupsPage />} />
        <Route path="system/health" element={<SystemHealthPage />} />
        <Route path="system/edge-proxy" element={<EdgeProxyPage />} />

        {/* Account */}
        <Route path="account" element={<AccountPage />} />

        {/* Backward-compatible redirects from legacy flat URLs */}
        <Route path="templates" element={<RedirectWithSearch to="/projects/templates" />} />
        <Route path="plugins" element={<RedirectWithSearch to="/projects/plugins" />} />
        <Route path="servers" element={<RedirectWithSearch to="/infrastructure/servers" />} />
        <Route path="builders" element={<RedirectWithSearch to="/infrastructure/builders" />} />
        <Route path="git" element={<RedirectWithSearch to="/infrastructure/git" />} />
        <Route path="registries" element={<RedirectWithSearch to="/infrastructure/registries" />} />
        <Route path="monitoring" element={<RedirectWithSearch to="/observe/monitoring" />} />
        <Route path="statistics" element={<RedirectWithSearch to="/observe/statistics" />} />
        <Route path="load" element={<RedirectWithSearch to="/observe/load" />} />
        <Route path="logs" element={<RedirectWithSearch to="/observe/logs" />} />
        <Route path="alerts" element={<RedirectWithSearch to="/observe/alerts" />} />
        <Route path="s3-destinations" element={<RedirectWithSearch to="/storage/s3" />} />
        <Route path="dymini-panel-image" element={<RedirectWithSearch to="/storage/images" />} />
        <Route path="backups" element={<RedirectWithSearch to="/storage/backups" />} />
        <Route path="domains" element={<RedirectWithSearch to="/network/domains" />} />
        <Route path="certificates" element={<RedirectWithSearch to="/network/certificates" />} />
        <Route path="cache" element={<RedirectWithSearch to="/network/cache" />} />
        <Route path="users" element={<RedirectWithSearch to="/access-control/users" />} />
        <Route path="access-admin" element={<RedirectWithSearch to="/access-control/portal" />} />
        <Route path="tokens" element={<RedirectWithSearch to="/access-control/tokens" />} />
        <Route path="agents" element={<RedirectWithSearch to="/access-control/agents" />} />
        <Route path="audit" element={<RedirectWithSearch to="/access-control/audit" />} />
      </Route>
      <Route path="*" element={<Navigate to="/" replace />} />
    </Routes>
  );
}

function ThemedToaster() {
  const t = useT();
  const dark = useDarkTheme();
  return <Toaster theme={dark ? "dark" : "light"} containerAriaLabel={t("Notifications")} />;
}

/** Retry what may pass a moment later (no answer, busy, server errors), not what never will. */
function retry(failures: number, error: unknown): boolean {
  if (error instanceof ApiError && error.status >= 400 && error.status < 500) {
    return error.status === 408 || error.status === 429 ? failures < 3 : false;
  }
  return failures < 3;
}

export function App() {
  const [client] = useState(
    () =>
      new QueryClient({
        defaultOptions: {
          queries: {
            retry,
            // Back off up to 15 s, so an overloaded panel is not hammered by every open tab.
            retryDelay: (attempt) => Math.min(1000 * 2 ** attempt, 15_000),
          },
        },
      }),
  );
  return (
    <QueryClientProvider client={client}>
      <LanguageProvider>
        <AuthProvider>
          <BrowserRouter>
            <AppRoutes />
          </BrowserRouter>
          <ThemedToaster />
        </AuthProvider>
      </LanguageProvider>
    </QueryClientProvider>
  );
}
