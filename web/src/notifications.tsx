import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useId,
  useRef,
  useState,
  useSyncExternalStore,
  type ReactNode,
} from "react";
import { elicitationMessage } from "./collaboration/elicitation";
import {
  Bell,
  Boxes,
  CalendarX2,
  CheckCircle2,
  CircleHelp,
  ShieldCheck,
  TriangleAlert,
  X,
} from "lucide-react";
import { toast } from "sonner";
import { useQuery } from "@tanstack/react-query";
import { Toaster } from "./components/ui/sonner";
import { Button } from "./components/ui/button";
import { cn } from "./lib/utils";
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetHeader,
  SheetTitle,
} from "./components/ui/sheet";
import type { TenantState } from "./types";
import {
  useTenantAdministration,
  type TenantAdministration,
} from "./tenant-administration";
import { listTenantApps } from "./tenant-apps/api";
import { tenantAppsCopy } from "./tenant-apps/copy";
import type { TenantAppSummary } from "./tenant-apps/model";
import type { ApprovalCard } from "./generated/models";
import { ConnectionRequestActions } from "./connections/connection-actions";
import { ApiError, apiFetch } from "./transport";
import { approvalNotice } from "./approval-notice";
import { connectionAction } from "./notifications/connection";
import type { Locale } from "./ui";
import { Hint } from "./components/patterns";
import {
  NoticeStore,
  storedWatermarks,
  taskEventScope,
  type Notice,
  type NoticeEntry,
  type NoticeFrame,
  type NoticeTarget,
} from "./notifications/model";
import {
  quietCompletion,
  dutyNoticeEntries,
  type DutyNotices,
} from "./duties-model";

