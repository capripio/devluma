import { Navigate, type RouteObject } from "react-router";
import { CertificatesPage } from "../features/certificates/CertificatesPage";
import { DatabasesPage } from "../features/databases/DatabasesPage";
import { HostsPage } from "../features/hosts/HostsPage";
import { CapturePage } from "../features/capture/CapturePage";
import { LogsPage } from "../features/logs/LogsPage";
import { McpPage } from "../features/mcp/McpPage";
import { OverviewPage } from "../features/overview/OverviewPage";
import { PlannedPage } from "../features/planned/PlannedPage";
import { PLANNED_PAGES } from "../features/planned/plannedPages";
import { NewProjectPage } from "../features/projects/NewProjectPage";
import { ProjectsPage } from "../features/projects/ProjectsPage";
import { PackageDetailPage } from "../features/runtimes/PackageDetailPage";
import { PhpInstallationPage } from "../features/runtimes/PhpInstallationPage";
import { RuntimesPage } from "../features/runtimes/RuntimesPage";
import { SchedulerPage } from "../features/scheduler/SchedulerPage";
import { ServicesPage } from "../features/services/ServicesPage";
import { SettingsPage } from "../features/settings/SettingsPage";
import { SitesPage } from "../features/sites/SitesPage";
import { AppShell, type RouteHandle } from "./AppShell";

const pane: RouteHandle = { layout: "pane" };

export const routes: RouteObject[] = [
  {
    path: "/",
    element: <AppShell />,
    children: [
      { index: true, element: <OverviewPage />, handle: pane },
      ...Object.entries(PLANNED_PAGES).map(([path, props]) => ({
        path: path.slice(1),
        element: <PlannedPage {...props} />,
      })),
      { path: "projects", element: <ProjectsPage />, handle: pane },
      { path: "projects/new", element: <NewProjectPage />, handle: pane },
      { path: "projects/:projectId", element: <ProjectsPage />, handle: pane },
      { path: "services", element: <ServicesPage />, handle: pane },
      { path: "services/:serviceId", element: <ServicesPage />, handle: pane },
      { path: "scheduler", element: <SchedulerPage mode="list" />, handle: pane },
      { path: "scheduler/new", element: <SchedulerPage mode="new" />, handle: pane },
      { path: "scheduler/:jobId", element: <SchedulerPage mode="detail" />, handle: pane },
      { path: "scheduler/:jobId/edit", element: <SchedulerPage mode="edit" />, handle: pane },
      { path: "runtimes", element: <RuntimesPage /> },
      { path: "runtimes/:packageId", element: <PackageDetailPage /> },
      { path: "runtimes/php/installations/:installationId", element: <PhpInstallationPage /> },
      { path: "sites", element: <SitesPage /> },
      { path: "hosts", element: <HostsPage /> },
      { path: "ssl", element: <CertificatesPage /> },
      { path: "databases", element: <DatabasesPage /> },
      { path: "dumps", element: <CapturePage /> },
      { path: "mcp", element: <McpPage /> },
      { path: "logs", element: <LogsPage /> },
      { path: "settings", element: <SettingsPage />, handle: pane },
      { path: "settings/:section", element: <SettingsPage />, handle: pane },
      { path: "*", element: <Navigate to="/" replace /> },
    ],
  },
];
