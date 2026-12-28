import { finishSettingAuthorization } from "./collaboration/setting-authorization";
import { ConnectionOutcomeBanner } from "./connections/install";
import { selfHostedPlanConnections } from "@slots/plan-connections";
import { lazy, Suspense, useEffect, useMemo, useRef, useState } from "react";
import React from "react";
import { createRoot } from "react-dom/client";
import { DisplayProvider } from "./record-view";
import {
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
  useLocation,
  useNavigate,
  useRouter,
} from "@tanstack/react-router";
import {
  QueryClient,
  QueryClientProvider,
  useQuery,
  useQueryClient,
} from "@tanstack/react-query";
import {
  session as getSession,
  suspendedExecutions,
  suspendedExecutionsResume,
  threadGet,
} from "./generated/aidash";
import { nodeLabel, nodeView } from "./node-selection";
import { discoveryQuery, useNodeSelection } from "./nodes";
import { AdministratorTenantNotice } from "./administrator-notice";
import { subscribe } from "./event-stream";
import { coalescedRefresh } from "./query-refresh";
import {
  AUTHENTICATION_EXPIRED,
  apiFetch,
  sessionFetch,
  authenticatedFetch,
  signIn,
  signOut,
  dashboardContext,
  mappingContext,
  selectDashboardContext,
} from "./transport";
import { ConnectionGate } from "./connection-gate";
import { LocaleContext, useI18n, type Locale } from "./ui";
import type { KanbanCard } from "./collaboration/kanban-api";
import { Kanban } from "./collaboration/kanban";
import { Channel } from "./collaboration/channel";
import { ThreadDashboard } from "./collaboration/request/dashboard";
import { Workbench } from "./workbench";
const Configuration = lazy(() =>
  import("./collaboration/settings").then((module) => ({
    default: module.Configuration,
  })),
);

import type { TenantState, HumanRequest, Thread } from "./types";
import { mergeThreadTasks, mergeWindow } from "./window-pages";
import { useWindowPages } from "./use-window-pages";

const noThreads: Thread[] = [];

/** One page of a Node's Threads beyond the `/api/state` window. */
async function readThreadPage(
  node: string | undefined,
  cursor: string,
  signal?: AbortSignal,
) {
  const params = new URLSearchParams({ cursor });
  if (node) params.set("node", node);
  return (await (
    await authenticatedFetch(`/api/threads?${params}`, { signal })
  ).json()) as { items: Thread[]; next_cursor: string | null };
}

/** One page of a Node's pending Human Requests (`GET /api/human-requests`). */
async function readHumanPage(
  node: string | undefined,
  cursor: string,
  signal?: AbortSignal,
) {
  const params = new URLSearchParams({ cursor });
  if (node) params.set("node", node);
  return (await (
    await authenticatedFetch(`/api/human-requests?${params}`, { signal })
  ).json()) as { items: HumanRequest[]; next_cursor: string | null };
}
const noHumanRequests: HumanRequest[] = [];
import type { Selection } from "./collaboration/details";
const OperationsDialog = lazy(() =>
  import("./collaboration/details").then((module) => ({
    default: module.OperationsDialog,
  })),
);
import { collaborationCopy } from "./collaboration/copy";
import {
  chooseChannel,
  parseQuery,
  resolveLocation,
  stringifyQuery,
  type Destination,
  type SettingsSection,
} from "./collaboration/model";
import "./design-system.css";
import {
  ConversationTools,
  CreatorTools,
  TrustTools,
} from "./integrated-tools";
import { Button } from "./components/ui/button";
import { TooltipProvider } from "./components/ui/tooltip";
import { NotificationProvider } from "./notifications";
import { useApprovalInbox } from "./capabilities/inbox";
import { useCaptureTimeZone } from "./time-zones";
import type { DutyNotices } from "./duties-model";
import type { NoticeTarget } from "./notifications/model";
import {
  storedThemePreference,
  useTheme,
  type Theme,
  type ThemePreference,
} from "./theme";
import { PlanConnectionBanner } from "./plan-connections";
import { AppShell } from "./shell/app-shell";
import {
  listAppPlacements,
  pinAppPlacement,
  unpinAppPlacement,
  warmAppPlacements,
} from "./tenant-apps/api";
import { tenantAppsCopy } from "./tenant-apps/copy";
import { TenantAppHost } from "./tenant-apps/host";
import {
  buildAppPath,
  buildOpenTargetRoute,
  isPlacementAccessibleInNode,
  normalizeAppSubPath,
  withAppQuery,
  type AppPlacement,
} from "./tenant-apps/model";
import { AuthCard } from "./shell/auth-card";
import { Alert, Loading } from "./components/patterns";
import { authCopy, shellCopy } from "./shell/copy";
import { signInMethods } from "@slots/sign-in";
import { BillingNotice } from "@slots/billing";
import {
  CreateTenantForm,
  InvitationLanding,
  invitationTenant,
  SESSION_CHANGED,
  type CreatedTenant,
} from "./tenancy";
import { DeletedTenants, type DeletedTenant } from "./tenant-deletion";

function SignInEntry({
  locale,
  setLocale,
}: {
  locale: Locale;
  setLocale: (locale: Locale) => void;
}) {
  const configuration = useQuery({
    queryKey: ["sign-in-configuration"],
    queryFn: async () => {
      const response = await fetch("/auth/config", { cache: "no-store" });
      if (!response.ok) throw new Error();
      return response.json() as Promise<{
        enabled: boolean;
        provider?: string;
      }>;
    },
  });
  const method = configuration.data?.enabled
    ? signInMethods[configuration.data.provider ?? ""]
    : undefined;
  if (method)
    return (
      <Suspense
        fallback={
          <AuthCard title="Aidash">
            <Loading>{shellCopy[locale].loading}</Loading>
          </AuthCard>
        }
      >
        <method.Page locale={locale} setLocale={setLocale} />
      </Suspense>
    );
  return (
    <AuthCard title="Aidash">
      <p role="status" className="text-muted-foreground">
        {configuration.isLoading
          ? shellCopy[locale].loading
          : authCopy[locale].setup}
      </p>
    </AuthCard>
  );
}

const queryClient = new QueryClient({
  defaultOptions: { queries: { retry: 1, staleTime: 1000 } },
});
type Search = {
  channel?: string;
  focus?: string;
  view?: string;
  tenant?: string;
  node?: string;
  request?: string;
  approval?: string;
  duty?: string;
};
type BrowserSession = {
  id: string;
  sign_in_method_prompt?: { identity_id: string; account_url: string };
  deployment_administrator: boolean;
  personal_account?: boolean;
  /** Whether the Tenancy Rules let this identity create Tenants now. */
  tenant_creation?: boolean;
  /** Whether this Deployment issues Invitations. */
  invitations?: boolean;
  mappings: {
    id: string;
    tenant: string;
    label?: string | null;
    subject: string;
    personal?: boolean;
    credential_active?: boolean;
  }[];
  /** Deleted Tenants this identity is mapped into; not in `mappings`. */
  deleted_tenants?: DeletedTenant[];
  /** Whether this identity's Personal Tenant is deleted and it may start a new one. */
  personal_tenant_deleted?: boolean;
};

