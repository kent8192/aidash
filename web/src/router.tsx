import {
  createRootRoute,
  createRoute,
  createRouter,
  lazyRouteComponent,
  Outlet,
  redirect,
  type ErrorComponentProps,
} from "@tanstack/react-router";
import { messageOf } from "./api/errors";
import { Alert, Loading } from "./components/patterns";
import { Toaster } from "./components/ui/sonner";
import { ConnectionGate } from "./connection-gate";
import { pluginSearch } from "./plugins/model";
import { usePreferences } from "./preferences";
import { SessionGate, SignInPage } from "./session";
import { shellCopy } from "./shell/copy";
import { NoticePage } from "./shell/notice-page";
import { taskViews, type TaskView } from "./tasks/model";
import { useCopy } from "./ui";
import { InvitationPage } from "./workspaces/invitation-page";
import { HomePage, WorkspaceLayout } from "./workspaces/layout";

function Root() {
  const { theme } = usePreferences();
  return (
    <div className="flex h-dvh min-h-0 flex-col bg-background text-foreground">
      <Outlet />
      <Toaster theme={theme} />
    </div>
  );
}
function SignedIn() {
  const { locale } = usePreferences();
  return (
    <ConnectionGate english={locale === "en-US"}>
      <SessionGate>
        <Outlet />
      </SessionGate>
    </ConnectionGate>
  );
}
function NotFound() {
  const copy = useCopy(shellCopy);
  return (
    <NoticePage
      title={copy.notFound}
      body={copy.notFoundBody}
      action={copy.home}
    />
  );
}
/** One screen's crash leaves the frame around it working. */
function ScreenError({ error, reset }: ErrorComponentProps) {
  return (
    <div className="p-4 md:p-6">
      <Alert retry={reset}>{messageOf(error)}</Alert>
    </div>
  );
}
function ScreenPending() {
  return (
    <div className="px-4 py-3 md:px-6">
      <Loading />
    </div>
  );
}

const rootRoute = createRootRoute({ component: Root });
const signInRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/sign-in",
  component: SignInPage,
});
const signedInRoute = createRoute({
  getParentRoute: () => rootRoute,
  id: "signed-in",
  component: SignedIn,
});
const homeRoute = createRoute({
  getParentRoute: () => signedInRoute,
  path: "/",
  component: HomePage,
});
const invitationRoute = createRoute({
  getParentRoute: () => signedInRoute,
  path: "/invitations/$token",
  component: InvitationPage,
});

const workspaceRoute = createRoute({
  getParentRoute: () => signedInRoute,
  path: "/w/$ws",
  component: WorkspaceLayout,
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
  validateSearch: (search: Record<string, unknown>): { new?: true } =>
    search.new === true ? { new: true } : {},
  component: lazyRouteComponent(
    () => import("./tasks/tasks-page"),
    "TasksPage",
  ),
});
const taskRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/tasks/$task",
  validateSearch: (search: Record<string, unknown>): { view?: TaskView } => {
    const view = taskViews.find((name) => name === search.view);
    return view ? { view } : {};
  },
  component: lazyRouteComponent(() => import("./tasks/task-page"), "TaskPage"),
});
const approvalsRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/approvals",
  component: lazyRouteComponent(
    () => import("./approvals/approvals-page"),
    "ApprovalsPage",
  ),
});
const memoryRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/memory",
  component: lazyRouteComponent(
    () => import("./memory/memory-page"),
    "MemoryPage",
  ),
});
const filesRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/files",
  component: lazyRouteComponent(
    () => import("./files/files-page"),
    "FilesPage",
  ),
});
const dutiesRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/duties",
  component: lazyRouteComponent(
    () => import("./duties/duties-page"),
    "DutiesPage",
  ),
});
const collectionsRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/collections",
  component: lazyRouteComponent(
    () => import("./collections/collections-page"),
    "CollectionsPage",
  ),
});
const collectionRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/collections/$slug",
  component: lazyRouteComponent(
    () => import("./collections/collection-page"),
    "CollectionPage",
  ),
});
const scriptsRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/scripts",
  component: lazyRouteComponent(
    () => import("./scripts/scripts-page"),
    "ScriptsPage",
  ),
});
const agentsRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/agents",
  component: lazyRouteComponent(
    () => import("./agents/agents-page"),
    "AgentsPage",
  ),
});
const pluginsRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/plugins",
  validateSearch: pluginSearch,
  component: lazyRouteComponent(
    () => import("./plugins/plugins-page"),
    "PluginsPage",
  ),
});
const connectionsRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/connections",
  component: lazyRouteComponent(
    () => import("./connections/connections-page"),
    "ConnectionsPage",
  ),
});
const usageRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/usage",
  component: lazyRouteComponent(
    () => import("./usage/usage-page"),
    "UsagePage",
  ),
});
const settingsRoute = createRoute({
  getParentRoute: () => workspaceRoute,
  path: "/settings",
  component: lazyRouteComponent(
    () => import("./workspaces/settings-page"),
    "WorkspaceSettingsPage",
  ),
});

export const router = createRouter({
  routeTree: rootRoute.addChildren([
    signInRoute,
    signedInRoute.addChildren([
      homeRoute,
      invitationRoute,
      workspaceRoute.addChildren([
        workspaceIndexRoute,
        tasksRoute,
        taskRoute,
        approvalsRoute,
        memoryRoute,
        filesRoute,
        dutiesRoute,
        collectionsRoute,
        collectionRoute,
        scriptsRoute,
        agentsRoute,
        pluginsRoute,
        connectionsRoute,
        usageRoute,
        settingsRoute,
      ]),
    ]),
  ]),
  defaultErrorComponent: ScreenError,
  defaultNotFoundComponent: NotFound,
  defaultPendingComponent: ScreenPending,
  scrollRestoration: true,
  // The page itself never scrolls; its main landmark does.
  scrollToTopSelectors: ["#main"],
});
declare module "@tanstack/react-router" {
  interface Register {
    router: typeof router;
  }
}
