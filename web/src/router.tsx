import {
  createRootRoute,
  createRoute,
  createRouter,
  lazyRouteComponent,
  Outlet,
  redirect,
  retainSearchParams,
  type ErrorComponentProps,
} from "@tanstack/react-router";
import { messageOf } from "./api/errors";
import { Alert, Loading } from "./components/patterns";
import { Toaster } from "./components/ui/sonner";
import { ConnectionGate } from "./connection-gate";
import { librarySearch } from "./library/model";
import { usePreferences } from "./preferences";
import { registrySearch } from "./registry/model";
import { SessionGate, SignInPage } from "./session";
import { Frame, TenantArea, WorkspaceArea } from "./shell/frame";
import { NotFoundPage } from "./shell/notice-page";
import { HomePage } from "./shell/places";
import { taskSearch } from "./tasks/model";
import { InvitationPage } from "./tenants/invitation-page";

const Root = () => {
  const { theme } = usePreferences();
  return (
    <div className="flex h-dvh min-h-0 flex-col bg-background text-foreground">
      <Outlet />
      <Toaster theme={theme} />
    </div>
  );
};
const Arriving = () => {
  return (
    <ConnectionGate>
      <SessionGate>
        <Outlet />
      </SessionGate>
    </ConnectionGate>
  );
};
const SignedIn = () => {
  return (
    <ConnectionGate>
      <SessionGate>
        <Frame />
      </SessionGate>
    </ConnectionGate>
  );
};
/** One screen's crash leaves the frame around it working. */
const ScreenError = ({ error, reset }: ErrorComponentProps) => {
  return (
    <div className="p-4 md:p-6">
      <Alert retry={reset}>{messageOf(error)}</Alert>
    </div>
  );
};
const ScreenPending = () => {
  return (
    <div className="px-4 py-3 md:px-6">
      <Loading />
    </div>
  );
};

type Search = Record<string, unknown>;
/** The value of a search parameter that is a text, and nothing else. */
const text = (value: unknown) =>
  typeof value === "string" && value !== "" ? value : undefined;
/** The Workspace that a screen of the whole Tenant shows more of. */
const workspaceSearch = (search: Search): { workspace?: string } => {
  const workspace = text(search.workspace);
  return workspace ? { workspace } : {};
};

const rootRoute = createRootRoute({ component: Root });
const signInRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/sign-in",
  component: SignInPage,
});

/** On the way in: a place to open is still to be found or to be joined. */
const arrivingRoute = createRoute({
  getParentRoute: () => rootRoute,
  id: "arriving",
  component: Arriving,
});
const homeRoute = createRoute({
  getParentRoute: () => arrivingRoute,
  path: "/",
  component: HomePage,
});
const invitationRoute = createRoute({
  getParentRoute: () => arrivingRoute,
  path: "/invitations/$token",
  component: InvitationPage,
});

/** Every screen inside the frame, which keeps what is open beside them. */
const signedInRoute = createRoute({
  getParentRoute: () => rootRoute,
  id: "signed-in",
  component: SignedIn,
});
const inboxRoute = createRoute({
  getParentRoute: () => signedInRoute,
  path: "/inbox",
  component: lazyRouteComponent(
    () => import("./inbox/inbox-page"),
    "InboxPage",
  ),
});

const tenantRoute = createRoute({
  getParentRoute: () => signedInRoute,
  path: "/t/$tenant",
  component: TenantArea,
});
const tenantIndexRoute = createRoute({
  getParentRoute: () => tenantRoute,
  path: "/",
  beforeLoad: ({ params }) => {
    throw redirect({ to: "/t/$tenant/registry", params, replace: true });
  },
});
const registryRoute = createRoute({
  getParentRoute: () => tenantRoute,
  path: "/registry",
  validateSearch: registrySearch,
  // Moving within the Registry leaves the Tenant Configurator open.
  search: { middlewares: [retainSearchParams(["configurator"])] },
  component: lazyRouteComponent(
    () => import("./registry/registry-page"),
    "RegistryPage",
  ),
});
const spendingRoute = createRoute({
  getParentRoute: () => tenantRoute,
  path: "/spending",
  validateSearch: workspaceSearch,
  component: lazyRouteComponent(
    () => import("./usage/spending-page"),
    "SpendingPage",
  ),
});
const settingsRoute = createRoute({
  getParentRoute: () => tenantRoute,
  path: "/settings",
  validateSearch: workspaceSearch,
  component: lazyRouteComponent(
    () => import("./tenants/settings-page"),
    "SettingsPage",
  ),
});
const auditRoute = createRoute({
  getParentRoute: () => tenantRoute,
  path: "/audit",
  validateSearch: (search: Search): { subject?: string } => {
    const subject = text(search.subject);
    return subject ? { subject } : {};
  },
  component: lazyRouteComponent(
    () => import("./audit/audit-page"),
    "AuditPage",
  ),
});

const workspaceRoute = createRoute({
  getParentRoute: () => signedInRoute,
  path: "/w/$ws",
  component: WorkspaceArea,
});
const workspaceIndexRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/",
  beforeLoad: ({ params }) => {
    throw redirect({ to: "/w/$ws/tasks", params, replace: true });
  },
});
const tasksRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/tasks",
  validateSearch: (search: Search): { new?: true } =>
    search.new === true ? { new: true } : {},
  component: lazyRouteComponent(
    () => import("./tasks/tasks-page"),
    "TasksPage",
  ),
});
const taskRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/tasks/$task",
  validateSearch: taskSearch,
  component: lazyRouteComponent(() => import("./tasks/task-page"), "TaskPage"),
});
const dutiesRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/duties",
  validateSearch: (search: Search): { duty?: string } => {
    const duty = text(search.duty);
    return duty ? { duty } : {};
  },
  component: lazyRouteComponent(
    () => import("./duties/duties-page"),
    "DutiesPage",
  ),
});
const libraryRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/library",
  validateSearch: librarySearch,
  component: lazyRouteComponent(
    () => import("./library/library-page"),
    "LibraryPage",
  ),
});
const monitoringRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/monitoring",
  component: lazyRouteComponent(
    () => import("./monitoring/monitoring-page"),
    "MonitoringPage",
  ),
});
const collectionRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/library/collections/$slug",
  component: lazyRouteComponent(
    () => import("./collections/collection-page"),
    "CollectionPage",
  ),
});

export const router = createRouter({
  routeTree: rootRoute.addChildren([
    signInRoute,
    arrivingRoute.addChildren([homeRoute, invitationRoute]),
    signedInRoute.addChildren([
      inboxRoute,
      tenantRoute.addChildren([
        tenantIndexRoute,
        registryRoute,
        spendingRoute,
        settingsRoute,
        auditRoute,
      ]),
      workspaceRoute.addChildren([
        workspaceIndexRoute,
        tasksRoute,
        taskRoute,
        dutiesRoute,
        libraryRoute,
        monitoringRoute,
        collectionRoute,
      ]),
    ]),
  ]),
  defaultErrorComponent: ScreenError,
  defaultNotFoundComponent: NotFoundPage,
  defaultPendingComponent: ScreenPending,
  // The code of a screen loads once someone points at its link.
  defaultPreload: "intent",
  defaultPreloadStaleTime: 0,
  defaultPendingMinMs: 200,
  scrollRestoration: true,
  // The page itself never scrolls; its main landmark does.
  scrollToTopSelectors: ["#main"],
});
declare module "@tanstack/react-router" {
  interface Register {
    router: typeof router;
  }
}