function SignInMethodPrompt({
  prompt,
}: {
  prompt: { identity_id: string; account_url: string };
}) {
  const { t } = useI18n();
  const storageKey = `aidash.sign-in-method-prompt.${prompt.identity_id}`;
  const [dismissed, setDismissed] = useState(() => {
    try {
      return Number(localStorage.getItem(storageKey) ?? 0) > Date.now();
    } catch {
      return false;
    }
  });
  if (dismissed) return null;
  return (
    <div
      role="status"
      className="flex items-center justify-between gap-4 border-b bg-muted px-4 py-2 text-sm"
    >
      <span>
        {t("signInMethodPrompt")}{" "}
        <a className="underline" href={prompt.account_url}>
          {t("signInMethodPromptAccount")}
        </a>
      </span>
      <button
        type="button"
        onClick={() => {
          try {
            localStorage.setItem(
              storageKey,
              String(Date.now() + 30 * 24 * 60 * 60 * 1000),
            );
          } catch {
            /* Keep the prompt dismissed for this page. */
          }
          setDismissed(true);
        }}
      >
        {t("signInMethodPromptDismiss")}
      </button>
    </div>
  );
}
/**
 * One action that resumes every Run of this person that an Account suspension
 * paused (#876). The server lists them, since `/api/state` holds only a window
 * of Runs (#664) and does not say who started one.
 */
function SuspendedRunsPrompt() {
  const { t } = useI18n();
  const client = useQueryClient();
  const [busy, setBusy] = useState(false);
  const [outcome, setOutcome] = useState("");
  const listed = useQuery({
    queryKey: ["suspended-executions"],
    queryFn: () => suspendedExecutions(),
    refetchInterval: 60_000,
  });
  const paused = listed.data?.runs ?? [];
  if (paused.length === 0) return null;
  async function resume() {
    setBusy(true);
    setOutcome("");
    try {
      const { runs: results } = await suspendedExecutionsResume();
      const resumed = results.filter(
        (result) => result.outcome === "resumed",
      ).length;
      if (results.length > 0)
        setOutcome(
          t("suspendedRunsResumed")
            .replace("{resumed}", String(resumed))
            .replace("{total}", String(results.length)),
        );
    } catch (reason) {
      setOutcome(reason instanceof Error ? reason.message : String(reason));
    } finally {
      await Promise.all([
        client.invalidateQueries({ queryKey: ["suspended-executions"] }),
        client.invalidateQueries({ queryKey: ["state"] }),
      ]);
      setBusy(false);
    }
  }
  return (
    <div
      role="status"
      className="flex items-center justify-between gap-4 border-b bg-muted px-4 py-2 text-sm"
    >
      <span>{outcome || t("suspendedRunsPaused")}</span>
      <Button
        type="button"
        size="sm"
        disabled={busy}
        onClick={() => void resume()}
      >
        {t("suspendedExecutionsResume")}
      </Button>
    </div>
  );
}
type Registration = { status: string; expires_at: string } | null;
/** The Mapping an emailed approval link (`?tenant=`) names, when the saved
 *  selection is in another Tenant and exactly one active Mapping is in it. */