const copy = {
  "ja-JP": {
    notifications: "通知",
    description: "確認待ちの依頼と最近50件の重要な更新",
    pending: "確認待ち",
    recent: "最近の更新",
    empty: "通知はありません。",
    approval: "承認が必要です",
    input: "回答が必要です",
    completed: "タスクが完了しました",
    failed: "タスクが失敗しました",
    duty_stopped: "職務が止まりました",
    joined: "招待による参加",
    app: "アプリからの通知",
    app_update: "アプリの元に新しいバージョン",
    updates: (count: number) => `${count}件の更新があります`,
    view: "通知を確認",
    close: "通知を閉じる",
  },
  "en-US": {
    notifications: "Notifications",
    description: "Pending requests and the 50 most recent important updates",
    pending: "Awaiting your input",
    recent: "Recent updates",
    empty: "No notifications.",
    approval: "Approval required",
    input: "Your response is needed",
    completed: "Task completed",
    failed: "Task failed",
    duty_stopped: "Duty stopped",
    joined: "Invitation accepted",
    app: "App notice",
    app_update: "New version of an app's original",
    updates: (count: number) => `${count} updates`,
    view: "View notifications",
    close: "Dismiss notification",
  },
};
const icons = {
  approval: ShieldCheck,
  input: CircleHelp,
  completed: CheckCircle2,
  failed: TriangleAlert,
  duty_stopped: CalendarX2,
  joined: CheckCircle2,
  app: Bell,
  app_update: Boxes,
};
const iconTone = {
  approval: "text-warning",
  input: "text-warning",
  completed: "text-success",
  failed: "text-destructive",
  duty_stopped: "text-warning",
  joined: "text-success",
  app: "text-brand",
  app_update: "text-brand",
};
type AppNotificationItem = {
  id: string;
  node: string | null;
  title: string;
  body: string;
  link: string | null;
  sourceKind: string;
  createdAt: string;
  readAt: string | null;
};
async function fetchAppNotifications(): Promise<AppNotificationItem[]> {
  const payload = await apiFetch<{
    data?: { myNotifications?: AppNotificationItem[] };
    errors?: { extensions?: { code?: string } }[];
  }>("/api/app", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      query:
        "query { myNotifications(limit: 50) { id node title body link sourceKind createdAt readAt } }",
    }),
  });
  if (
    Array.isArray(payload?.errors) &&
    payload.errors.some(
      (error) =>
        error?.extensions?.code === "FORBIDDEN" ||
        error?.extensions?.code === "UNAUTHORIZED",
    )
  )
    throw new ApiError("App notification access denied", 403);
  if (payload?.errors?.length || !Array.isArray(payload?.data?.myNotifications))
    throw new Error("Unable to load App notifications");
  return payload.data.myNotifications;
}
function markAppNotificationRead(id: string) {
  void apiFetch("/api/app", {
    method: "POST",
    keepalive: true,
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      query: "mutation($id: ID!) { markNotificationRead(id: $id) }",
      variables: { id },
    }),
  }).catch(() => undefined);
}
type InvitationApprovalNotice = {
  id: string;
  identity: { display_name: string | null; verified_email: string | null };
  subject: string;
  occurred_at: string;
};
function frame(
  data: TenantState | undefined,
  node: string,
  approvals: ApprovalCard[] | undefined,
  schedules: DutyNotices | undefined,
  administration: TenantAdministration | undefined,
  joins: InvitationApprovalNotice[] | undefined,
  appNotices: AppNotificationItem[] | undefined,
  apps: TenantAppSummary[] | undefined,
  ja: boolean,
): NoticeFrame | null {
  if (!data) return null;
  const scopes = data.threads.map((thread) =>
    JSON.stringify([data.deployment.id, thread.id]),
  );
  const eventScope = taskEventScope(data.deployment.id, node);
  scopes.push(eventScope);
  scopes.push(
    ...data.human_requests.map((request) =>
      JSON.stringify([data.deployment.id, request.thread_id]),
    ),
  );
  const entries: NoticeEntry[] = data.tasks.map((task) => {
    const kind =
      task.status === "FAILED"
        ? "failed"
        : task.status === "COMPLETED"
          ? "completed"
          : null;
    return {
      key: JSON.stringify([data.deployment.id, "task", task.id]),
      scope: JSON.stringify([data.deployment.id, task.thread_id]),
      signature: `${task.revision}:${task.status}`,
      kind,
      quiet: quietCompletion(kind, task.started_by_duty),
      detail: task.title.slice(0, 180),
      threadTitle:
        data.threads.find((thread) => thread.id === task.thread_id)?.title ??
        "",
      target: {
        kind: "task",
        id: task.id,
        node: data.deployment.id,
        thread: task.thread_id,
      },
    };
  });
  for (const event of [...data.events].sort(
    (a, b) => a.sequence - b.sequence,
  )) {
    if (
      !event.thread_id ||
      !["task.updated", "task.completed"].includes(event.kind)
    )
      continue;
    const payload = event.data;
    if (!payload || typeof payload !== "object") continue;
    const object = payload as Record<string, unknown>;
    const value = (
      object.task && typeof object.task === "object" ? object.task : object
    ) as Record<string, unknown>;
    if (
      typeof value.id !== "string" ||
      typeof value.status !== "string" ||
      typeof value.title !== "string"
    )
      continue;
    const windowed = data.tasks.find((task) => task.id === value.id);
    if (
      windowed &&
      (typeof value.revision !== "number" || value.revision < windowed.revision)
    )
      continue;
    const scope = JSON.stringify([data.deployment.id, event.thread_id]);
    if (!scopes.includes(scope)) scopes.push(scope);
    const key = JSON.stringify([data.deployment.id, "task", value.id]);
    const prior = entries.findIndex((entry) => entry.key === key);
    const kind =
      value.status === "FAILED"
        ? "failed"
        : value.status === "COMPLETED"
          ? "completed"
          : null;
    const entry: NoticeEntry = {
      key,
      scope,
      eventId: event.id,
      eventScope,
      eventSequence: event.sequence,
      signature: `${value.revision}:${value.status}`,
      kind,
      quiet: quietCompletion(
        kind,
        value.started_by_duty ?? windowed?.started_by_duty,
      ),
      detail: value.title.slice(0, 180),
      threadTitle:
        data.threads.find((thread) => thread.id === event.thread_id)?.title ??
        "",
      target: {
        kind: "task",
        id: value.id,
        node: data.deployment.id,
        thread: event.thread_id,
      },
    };
    if (prior < 0) entries.push(entry);
    else entries[prior] = entry;
  }
  const requests = data.human_requests.map((request) => ({
    request,
    node: data.deployment.id,
  }));
  for (const { request, node } of requests)
    entries.push({
      key: JSON.stringify([node, "human", request.id]),
      scope: JSON.stringify([node, request.thread_id]),
      signature: request.kind,
      kind:
        request.response !== null
          ? null
          : request.kind === "APPROVAL_REQUIRED"
            ? "approval"
            : "input",
      detail: elicitationMessage(request).slice(0, 180),
      threadTitle:
        node === data.deployment.id
          ? (data.threads.find((thread) => thread.id === request.thread_id)
              ?.title ?? node)
          : node,
      target: {
        kind: "human",
        id: request.id,
        node,
        thread: request.thread_id,
      },
    });
  // Capability approvals addressed to this person. Their scope appears only
  // once the inbox has loaded, so approvals already waiting stay quiet.
  if (approvals) {
    const scope = JSON.stringify([data.deployment.id, "approvals"]);
    scopes.push(scope);
    for (const approval of approvals)
      entries.push({
        key: JSON.stringify([data.deployment.id, "approval", approval.id]),
        scope,
        signature: `${approval.revision}:${approval.state}`,
        kind: approval.state === "pending" ? "approval" : null,
        detail: approvalNotice(approval, ja).slice(0, 180),
        threadTitle: approval.agent_id ?? "",
        target: {
          kind: "approval",
          id: approval.id,
          node: data.deployment.id,
          thread: "",
        },
      });
  }
  // Stopped Duties wait in the pending section (#557). Their scope appears
  // once the list has loaded, so Duties already stopped stay quiet.
  if (schedules) {
    const stopped = dutyNoticeEntries(
      data.deployment.id,
      schedules,
      (id) => data.threads.find((thread) => thread.id === id)?.title ?? "",
      ja,
    );
    scopes.push(stopped.scope);
    entries.push(...stopped.entries);
  }
  if (joins && administration?.actions?.includes("registration.read")) {
    const scope = JSON.stringify([
      data.deployment.id,
      administration.tenant,
      "invitation-approvals",
    ]);
    scopes.push(scope);
    for (const approval of joins) {
      const person =
        approval.identity?.display_name ||
        approval.identity?.verified_email ||
        approval.subject;
      entries.push({
        key: JSON.stringify([scope, approval.id]),
        scope,
        signature: approval.id,
        kind: "joined",
        detail: ja
          ? `${person} が招待で参加しました`
          : `${person} joined through an invitation`,
        threadTitle: administration.label ?? administration.tenant,
        occurredAt: approval.occurred_at,
        target: {
          kind: "administration",
          id: approval.id,
          node: data.deployment.id,
          thread: "",
        },
      });
    }
  }
  // An update has no time of its own, so each is a scope that is read once.
  if (administration?.actions?.includes("policy.update"))
    for (const app of apps ?? []) {
      const update = app.upstream_update;
      if (!update) continue;
      const scope = JSON.stringify([
        data.deployment.id,
        administration.tenant,
        "app-update",
        app.id,
        update.app_id,
        update.latest,
      ]);
      scopes.push(scope);
      entries.push({
        key: scope,
        scope,
        signature: update.latest,
        kind: "app_update",
        detail: tenantAppsCopy[ja ? "ja-JP" : "en-US"].updateAvailable(
          update.app_id,
          update.from,
          update.latest,
        ),
        threadTitle: app.name[ja ? "ja" : "en"] || app.name.en || app.id,
        occurredAt: "1970-01-01T00:00:00Z",
        target: {
          kind: "administration",
          id: app.id,
          node: data.deployment.id,
          thread: "",
          link: "/settings?view=apps",
        },
      });
    }
  if (appNotices && data.access.kind === "subject") {
    const scope = JSON.stringify([
      data.deployment.id,
      data.access.tenant,
      data.access.subject,
      "app-notifications",
    ]);
    scopes.push(scope);
    for (const notice of appNotices) {
      entries.push({
        key: JSON.stringify([scope, notice.id]),
        scope,
        signature: notice.readAt ? `${notice.id}:read` : `${notice.id}:unread`,
        kind: "app",
        quiet: notice.readAt !== null,
        detail: notice.body.slice(0, 180),
        threadTitle: notice.title,
        occurredAt: notice.createdAt,
        target: {
          kind: "app",
          id: notice.id,
          node: notice.node ?? data.deployment.id,
          thread: "",
          link: notice.link ?? undefined,
        },
      });
    }
  }
  return {
    scopes,
    entries,
    eventWatermark: {
      scope: eventScope,
      sequence: Math.max(0, ...data.events.map((event) => event.sequence)),
    },
  };
}
const NotificationContext = createContext<{
  store: NoticeStore;
  show: () => void;
  label: string;
} | null>(null);
export function NotificationBell({ className }: { className?: string }) {
  const value = useContext(NotificationContext)!;
  const view = useSyncExternalStore(
    value.store.subscribe,
    value.store.getSnapshot,
  );
  return (
    <Button
      variant="ghost"
      size="icon"
      type="button"
      aria-label={value.label}
      onClick={value.show}
      className={cn("relative", className)}
    >
      <Bell aria-hidden strokeWidth={1.75} />
      {view.pending.length > 0 ? (
        <span className="absolute -right-0.5 -top-0.5 grid h-[15px] min-w-[15px] place-items-center rounded-sm bg-primary px-[3px] font-mono text-[10px] font-semibold leading-none text-primary-foreground ring-2 ring-rail tabular">
          {view.pending.length}
        </span>
      ) : (
        view.unread && (
          <span className="absolute right-1 top-1 size-1.5 rounded-full bg-brand-mark ring-2 ring-rail" />
        )
      )}
    </Button>
  );
}