function linkedContext(
  session: BrowserSession,
  selected: string | null,
): string | null {
  const tenant = new URLSearchParams(window.location.search).get("tenant");
  if (!tenant) return selected;
  const active = session.mappings.filter(
    (mapping) =>
      mapping.tenant === tenant && mapping.credential_active !== false,
  );
  if (active.some((mapping) => mappingContext(mapping) === selected))
    return selected;
  return active.length === 1 ? mappingContext(active[0]) : selected;
}
function sessionContext(session: BrowserSession, selected: string | null) {
  // An inactive credential fails with 401 and ends the browser session, so
  // neither a saved selection nor the default may use it.
  if (
    selected === "deployment_administrator"
      ? session.deployment_administrator
      : session.mappings.some(
          (mapping) =>
            selected === mappingContext(mapping) &&
            mapping.credential_active !== false,
        )
  )
    return selected;
  const personal = session.mappings.filter(
    (mapping) => mapping.personal && mapping.credential_active,
  );
  return personal.length === 1 ? mappingContext(personal[0]) : null;
}
function App() {
  const [locale, setLocale] = useState<Locale>(() =>
    localStorage.getItem("aidash-locale") === "en-US" ? "en-US" : "ja-JP",
  );
  const { preference, theme, setPreference } = useTheme();
  useEffect(() => {
    document.documentElement.lang = locale;
    localStorage.setItem("aidash-locale", locale);
  }, [locale]);
  return (
    <LocaleContext value={locale}>
      <div className="flex h-dvh min-h-0 flex-col bg-background text-foreground">
        <ConnectionOutcomeBanner outcome={connectionOutcome} />
        {window.location.pathname === "/sign-in" ? (
          <SignInEntry locale={locale} setLocale={setLocale} />
        ) : invitationTenant(window.location.pathname) ? (
          <InvitationLanding
            tenant={invitationTenant(window.location.pathname) ?? ""}
          />
        ) : (
          <ConnectionGate english={locale === "en-US"}>
            <Dashboard
              locale={locale}
              setLocale={setLocale}
              theme={theme}
              preference={preference}
              setPreference={setPreference}
            />
          </ConnectionGate>
        )}
      </div>
    </LocaleContext>
  );
}
function Dashboard({
  locale,
  setLocale,
  theme,
  preference,
  setPreference,
}: {
  locale: Locale;
  setLocale: (locale: Locale) => void;
  theme: Theme;
  preference: ThemePreference;
  setPreference: (preference: ThemePreference) => void;
}) {
  const { t } = useI18n();
  const copy = collaborationCopy[locale];
  const location = useLocation();
  const navigate = useNavigate();
  const router = useRouter();
  const route = resolveLocation(location.pathname, location.searchStr);
  const client = useQueryClient();
  const [authLoading, setAuthLoading] = useState(true);
  const [oidcEnabled, setOidcEnabled] = useState(false);
  const [oidcProvider, setOidcProvider] = useState("google");
  const [browserSession, setBrowserSession] = useState<BrowserSession | null>(
    null,
  );
  const [context, setContext] = useState<string | null>(null);
  const connected = browserSession !== null && context !== null;
  const auth = authCopy[locale];
  const [streamStatus, setStreamStatus] = useState<"live" | "reconnecting">(
    "reconnecting",
  );
  const [selection, setSelection] = useState<Selection | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const busyRef = useRef(false);
  const [registrationSubmitting, setRegistrationSubmitting] = useState(false);
  const [registrationError, setRegistrationError] = useState("");
  const registrationBusy = useRef(false);
  const registration = useQuery({
    queryKey: ["registration", browserSession?.id],
    queryFn: async (): Promise<Registration> => {
      const response = await sessionFetch("/auth/registration", {
        cache: "no-store",
      });
      if (!response.ok) throw new Error("Unable to read registration status");
      return response.json() as Promise<Registration>;
    },
    enabled: browserSession !== null,
    refetchInterval: 60_000,
  });
  const requestRegistration = async () => {
    if (registrationBusy.current) return;
    registrationBusy.current = true;
    setRegistrationSubmitting(true);
    setRegistrationError("");
    try {
      const response = await sessionFetch("/auth/registration", {
        method: "POST",
      });
      if (!response.ok)
        throw new Error(
          ((await response.json()) as { error?: string }).error ??
            "Registration failed",
        );
      client.setQueryData(
        ["registration", browserSession?.id],
        (await response.json()) as Registration,
      );
    } catch (reason) {
      setRegistrationError(
        reason instanceof Error ? reason.message : String(reason),
      );
    } finally {
      registrationBusy.current = false;
      setRegistrationSubmitting(false);
    }
  };
  const session = useQuery({
    queryKey: ["session"],
    queryFn: () => getSession(),
    enabled: connected,
    refetchInterval: 5000,
  });
  // A Deployment Administrator's role grants no Tenant content authority
  // (ADR 0102): the server refuses Tenant content routes and event streams in
  // this context, so the dashboard does not ask for them.
  const administratorContext = context === "deployment_administrator";
  const deploymentAdministrator =
    session.data?.access.kind === "deployment_administrator";
  const subjectTenant =
    session.data?.access.kind === "subject" ? session.data.access.tenant : null;
  const subjectName =
    session.data?.access.kind === "subject"
      ? session.data.access.subject
      : null;
  // The Tenant is known from the selected Mapping before `/api/session`
  // answers, so the Nodes are read while State is.
  const mappedTenant =
    browserSession?.mappings.find(
      (mapping) => mappingContext(mapping) === context,
    )?.tenant ?? null;
  const remembered = useNodeSelection(subjectTenant ?? mappedTenant);
  const nodeGeneration = useRef(0);
  useEffect(() => {
    nodeGeneration.current += 1;
  }, [remembered.selected?.name]);
  const state = useQuery({
    queryKey: ["state", remembered.selected?.name],
    queryFn: async (): Promise<TenantState> => {
      const params = new URLSearchParams();
      if (remembered.selected?.name)
        params.set("node", remembered.selected.name);
      const result = (await (
        await authenticatedFetch(`/api/state?${params}`)
      ).json()) as TenantState;
      return result;
    },
    enabled: connected && (administratorContext || !remembered.pending),
    refetchInterval: 60_000,
  });
  // "Show more" pages beyond the Thread and pending Human Request windows
  // of `/api/state` (#664) belong to one Node: a refresh re-reads them from
  // the fresh window's cursor instead of dropping them, and only a Node
  // change resets them. The pending list is how the dashboard learns that a
  // request was answered (a request leaves it once answered), and a new
  // Thread moves the Thread window's boundary, so each fresh window
  // re-reads the loaded range rather than keeping pages read after the old
  // boundary.
  const pagesKey = `${context ?? ""}:${remembered.selected?.name ?? ""}`;
  const selectedNode = remembered.selected?.name;
  const threadPages = useWindowPages<Thread>({
    key: pagesKey,
    windowCursor: state.data?.next_cursors.threads ?? null,
    freshAt: state.dataUpdatedAt,
    readPage: (cursor, signal) => readThreadPage(selectedNode, cursor, signal),
    none: noThreads,
  });
  const olderThreads = threadPages.older;
  const threadCursor = threadPages.cursor;
  const humanPages = useWindowPages<HumanRequest>({
    key: pagesKey,
    windowCursor: state.data?.next_cursors.human_requests ?? null,
    freshAt: state.dataUpdatedAt,
    readPage: (cursor, signal) => readHumanPage(selectedNode, cursor, signal),
    none: noHumanRequests,
  });
  const olderHumans = humanPages.older;
  const humanCursor = humanPages.cursor;
  // State is scoped to the selected Node.
  const projected = useMemo(() => {
    const fresh = state.isError ? undefined : state.data;
    if (!fresh) return fresh;
    return {
      ...fresh,
      threads: mergeWindow(fresh.threads, olderThreads),
      next_cursors: {
        ...fresh.next_cursors,
        threads: threadCursor,
        human_requests: humanCursor,
      },
    };
  }, [state.isError, state.data, olderThreads, threadCursor, humanCursor]);
  const outsideWindow = Boolean(
    projected &&
      route.channel &&
      !projected.threads.some((row) => row.id === route.channel),
  );
  const selectedThread = useQuery({
    queryKey: ["thread", route.channel],
    queryFn: ({ signal }) => threadGet(route.channel, undefined, { signal }),
    enabled: outsideWindow,
  });
  // React Query keeps the last snapshot after a failed re-read (for example
  // 403 once access is withdrawn), so a failed snapshot counts as none: it
  // must not move the Node or bring the Thread, its Tasks and Artifacts
  // back into State.
  const selectedSnapshot =
    outsideWindow &&
    !selectedThread.isError &&
    selectedThread.data?.thread?.id === route.channel
      ? selectedThread.data
      : undefined;
  useEffect(() => {
    const thread = selectedSnapshot?.thread;
    if (
      thread &&
      thread.node !== remembered.selected?.name &&
      remembered.nodes.some((node) => node.name === thread.node)
    ) {
      remembered.select(thread.node);
    }
  }, [selectedSnapshot, remembered]);
  const everything = useMemo(() => {
    const snapshot = selectedSnapshot;
    if (
      !projected ||
      !snapshot ||
      snapshot.thread.node !== remembered.selected?.name
    )
      return projected;
    return {
      ...projected,
      threads: [...projected.threads, snapshot.thread],
      tasks: mergeThreadTasks(projected.tasks, snapshot),
    };
  }, [projected, selectedSnapshot, remembered.selected?.name]);
  const channelNode = route.channel
    ? everything?.threads.find((value) => value.id === route.channel)?.node
    : undefined;
  const current =
    remembered.nodes.find((value) => value.name === channelNode) ??
    remembered.selected;
  const nodes = useMemo(
    () => ({ ...remembered, selected: current }),
    [remembered, current],
  );
  const nodeState = useMemo(
    () =>
      everything
        ? {
            ...nodeView(everything, current),
            human_requests: mergeWindow(everything.human_requests, olderHumans),
          }
        : undefined,
    [everything, current, olderHumans],
  );
  // Capability approvals are addressed to tenant subjects, never to Deployment Administrators.
  const inbox = {
    ...useApprovalInbox(connected && subjectTenant !== null),
    threadByRun: new Map(
      everything?.runs.map((run) => [run.id, run.thread_id] as const),
    ),
  };
  // A person's first visit records the browser's zone (#1867).
  useCaptureTimeZone(subjectTenant);
  // Stopped Schedules and the Tasks Schedules started, for the bell (#557).
  const dutyNotices = useQuery({
    queryKey: ["schedule-notices"],
    queryFn: () => apiFetch<DutyNotices>("/api/duties/notices"),
    refetchInterval: 15000,
    retry: false,
    enabled: connected && subjectTenant !== null,
  });
  const [queueOpen, setQueueOpen] = useState(false);
  const [dismissedApproval, setDismissedApproval] = useState<string>();
  const approval =
    route.section === "trust" ? location.search.approval : undefined;
  const linkedApproval =
    approval && approval !== dismissedApproval
      ? inbox.pending?.find((item) => item.id === approval)
      : undefined;
  const discovery = useQuery({
    ...discoveryQuery(current),
    enabled: connected && !administratorContext && !nodes.pending,
    refetchInterval: 10000,
  });
  const go = (
    section: Destination,
    context: {
      channel?: string;
      focus?: string;
      settings?: SettingsSection;
    } = {},
  ) => {
    if (section === "apps") return;
    setSelection(null);
    void navigate({
      to: "/$section",
      params: { section },
      search: {
        channel:
          section === "kanban" ? undefined : (context.channel ?? route.channel),
        focus:
          section !== "settings" ? (context.focus ?? route.focus) : undefined,
        view:
          section === "settings"
            ? (context.settings ?? route.settings)
            : undefined,
      },
    });
  };
  const appRouteNode = route.app?.node;
  const appRouteSynced = useRef<string | null>(null);
  useEffect(() => {
    if (!appRouteNode) {
      appRouteSynced.current = null;
      return;
    }
    if (
      appRouteSynced.current !== appRouteNode &&
      remembered.nodes.some((item) => item.name === appRouteNode)
    ) {
      appRouteSynced.current = appRouteNode;
      if (remembered.selected?.name !== appRouteNode)
        remembered.select(appRouteNode);
    }
  }, [appRouteNode, remembered]);
  const activeAppNode = appRouteNode ?? current?.name ?? "";
  const appPlacements = useQuery({
    queryKey: ["app-placements", activeAppNode],
    queryFn: ({ signal }) =>
      listAppPlacements(activeAppNode || undefined, signal),
    enabled:
      connected &&
      !administratorContext &&
      (!nodes.pending || Boolean(appRouteNode)),
    retry: false,
  });
  const warmedNode = useRef<string | null>(null);
  useEffect(() => {
    if (!connected || administratorContext || !activeAppNode) return;
    const key = `${context ?? ""}:${activeAppNode}`;
    if (warmedNode.current === key) return;
    warmedNode.current = key;
    void warmAppPlacements(activeAppNode).catch(() => undefined);
  }, [connected, administratorContext, context, activeAppNode]);
  const openAppPlacement = (placement: AppPlacement) => {
    const targetNode =
      placement.scope === "node"
        ? (placement.node ?? current?.name ?? "")
        : (current?.name ?? placement.allowed_nodes[0] ?? "");
    if (!targetNode) return;
    setSelection(null);
    void navigate({
      to: "/nodes/$node/apps/$placementId",
      params: { node: targetNode, placementId: placement.id },
      search: {},
    });
  };
  const toggleAppPin = async (placement: AppPlacement) => {
    if (placement.pinned) await unpinAppPlacement(placement.id);
    else await pinAppPlacement(placement.id);
    await Promise.all([
      client.invalidateQueries({ queryKey: ["app-placements"] }),
      client.invalidateQueries({ queryKey: ["tenant-apps"] }),
    ]);
  };
  useEffect(() => {
    let cancelled = false;
    sessionStorage.removeItem("aidash-token");
    const restore = async () => {
      try {
        const configResponse = await sessionFetch("/auth/config", {
          cache: "no-store",
        });
        if (!configResponse.ok)
          throw new Error("Aidash authentication is unavailable");
        const config = (await configResponse.json()) as {
          enabled: boolean;
          provider?: string;
        };
        if (cancelled) return;
        setOidcEnabled(config.enabled);
        setOidcProvider(config.provider ?? "google");
        if (!config.enabled) return;
        const response = await sessionFetch("/auth/session", {
          cache: "no-store",
        });
        if (response.status === 401) return;
        if (!response.ok) throw new Error("Unable to read browser session");
        const session = (await response.json()) as BrowserSession;
        if (cancelled) return;
        const previousSession = sessionStorage.getItem("aidash-session-id");
        if (previousSession !== session.id) selectDashboardContext(null);
        sessionStorage.setItem("aidash-session-id", session.id);
        const selected = sessionContext(
          session,
          linkedContext(session, dashboardContext()),
        );
        selectDashboardContext(selected);
        setBrowserSession(session);
        setContext(selected);
      } catch (reason) {
        if (!cancelled)
          setError(reason instanceof Error ? reason.message : String(reason));
      } finally {
        if (!cancelled) setAuthLoading(false);
      }
    };
    void restore();
    return () => {
      cancelled = true;
    };
  }, []);
  const clearBrowser = () => {
    selectDashboardContext(null);
    sessionStorage.removeItem("aidash-session-id");
    setContext(null);
    setBrowserSession(null);
    setSelection(null);
    setRegistrationError("");
    client.clear();
  };
  const chooseContext = (selected: string) => {
    void client.cancelQueries();
    client.clear();
    selectDashboardContext(selected);
    setContext(selected);
    setStreamStatus("reconnecting");
    setSelection(null);
  };
  const logOut = async (allDevices: boolean) => {
    try {
      await signOut(allDevices);
      clearBrowser();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
    }
  };
  // A new Tenant's Creator works in it right away through its first Mapping.
  const tenantCreated = async (created: CreatedTenant) => {
    const response = await sessionFetch("/auth/session", {
      cache: "no-store",
    });
    if (!response.ok) return;
    const current = (await response.json()) as BrowserSession;
    setBrowserSession(current);
    if (created.mapping_id)
      chooseContext(
        mappingContext({ tenant: created.name, id: created.mapping_id }),
      );
  };
  const disconnect = () => {
    void logOut(false);
  };
  useEffect(() => {
    const revoked = (event: Event) => {
      setError((event as CustomEvent<string>).detail);
      selectDashboardContext(null);
      sessionStorage.removeItem("aidash-session-id");
      setContext(null);
      setBrowserSession(null);
      setSelection(null);
      client.clear();
    };
    window.addEventListener(AUTHENTICATION_EXPIRED, revoked);
    return () => window.removeEventListener(AUTHENTICATION_EXPIRED, revoked);
  }, [client]);
  const browserSessionId = browserSession?.id;
  useEffect(() => {
    if (!browserSessionId) return;
    let lastSent = 0;
    const onActivity = () => {
      if (Date.now() - lastSent < 15_000) return;
      lastSent = Date.now();
      void sessionFetch("/auth/activity", {
        method: "POST",
        credentials: "same-origin",
      }).catch(() => {
        /* Session polling reports connectivity and revocation. */
      });
    };
    window.addEventListener("pointerdown", onActivity);
    window.addEventListener("keydown", onActivity);
    return () => {
      window.removeEventListener("pointerdown", onActivity);
      window.removeEventListener("keydown", onActivity);
    };
  }, [browserSessionId]);
  useEffect(() => {
    if (!browserSessionId) return;
    let cancelled = false;
    const refresh = async () => {
      try {
        const response = await sessionFetch("/auth/session", {
          cache: "no-store",
        });
        if (cancelled) return;
        if (response.status === 401 || response.status === 403) {
          selectDashboardContext(null);
          sessionStorage.removeItem("aidash-session-id");
          setContext(null);
          setBrowserSession(null);
          client.clear();
          return;
        }
        if (!response.ok) return;
        const current = (await response.json()) as BrowserSession;
        if (cancelled) return;
        if (current.id !== browserSessionId) {
          void client.cancelQueries();
          const selected = sessionContext(current, null);
          selectDashboardContext(selected);
          sessionStorage.setItem("aidash-session-id", current.id);
          setContext(selected);
          setSelection(null);
          setRegistrationError("");
          client.clear();
          setBrowserSession(current);
          return;
        }
        const previous = dashboardContext();
        const selected = sessionContext(current, previous);
        if (selected !== previous) {
          void client.cancelQueries();
          selectDashboardContext(selected);
          setContext(selected);
          client.clear();
        }
        setBrowserSession(current);
      } catch {
        /* The next request still checks authority on the server. */
      }
    };
    const timer = window.setInterval(() => {
      void refresh();
    }, 60_000);
    const onVisible = () => {
      if (document.visibilityState === "visible") void refresh();
    };
    window.addEventListener("focus", refresh);
    window.addEventListener(SESSION_CHANGED, refresh);
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
      window.removeEventListener("focus", refresh);
      window.removeEventListener(SESSION_CHANGED, refresh);
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [browserSessionId, client]);
  useEffect(() => {
    if (!connected) return;
    const controller = new AbortController();
    const refresher = coalescedRefresh(client);
    const onFocus = () => refresher.refresh("state");
    window.addEventListener("focus", onFocus);
    let timer: ReturnType<typeof setTimeout> | undefined;
    if (!administratorContext)
      void subscribe(
        controller.signal,
        () => {
          if (timer) return;
          timer = setTimeout(() => {
            for (const key of [
              "state",
              "human-request",
              "thread",
              "channel-history",
              "kanban",
              "run",
              "marketplace",
              "generation",
              "provider-credentials",
              "provider-credential-bindings",
              "scratch-space",
              "tenant-apps",
              "app-placements",
            ]) {
              refresher.refresh(key);
            }
            timer = undefined;
          }, 250);
        },
        setStreamStatus,
      );
    return () => {
      window.removeEventListener("focus", onFocus);
      controller.abort();
      refresher.close();
      clearTimeout(timer);
    };
  }, [connected, client, context, administratorContext]);
  useEffect(() => {
    if (route.legacy) {
      void navigate({
        to: "/$section",
        params: { section: route.section },
        search: {
          channel: route.channel || undefined,
          focus: route.focus || undefined,
          view:
            route.integration === "semantic"
              ? "registry"
              : (route.integration ??
                (route.section === "settings" ? route.settings : undefined)),
          ...(route.integration === "semantic" ? { focus: "semantic" } : {}),
        },
        replace: true,
      });
    }
  }, [
    route.legacy,
    route.integration,
    route.section,
    route.settings,
    route.channel,
    route.focus,
    navigate,
  ]);
  const open = (value: Selection) => {
    setError("");
    setSelection(value);
  };
  const submit: import("./forms").Submit = async (
    request,
    onSuccess = "close",
  ) => {
    if (busyRef.current) return false;
    busyRef.current = true;
    setBusy(true);
    setError("");
    try {
      const result = await request();
      if (selection?.kind === "entity") {
        const registration = result as {
          id?: string;
          version?: string;
          extracting_documents?: boolean;
          carry_results?: {
            node: string;
            source_version: string | null;
            changed: string[];
            unapproved_dependencies: { id: string; version: string }[];
            carried: boolean;
          }[];
        };
        if (
          registration.id &&
          registration.version &&
          registration.carry_results?.some((item) => !item.carried)
        ) {
          void client.invalidateQueries();
          setSelection({
            kind: "registrationCarry",
            entity: result as Selection["entity"],
            carryResults: registration.carry_results,
            extraction: registration.extracting_documents
              ? { id: registration.id, version: registration.version }
              : undefined,
          });
          return true;
        }
        // Uploaded Reference Documents are extracted after registration
        // (#1168): follow them until the agent can run.
        if (
          registration.id &&
          registration.version &&
          registration.extracting_documents
        ) {
          void client.invalidateQueries();
          setSelection({
            kind: "documentExtraction",
            extraction: { id: registration.id, version: registration.version },
          });
          return true;
        }
      }
      if (selection?.kind === "thread" || selection?.kind === "goal") {
        // A channel renders only once the dashboard state lists it, so the
        // new one is opened after the refresh.
        await client.invalidateQueries();
        // Opening a Thread returns the Thread's own fields (#1008).
        const id = (result as { id?: string })?.id;
        if (id) go("collaboration", { channel: id });
      } else {
        // The request has succeeded, so the
        // dashboard refreshes behind it. A full refresh can take seconds,
        // longest right after an answer resumes a Run.
        void client.invalidateQueries();
      }
      if (onSuccess === "close") setSelection(null);
      return true;
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
      return false;
    } finally {
      busyRef.current = false;
      setBusy(false);
    }
  };
  const data = nodes.pending ? undefined : nodeState;
  useEffect(() => {
    if (
      !connected ||
      administratorContext ||
      route.section !== "collaboration" ||
      route.integration === "files" ||
      !route.focus ||
      !data
    ) {
      return;
    }
    const targetRun =
      everything?.runs.find((entry) => entry.id === route.focus) ??
      data.runs.find((entry) => entry.id === route.focus);
    if (!targetRun) return;
    const ownerThread = everything?.threads.find(
      (entry) => entry.id === targetRun.thread_id,
    );
    const runNode =
      nodes.nodes.find((entry) => entry.name === ownerThread?.node)?.address ??
      data.node.id;
    if (ownerThread?.node && ownerThread.node !== remembered.selected?.name) {
      nodes.select(ownerThread.node);
    }
    let cancelled = false;
    queueMicrotask(() => {
      if (cancelled) return;
      void navigate({
        to: "/$section",
        params: { section: "collaboration" },
        search: {
          channel: targetRun.thread_id,
          focus: "",
          view: undefined,
        },
      });
      setError("");
      setSelection({ kind: "run", run: targetRun, node: runNode });
    });
    return () => {
      cancelled = true;
    };
  }, [
    connected,
    administratorContext,
    route.section,
    route.integration,
    route.focus,
    data,
    everything,
    nodes,
    remembered.selected?.name,
    navigate,
  ]);
  if (!connected)
    return (
      <AuthCard title={browserSession ? auth.choose : t("connect")}>
        {error && <Alert>{error}</Alert>}
        {authLoading ? (
          <Loading>{shellCopy[locale].loading}</Loading>
        ) : !oidcEnabled ? (
          <p className="text-muted-foreground">{auth.setup}</p>
        ) : !browserSession ? (
          <Button
            size="lg"
            type="button"
            onClick={() => {
              const returnTo =
                window.location.pathname + window.location.search;
              setAuthLoading(true);
              void signIn(returnTo)
                .then(async () => {
                  const response = await sessionFetch("/auth/session", {
                    cache: "no-store",
                  });
                  if (!response.ok) throw new Error("Sign-in failed");
                  const current = (await response.json()) as BrowserSession;
                  const selected = sessionContext(current, null);
                  selectDashboardContext(selected);
                  sessionStorage.setItem("aidash-session-id", current.id);
                  setBrowserSession(current);
                  setContext(selected);
                })
                .catch((reason) => setError(String(reason)))
                .finally(() => setAuthLoading(false));
            }}
          >
            {signInMethods[oidcProvider]?.label[locale] ??
              (oidcProvider === "oidc" ? auth.signInOidc : auth.signIn)}
          </Button>
        ) : (
          <>
            {(browserSession.mappings.length > 0 ||
              browserSession.deployment_administrator) && (
              <div className="grid gap-1.5">
                {browserSession.mappings.map((mapping) => (
                  <Button
                    variant="outline"
                    size="lg"
                    key={mapping.id}
                    type="button"
                    className="justify-start font-mono text-xs"
                    onClick={() => chooseContext(mappingContext(mapping))}
                  >
                    {mapping.label ?? mapping.tenant} / {mapping.subject}
                  </Button>
                ))}
                {browserSession.deployment_administrator && (
                  <Button
                    variant="outline"
                    size="lg"
                    type="button"
                    className="justify-start font-mono text-xs"
                    onClick={() => chooseContext("deployment_administrator")}
                  >
                    {auth.deploymentAdministrator}
                  </Button>
                )}
              </div>
            )}
            <DeletedTenants
              tenants={browserSession.deleted_tenants ?? []}
              personalTenantDeleted={
                browserSession.personal_tenant_deleted ?? false
              }
            />
            {(browserSession.tenant_creation ||
              browserSession.deployment_administrator) && (
              <CreateTenantForm
                // Tenancy Rules govern only an External Identity's own
                // creations; a Deployment Administrator may always create.
                asDeploymentAdministrator={!browserSession.tenant_creation}
                onCreated={(created) => void tenantCreated(created)}
              />
            )}
            {browserSession.mappings.length === 0 &&
              !browserSession.deployment_administrator && (
                <div className="grid gap-3">
                  {(registrationError || registration.isError) && (
                    <Alert>
                      {registrationError || registration.error?.message}
                    </Alert>
                  )}
                  <p
                    className={
                      registration.data?.status === "pending"
                        ? "rounded-md bg-warning-soft px-3 py-2 text-xs text-warning"
                        : registration.data?.status === "rejected" ||
                            registration.data?.status === "expired"
                          ? "rounded-md bg-destructive-soft px-3 py-2 text-xs text-destructive"
                          : "text-muted-foreground"
                    }
                  >
                    {registration.data?.status === "pending"
                      ? auth.pending
                      : registration.data?.status === "rejected"
                        ? auth.rejected
                        : registration.data?.status === "expired"
                          ? auth.expired
                          : auth.choose}
                  </p>
                  {registration.data?.status !== "pending" && (
                    <Button
                      type="button"
                      disabled={
                        registration.isPending || registrationSubmitting
                      }
                      onClick={() => void requestRegistration()}
                    >
                      {auth.request}
                    </Button>
                  )}
                </div>
              )}
            <div className="flex flex-wrap gap-1 border-t border-border pt-3">
              <Button
                variant="ghost"
                size="sm"
                type="button"
                onClick={disconnect}
              >
                {auth.currentDevice}
              </Button>
              <Button
                variant="ghost"
                size="sm"
                type="button"
                onClick={() => {
                  void logOut(true);
                }}
              >
                {auth.allDevices}
              </Button>
            </div>
          </>
        )}
      </AuthCard>
    );
  const selectedRef = data
    ? chooseChannel(data.threads, route.channel)
    : undefined;
  const thread =
    selectedRef && data?.threads.find((value) => value.id === selectedRef.id);
  const currentChannel = thread?.id ?? route.channel;
  const runs = data
    ? data.runs.map((run) => ({ run, node: data.node.id }))
    : [];
  // The queue includes the selected Node's pending requests.
  const requests = (data?.human_requests ?? []).map((request) => {
    const owner = everything?.threads.find(
      (value) => value.id === request.thread_id,
    );
    const title = owner?.title ?? "";
    return {
      request,
      node:
        nodes.nodes.find((value) => value.name === owner?.node)?.address ??
        current?.address ??
        everything?.deployment.id ??
        "",
      thread:
        owner && nodes.nodes.length > 1
          ? `${nodeLabel(nodes.nodes, owner.node)} / ${title}`
          : title,
    };
  });
  const visit = async (target: NoticeTarget) => {
    // An approval is decided in the decision queue, where its card lives.
    if (target.kind === "approval") return setQueueOpen(true);
    if (target.kind === "administration")
      return window.location.assign(target.link ?? "/trust?view=authorization");
    // An App API notice opens its validated relative link inside the dashboard (#1866 d13).
    if (target.kind === "app") {
      const link = target.link;
      if (
        link &&
        link.startsWith("/") &&
        !link.startsWith("//") &&
        !link.includes("\\") &&
        !/%5c/i.test(link) &&
        ![...link].some((char) => {
          const code = char.charCodeAt(0);
          return code <= 0x1f || code === 0x7f;
        })
      ) {
        return window.location.assign(link);
      }
      return;
    }
    // A stopped Schedule is resumed or handed over among the person's Schedules.
    if (target.kind === "duty")
      return go("settings", { settings: "schedules" });
    const item =
      target.kind === "human"
        ? requests.find(
            (item) =>
              item.request.id === target.id && item.request.response === null,
          )
        : undefined;
    let task =
      target.kind === "task"
        ? everything?.tasks.find((task) => task.id === target.id)
        : undefined;
    let owner = everything?.threads.find(
      (thread) => thread.id === target.thread,
    );
    if (target.kind === "human" && !item) return;
    if ((!owner && item) || (target.kind === "task" && !task)) {
      const generation = nodeGeneration.current;
      try {
        const snapshot = await threadGet(target.thread);
        if (
          nodeGeneration.current !== generation ||
          client.getQueryState(["state", remembered.selected?.name])
            ?.dataUpdatedAt !== state.dataUpdatedAt
        )
          return;
        owner = snapshot.thread;
        if (target.kind === "task") {
          task = snapshot.tasks.find((value) => value.id === target.id);
          if (!task) return;
          client.setQueryData(["thread", target.thread], snapshot);
        }
        client.setQueryData<TenantState>(
          ["state", remembered.selected?.name],
          (old) =>
            old
              ? {
                  ...old,
                  threads: [
                    ...new Map(
                      [...old.threads, snapshot.thread].map((row) => [
                        row.id,
                        row,
                      ]),
                    ).values(),
                  ],
                }
              : old,
          { updatedAt: state.dataUpdatedAt },
        );
      } catch (reason) {
        setError(reason instanceof Error ? reason.message : String(reason));
        return;
      }
    }
    if (!owner) return;
    nodes.select(owner.node);
    go("collaboration", { channel: owner.id, focus: "" });
    if (item) open({ kind: "human", request: item.request, node: item.node });
    if (task) open({ kind: "taskDetail", task });
  };
  return (
    <DisplayProvider data={data} nodes={nodes}>
      <NotificationProvider
        key={`${browserSessionId}:${context}`}
        data={everything}
        node={remembered.selected?.name ?? ""}
        approvals={inbox.pending}
        schedules={dutyNotices.data}
        locale={locale}
        theme={theme}
        onSelect={visit}
      >
        {browserSession?.sign_in_method_prompt && (
          <SignInMethodPrompt
            key={browserSession.sign_in_method_prompt.identity_id}
            prompt={browserSession.sign_in_method_prompt}
          />
        )}
        {subjectTenant !== null && <SuspendedRunsPrompt />}
        <AppShell
          section={route.section}
          settings={route.settings}
          data={data}
          channel={currentChannel}
          deploymentAdministrator={deploymentAdministrator}
          streamStatus={administratorContext ? "live" : streamStatus}
          decisions={requests.filter((item) => item.request.response === null)}
          threadMore={{
            available: threadCursor !== null,
            loading: threadPages.loading,
            error: threadPages.error,
            load: () => void threadPages.loadMore(),
          }}
          humanMore={{
            available: humanCursor !== null,
            loading: humanPages.loading,
            error: humanPages.error,
            load: humanPages.loadMore,
          }}
          inbox={
            linkedApproval
              ? {
                  ...inbox,
                  pending: [
                    linkedApproval,
                    ...(inbox.pending ?? []).filter(
                      (item) => item.id !== linkedApproval.id,
                    ),
                  ],
                }
              : inbox
          }
          queueOpen={queueOpen || !!linkedApproval}
          setQueueOpen={(open) => {
            if (!open && linkedApproval)
              setDismissedApproval(linkedApproval.id);
            setQueueOpen(open);
          }}
          selectDecision={({ request, node }) =>
            visit({
              kind: "human",
              id: request.id,
              node,
              thread: request.thread_id,
            })
          }
          go={go}
          newRequest={() =>
            administratorContext
              ? go("collaboration", { channel: "" })
              : open({ kind: "goal" })
          }
          prepareChannel={() =>
            administratorContext
              ? go("collaboration", { channel: "" })
              : open({ kind: "thread" })
          }
          theme={theme}
          apps={
            !administratorContext
              ? {
                  node: activeAppNode,
                  placements: appPlacements.data ?? [],
                  activePlacementId:
                    route.section === "apps"
                      ? route.app?.placementId
                      : undefined,
                  onOpenPlacement: openAppPlacement,
                  onTogglePin: toggleAppPin,
                  onMenuOpen: () => {
                    if (activeAppNode)
                      void warmAppPlacements(activeAppNode).catch(
                        () => undefined,
                      );
                  },
                }
              : undefined
          }
          account={{
            name:
              session.data?.access.kind === "subject"
                ? session.data.access.subject
                : auth.deploymentAdministrator,
            provider: oidcProvider,
            context,
            mappings: browserSession?.mappings ?? [],
            deploymentAdministratorAllowed:
              browserSession?.deployment_administrator ?? false,
            personalAccount: browserSession?.personal_account ?? false,
            deletedTenants: browserSession?.deleted_tenants ?? [],
            personalTenantDeleted:
              browserSession?.personal_tenant_deleted ?? false,
            tenantCreation:
              (browserSession?.tenant_creation ?? false) ||
              (context === "deployment_administrator" &&
                (browserSession?.deployment_administrator ?? false)),
            tenantCreated: (created) => void tenantCreated(created),
            sharedAccess: {
              status: registration.data?.status,
              loading: registration.isPending,
              submitting: registrationSubmitting,
              error: registrationError || registration.error?.message,
              request: () => void requestRegistration(),
            },
            chooseContext,
            chooseNode: (name) => {
              nodes.select(name);
              // The open Thread belongs to the Node being left.
              if (route.section !== "kanban" && thread && thread.node !== name)
                go("collaboration", { channel: "" });
              if (
                route.section === "apps" &&
                route.app &&
                route.app.node !== name
              )
                go("collaboration", { channel: "" });
            },
            setLocale,
            logOut: (allDevices) => void logOut(allDevices),
            preference,
            setPreference,
          }}
        >
          <BillingNotice />
          {selfHostedPlanConnections && data?.access.kind === "subject" && (
            <PlanConnectionBanner
              key={`${browserSessionId}:${context}`}
              tenant={data.access.tenant}
              subject={data.access.subject}
              required={data.registry.some(
                (entry) =>
                  entry.kind === "model" &&
                  Boolean(
                    (entry.config as { plan_connection?: string } | null)
                      ?.plan_connection,
                  ),
              )}
            />
          )}
          {((error && !selection) || state.isError) && (
            <div className="grid shrink-0 gap-2 border-b border-border px-4 py-3 md:px-6">
              {error && !selection && <Alert>{error}</Alert>}
              {state.isError && (
                <Alert
                  retry={() => void state.refetch()}
                  retryLabel={copy.retry}
                >
                  <p>{state.error.message}</p>
                  {session.data && (
                    <Button
                      variant="outline"
                      size="sm"
                      type="button"
                      onClick={() => {
                        void navigate({
                          to: "/$section",
                          params: { section: "collaboration" },
                          search: {
                            channel: currentChannel || undefined,
                            view: "progress",
                          },
                        });
                      }}
                    >
                      {shellCopy[locale].recovery}
                    </Button>
                  )}
                </Alert>
              )}
            </div>
          )}
          {!data && !state.isError && (
            <Loading className="flex flex-1 items-center justify-center">
              {copy.processing}
            </Loading>
          )}
          {data && (
            <div className="relative flex min-h-0 flex-1 flex-col">
              {administratorContext &&
                (route.section === "collaboration" ||
                  route.section === "kanban" ||
                  route.section === "creator" ||
                  route.section === "apps") && <AdministratorTenantNotice />}
              {!administratorContext &&
                route.section === "collaboration" &&
                (thread ? (
                  <Channel
                    key={thread.id}
                    thread={thread}
                    card={
                      location.state.kanbanCard?.thread_id === thread.id
                        ? location.state.kanbanCard
                        : undefined
                    }
                    data={data}
                    discovery={discovery.isError ? undefined : discovery.data}
                    tools={(view) => {
                      void navigate({
                        to: "/$section",
                        params: { section: "collaboration" },
                        search: { channel: thread.id, view },
                      });
                    }}
                    runs={runs}
                    requests={requests}
                    open={open}
                  />
                ) : (
                  <ThreadDashboard
                    data={data}
                    unavailable={!!route.channel}
                    create={() => open({ kind: "goal" })}
                    select={(id) => {
                      void navigate({
                        to: "/$section",
                        params: { section: "collaboration" },
                        search: { channel: id },
                      });
                    }}
                  />
                ))}
              {!administratorContext && route.section === "kanban" && (
                <Kanban
                  node={current?.name ?? ""}
                  open={(card) =>
                    void navigate({
                      to: "/$section",
                      params: { section: "collaboration" },
                      search: { channel: card.thread_id },
                      state: {
                        kanbanCard: {
                          thread_id: card.thread_id,
                          number: card.number,
                          conducted: card.conducted,
                        },
                      },
                    })
                  }
                />
              )}
              {!administratorContext &&
                (route.section === "creator" || route.section === "trust") && (
                  <Workbench
                    key={context ?? ""}
                    mode={route.section}
                    data={data}
                    focus={route.focus}
                    select={(focus) => go(route.section, { focus })}
                    switchMode={(section, focus) => go(section, { focus })}
                    integratedTools={
                      route.section === "creator" ? (
                        <CreatorTools
                          data={data}
                          initiallyOpen={route.integration === "generation"}
                        />
                      ) : (
                        <TrustTools
                          configure={() =>
                            open({ kind: "goal", configurator: true })
                          }
                          offering={data.offering}
                          deploymentAdministrator={deploymentAdministrator}
                          invitations={browserSession?.invitations ?? false}
                          tenant={subjectTenant}
                          subject={subjectName}
                          initiallyOpen={route.integration === "authorization"}
                        />
                      )
                    }
                  />
                )}
              {!administratorContext &&
                route.section === "apps" &&
                route.app &&
                (() => {
                  const targetApp = route.app;
                  const placement = appPlacements.data?.find(
                    (item) => item.id === targetApp.placementId,
                  );
                  if (appPlacements.isPending) {
                    return (
                      <Loading className="flex flex-1 items-center justify-center">
                        {copy.processing}
                      </Loading>
                    );
                  }
                  if (appPlacements.isError) {
                    return (
                      <div className="p-6">
                        <Alert
                          retry={() => void appPlacements.refetch()}
                          retryLabel={copy.retry}
                        >
                          {tenantAppsCopy[locale].genericError}
                        </Alert>
                      </div>
                    );
                  }
                  if (!placement) {
                    return (
                      <div className="p-6">
                        <Alert>{tenantAppsCopy[locale].notFound}</Alert>
                      </div>
                    );
                  }
                  if (!isPlacementAccessibleInNode(placement, targetApp.node)) {
                    return (
                      <div className="p-6">
                        <Alert>{tenantAppsCopy[locale].accessDenied}</Alert>
                      </div>
                    );
                  }
                  const querySubPath = withAppQuery(
                    targetApp.subPath,
                    location.searchStr,
                  );
                  return (
                    <TenantAppHost
                      placement={placement}
                      node={targetApp.node}
                      subPath={querySubPath}
                      theme={theme}
                      locale={locale}
                      onNavigate={(subPath) => {
                        const normalized = normalizeAppSubPath(subPath);
                        if (!normalized) return;
                        router.history.push(
                          buildAppPath(
                            targetApp.node,
                            targetApp.placementId,
                            normalized,
                          ),
                        );
                      }}
                      onOpenTarget={(message) => {
                        const target = new URL(
                          buildOpenTargetRoute(
                            message,
                            targetApp.node,
                            data.access.kind === "subject"
                              ? data.access.tenant
                              : "",
                          ),
                          window.location.origin,
                        );
                        const section =
                          target.pathname === "/settings"
                            ? "settings"
                            : "collaboration";
                        void navigate({
                          to: "/$section",
                          params: { section },
                          search: {
                            node: target.searchParams.get("node") ?? undefined,
                            channel:
                              target.searchParams.get("channel") ?? undefined,
                            focus:
                              target.searchParams.get("focus") ?? undefined,
                            view: target.searchParams.get("view") ?? undefined,
                            tenant:
                              target.searchParams.get("tenant") ?? undefined,
                            request:
                              target.searchParams.get("request") ?? undefined,
                            duty: target.searchParams.get("duty") ?? undefined,
                          },
                        });
                      }}
                      onBack={() => go("collaboration", { channel: "" })}
                    />
                  );
                })()}
              {route.section === "settings" && (
                <Suspense
                  fallback={
                    <Loading className="p-6">{copy.processing}</Loading>
                  }
                >
                  <Configuration
                    data={data}
                    section={route.settings}
                    select={(settings) => go("settings", { settings })}
                    open={open}
                    disconnect={disconnect}
                    integration={route.integration}
                    channel={currentChannel}
                    focus={route.focus}
                    onOpenPlacement={openAppPlacement}
                    theme={theme}
                  />
                </Suspense>
              )}
            </div>
          )}
          {(administratorContext || !data) &&
            session.data &&
            route.section === "trust" && (
              <div className="min-h-0 flex-1 overflow-y-auto px-4 py-4 md:px-6">
                <TrustTools
                  offering={data?.offering}
                  deploymentAdministrator={deploymentAdministrator}
                  invitations={browserSession?.invitations ?? false}
                  tenant={subjectTenant}
                  subject={subjectName}
                  initiallyOpen={route.integration === "authorization"}
                />
              </div>
            )}
        </AppShell>
        {session.data && !administratorContext && (
          <ConversationTools
            key={`${context}:${route.integration}`}
            view={
              route.integration === "files" || route.integration === "progress"
                ? route.integration
                : undefined
            }
            data={data}
            stateError={state.isError ? state.error.message : undefined}
            nodeId={current?.address ?? ""}
            deploymentAdministrator={deploymentAdministrator}
            thread={currentChannel || undefined}
            focus={route.focus || undefined}
            close={() => go("collaboration", { focus: "" })}
          />
        )}
        {selection && data && !administratorContext && (
          <Suspense fallback={<Loading>{copy.processing}</Loading>}>
            <OperationsDialog
              selection={selection}
              data={data}
              discovery={discovery.isError ? undefined : discovery.data}
              open={open}
              close={() => setSelection(null)}
              submit={submit}
              error={error}
              busy={busy}
              visitChannel={(channel) => go("collaboration", { channel })}
            />
          </Suspense>
        )}
      </NotificationProvider>
    </DisplayProvider>
  );
}
const rootRoute = createRootRoute({
  component: App,
  validateSearch: (search: Record<string, unknown>): Search => ({
    channel: typeof search.channel === "string" ? search.channel : undefined,
    focus: typeof search.focus === "string" ? search.focus : undefined,
    view: typeof search.view === "string" ? search.view : undefined,
    tenant: typeof search.tenant === "string" ? search.tenant : undefined,
    node: typeof search.node === "string" ? search.node : undefined,
    request: typeof search.request === "string" ? search.request : undefined,
    approval: typeof search.approval === "string" ? search.approval : undefined,
    duty: typeof search.duty === "string" ? search.duty : undefined,
  }),
});
const indexRoute = createRoute({ getParentRoute: () => rootRoute, path: "/" });
const sectionRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/$section",
});
const appRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/nodes/$node/apps/$placementId",
});
const appSubPathRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/nodes/$node/apps/$placementId/$",
});
// Provider Authorization reports its outcome once in the callback redirect;
// keep it past search validation for the Provider connections section. When
// OpenRouter still holds a key Aidash does not store (a failure after it issued
// one, or the key a reconnect replaced), the redirect carries that key's
// settings page; validation warnings about the connected key are flagged.
const callbackSearch = new URLSearchParams(window.location.search);
// If the callback cannot submit, the form stays open for the person's manual report.
void finishSettingAuthorization(new URL(window.location.href))
  ?.then(() => queryClient.invalidateQueries())
  .catch(() => undefined);
const connectionOutcome = callbackSearch.get("connection");
if (connectionOutcome) {
  const url = new URL(window.location.href);
  url.searchParams.delete("connection");
  window.history.replaceState(window.history.state, "", url);
}
const providerAuthorizationOutcome = callbackSearch.get(
  "provider_authorization",
);
if (providerAuthorizationOutcome) {
  sessionStorage.setItem(
    "aidash-provider-authorization",
    providerAuthorizationOutcome,
  );
  const keySettingsUrl = callbackSearch.get("provider_key_settings_url");
  if (keySettingsUrl)
    sessionStorage.setItem(
      "aidash-provider-authorization-key-settings-url",
      keySettingsUrl,
    );
  else
    sessionStorage.removeItem("aidash-provider-authorization-key-settings-url");
  if (callbackSearch.get("provider_key_warnings") === "1")
    sessionStorage.setItem("aidash-provider-authorization-key-warnings", "1");
  else sessionStorage.removeItem("aidash-provider-authorization-key-warnings");
  const url = new URL(window.location.href);
  url.searchParams.delete("provider_authorization");
  url.searchParams.delete("provider_key_settings_url");
  url.searchParams.delete("provider_key_warnings");
  window.history.replaceState(window.history.state, "", url);
}
const router = createRouter({
  routeTree: rootRoute.addChildren([
    indexRoute,
    sectionRoute,
    appRoute,
    appSubPathRoute,
  ]),
  parseSearch: parseQuery,
  stringifySearch: stringifyQuery,
});
declare module "@tanstack/react-router" {
  interface HistoryState {
    kanbanCard?: Pick<KanbanCard, "thread_id" | "number" | "conducted">;
  }
  interface Register {
    router: typeof router;
  }
}
// Resolve the theme before the first render so the stored preference never flashes.
const initialTheme = storedThemePreference();
document.documentElement.dataset.theme =
  initialTheme === "system"
    ? window.matchMedia("(prefers-color-scheme: dark)").matches
      ? "dark"
      : "light"
    : initialTheme;
createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    <QueryClientProvider client={queryClient}>
      <TooltipProvider delayDuration={300}>
        <RouterProvider router={router} />
      </TooltipProvider>
    </QueryClientProvider>
  </React.StrictMode>,
);