export function NotificationProvider({
  data,
  node,
  approvals,
  schedules,
  locale,
  theme,
  onSelect,
  children,
}: {
  data: TenantState | undefined;
  /** The Node `data` was read for; empty for the whole Tenant. */
  node: string;
  /** Pending capability approvals addressed to the signed-in person. */
  approvals?: ApprovalCard[];
  /** Stopped Duties and the Tasks Duties started (#557). */
  schedules?: DutyNotices;
  locale: Locale;
  theme: "light" | "dark";
  onSelect: (target: NoticeTarget) => void;
  children: ReactNode;
}) {
  const words = copy[locale];
  const tenant = data?.access.kind === "subject" ? data.access.tenant : null;
  const administration = useTenantAdministration(tenant);
  const joins = useQuery({
    queryKey: ["invitation-approvals", tenant],
    queryFn: () =>
      apiFetch<InvitationApprovalNotice[]>(
        `/api/tenants/${encodeURIComponent(tenant!)}/invitation-approvals`,
      ),
    enabled:
      tenant !== null &&
      !administration.isError &&
      !!administration.data?.actions?.includes("registration.read"),
    refetchInterval: 60_000,
  });
  const appNotices = useQuery({
    queryKey: [
      "app-notifications",
      data?.deployment.id,
      tenant,
      data?.access.kind === "subject" ? data.access.subject : null,
    ],
    queryFn: async ({ client, queryKey }) => {
      try {
        return await fetchAppNotifications();
      } catch (error) {
        // A later outage must not restore a snapshot from before a denial.
        if (error instanceof ApiError && [401, 403, 410].includes(error.status))
          client.setQueryData(queryKey, []);
        throw error;
      }
    },
    enabled: tenant !== null,
    refetchInterval: 30_000,
    retry: false,
  });
  const apps = useQuery({
    queryKey: ["tenant-apps", "updates", tenant],
    queryFn: ({ signal }) => listTenantApps(undefined, signal),
    enabled:
      tenant !== null &&
      !administration.isError &&
      !!administration.data?.actions?.includes("policy.update"),
    refetchInterval: 10 * 60_000,
    retry: false,
  });
  const [store] = useState(
    () =>
      new NoticeStore(
        storedWatermarks(localStorage, "aidash-notice-watermarks"),
      ),
  );
  const [centerOpen, setCenterOpen] = useState(false);
  const view = useSyncExternalStore(store.subscribe, store.getSnapshot);
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const active = useRef<string[]>([]);
  const select = useRef(onSelect);
  const labels = useRef(words);
  const toastId = useId();
  useEffect(() => {
    select.current = onSelect;
    labels.current = words;
  }, [onSelect, words]);
  const show = useCallback(() => {
    store.markRead();
    setCenterOpen(true);
    toast.dismiss(toastId);
  }, [store, toastId]);
  const visit = useCallback(
    (item: Notice) => {
      const current = store.getCurrent(item.id);
      if (!current) return;
      store.markRead(current.id);
      if (current.target.kind === "app") {
        markAppNotificationRead(current.target.id);
      }
      setCenterOpen(false);
      toast.dismiss(toastId);
      select.current(current.target);
    },
    [store, toastId],
  );
  useEffect(() => {
    store.observe(
      frame(
        data,
        node,
        approvals,
        schedules,
        administration.isError ? undefined : administration.data,
        joins.isError ? undefined : joins.data,
        appNotices.data,
        apps.isError ? undefined : apps.data,
        locale === "ja-JP",
      ),
    );
    if (centerOpen) store.markRead();
    if (
      active.current.length &&
      !active.current.some((id) => {
        const item = store.getCurrent(id);
        return item && !item.quiet;
      })
    ) {
      toast.dismiss(toastId);
      active.current = [];
    }
    const delay = store.delay(Date.now());
    if (delay === undefined || timer.current !== undefined) return;
    timer.current = setTimeout(() => {
      timer.current = undefined;
      const batch = store.takeBatch(Date.now());
      if (!batch.length) return;
      active.current = batch.map((item) => item.id);
      const item = batch.length === 1 ? batch[0] : undefined;
      const Icon = item ? icons[item.kind] : Bell;
      const currentWords = labels.current;
      toast.custom(
        () => (
          <div className="flex w-[min(380px,calc(100vw-24px))] items-start gap-1 rounded-lg border border-border-strong bg-popover p-1.5 text-popover-foreground shadow-overlay">
            <Button
              variant="ghost"
              className="intent-toast-open h-auto min-w-0 flex-1 items-start justify-start gap-3 whitespace-normal px-2.5 py-2 text-left text-foreground [&_svg]:size-4"
              onClick={() => {
                if (item) visit(item);
                else show();
              }}
            >
              <Icon
                aria-hidden
                className={cn(
                  "mt-0.5",
                  item ? iconTone[item.kind] : "text-brand",
                )}
              />
              <span className="grid min-w-0 gap-0.5">
                <strong className="text-[13px] font-semibold">
                  {item
                    ? currentWords[item.kind]
                    : currentWords.updates(batch.length)}
                </strong>
                <span className="line-clamp-2 text-xs font-normal text-muted-foreground">
                  {item ? item.detail : currentWords.view}
                </span>
                {item && (
                  <small className="truncate font-mono text-[11px] font-normal text-faint">
                    {item.threadTitle}
                  </small>
                )}
              </span>
            </Button>
            <Button
              variant="ghost"
              size="icon"
              className="size-7 shrink-0"
              aria-label={currentWords.close}
              onClick={() => toast.dismiss(toastId)}
            >
              <X aria-hidden />
            </Button>
          </div>
        ),
        {
          id: toastId,
          toasterId: toastId,
          duration: 8000,
          unstyled: true,
          className: "intent-toast",
        },
      );
    }, delay);
  }, [
    data,
    node,
    approvals,
    schedules,
    administration.data,
    administration.isError,
    joins.data,
    joins.isError,
    appNotices.data,
    apps.data,
    apps.isError,
    locale,
    store,
    toastId,
    show,
    visit,
    centerOpen,
  ]);
  useEffect(
    () => () => {
      clearTimeout(timer.current);
      toast.dismiss(toastId);
    },
    [toastId],
  );
  const recent = view.recent;
  return (
    <NotificationContext value={{ store, show, label: words.notifications }}>
      {children}
      <Toaster
        id={toastId}
        theme={theme}
        visibleToasts={1}
        position="bottom-right"
        containerAriaLabel={words.notifications}
        offset={20}
        mobileOffset={12}
      />
      <Sheet
        open={centerOpen}
        onOpenChange={(open) => {
          if (open) store.markRead();
          setCenterOpen(open);
        }}
      >
        <SheetContent
          className="intent-notifications w-[min(420px,100vw)] gap-0 overflow-y-auto p-0"
          closeLabel={words.close}
        >
          <SheetHeader className="border-b border-border px-5 py-4">
            <SheetTitle>{words.notifications}</SheetTitle>
            <SheetDescription className="text-xs">
              {words.description}
            </SheetDescription>
          </SheetHeader>
          {view.pending.length === 0 && recent.length === 0 && (
            <Hint className="px-5 py-6">{words.empty}</Hint>
          )}
          {[
            { title: words.pending, items: view.pending },
            { title: words.recent, items: recent },
          ].map(
            (group) =>
              group.items.length > 0 && (
                <section
                  key={group.title}
                  className="grid gap-px border-b border-border px-3 py-3 last:border-b-0"
                >
                  <h3 className="flex items-center justify-between px-2 pb-1.5 text-[11px] font-medium text-faint">
                    {group.title}
                    <span className="font-mono tabular">
                      {group.items.length}
                    </span>
                  </h3>
                  {group.items.map((item) => {
                    const Icon = icons[item.kind];
                    const action =
                      item.target.kind === "human"
                        ? connectionAction(
                            data?.human_requests.find(
                              (request) => request.id === item.target.id,
                            ),
                            data?.access.kind === "subject"
                              ? data.access.tenant
                              : undefined,
                          )
                        : null;
                    return (
                      <div key={item.id} className="flex items-center gap-2">
                        <Button
                          variant="ghost"
                          className="intent-notification-row h-auto w-full items-start justify-start gap-3 whitespace-normal px-2 py-2 text-left text-foreground [&_svg]:size-4"
                          onClick={() => visit(item)}
                        >
                          <Icon
                            aria-hidden
                            className={cn("mt-0.5", iconTone[item.kind])}
                          />
                          <span className="grid min-w-0 gap-0.5">
                            <strong className="text-[13px] font-medium">
                              {words[item.kind]}
                            </strong>
                            <span className="line-clamp-2 text-xs font-normal text-muted-foreground">
                              {item.detail}
                            </span>
                            <small className="truncate font-mono text-[11px] font-normal text-faint">
                              {item.threadTitle}
                            </small>
                          </span>
                        </Button>
                        {action && (
                          <ConnectionRequestActions
                            action={action}
                            locale={locale}
                            canSaveTenantKey={
                              administration.data?.actions.includes(
                                "tenant.update",
                              ) === true &&
                              administration.data.actions.includes(
                                "secret.manage",
                              )
                            }
                          />
                        )}
                      </div>
                    );
                  })}
                </section>
              ),
          )}
        </SheetContent>
      </Sheet>
    </NotificationContext>
  );
}
