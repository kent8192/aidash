import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, expect, test, vi } from "vitest";
import {
  agent,
  agentId,
  detail,
  firstRun,
  member,
  message,
  minutes,
  owner,
  run,
  secondRun,
  sharedId,
  taskId,
  tenantAs,
  thirdRun,
  uuid,
  workspaceAs,
} from "../../tests/workspace-data";
import type {
  Message,
  RunAlert,
  TaskDetail,
  TaskNoticeItem,
  WorkspaceMonitoring,
} from "../api/types";
import { MonitoringPage } from "../monitoring/monitoring-page";
import { TenantContext } from "../tenants/context";
import { LocaleContext, type Locale } from "../ui";
import { WorkspaceProvider } from "../workspaces/context";
import { TaskContext } from "./context";
import { ConversationView } from "./conversation";
import { castOf } from "./graph/cast";
import { Details } from "./graph/details";
import { tell } from "./graph/story";
import { useWords } from "./graph/words";
import { BaseImageField } from "../agents/base-image";
import { newTask } from "./model";
import { RunsView } from "./runs";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  Reflect.deleteProperty(HTMLElement.prototype, "scrollIntoView");
});

const mount = async (
  view: ReactNode,
  {
    task = detail(),
    requester = false,
    locale = "en-US",
    monitoring,
    messages = [],
  }: {
    task?: TaskDetail;
    requester?: boolean;
    locale?: Locale;
    monitoring?: WorkspaceMonitoring;
    messages?: Message[];
  } = {},
) => {
  const posted: unknown[] = [];
  vi.stubGlobal("scrollTo", vi.fn());
  vi.stubGlobal("fetch", async (path: string, options: RequestInit) => {
    if (path === `/api/workspaces/${sharedId}/tasks/${taskId}/messages`) {
      if (options.method === "POST") {
        posted.push(JSON.parse(String(options.body)));
        return Response.json(message());
      }
      return Response.json(messages);
    }
    if (path.includes("/monitoring?")) return Response.json(monitoring);
    if (path.endsWith("/agents")) return Response.json([agent()]);
    return Response.json([]);
  });
  Object.defineProperty(HTMLElement.prototype, "scrollIntoView", {
    configurable: true,
    value: vi.fn(),
  });
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const tenant = tenantAs("member");
  const workspace = workspaceAs("member");
  const root = createRootRoute({ component: () => <>{view}</> });
  const router = createRouter({
    routeTree: root,
    history: createMemoryHistory({ initialEntries: ["/"] }),
  });
  await router.load();
  render(
    <QueryClientProvider client={client}>
      <LocaleContext value={locale}>
        <TenantContext
          value={{
            tenant,
            tenants: [tenant],
            workspace,
            workspaces: [workspace],
            identity: requester ? owner : member,
            administers: false,
          }}
        >
          <WorkspaceProvider workspace={workspace}>
            <TaskContext
              value={{
                task,
                open: true,
                requester,
                runName: () => "Reader",
                agentName: () => "Reader",
                engineOf: () => null,
                personName: () => "Aki",
                mentionName: (id) => (id === firstRun ? "Reader" : null),
                artifacts: [],
                showArtifact: vi.fn(),
                reviseGoal: vi.fn(),
              }}
            >
              <RouterProvider router={router} />
            </TaskContext>
          </WorkspaceProvider>
        </TenantContext>
      </LocaleContext>
    </QueryClientProvider>,
  );
  return posted;
};
const change = (name: string, value: string) =>
  fireEvent.change(screen.getByLabelText(name), { target: { value } });
const pick = (id: string) => {
  const input = screen.getByRole("textbox", { name: "Message" });
  fireEvent.focus(input);
  change("Message", "@");
  fireEvent.click(
    screen.getByRole("option", { name: new RegExp(id.slice(-8)) }),
  );
};
const send = () => screen.getByRole("button", { name: "Send" });

test("the picker binds the second of two Readers, keeps pasted text inert and resets the chips on success", async () => {
  const task = detail({
    runs: [
      run(),
      run({
        id: secondRun,
        phase: "waiting_for_operation",
        wait_reason: "peer",
      }),
      run({ id: thirdRun, phase: "retired" }),
    ],
  });
  const posted = await mount(<ConversationView active />, { task });
  fireEvent.focus(screen.getByLabelText("Message"));
  change("Message", "@");
  expect(screen.queryByRole("option", { name: /00000033/ })).toBeNull();
  fireEvent.click(
    screen.getByRole("option", { name: /Reader.*00000032.*Waiting/ }),
  );
  const body = `Quoted "@${firstRun}"`;
  change("Message", body);
  change("Priority", "high");
  fireEvent.click(send());
  await waitFor(() =>
    expect(posted).toEqual([
      { body, recipient_run_ids: [secondRun], priority: "high" },
    ]),
  );
  await waitFor(() =>
    expect(
      screen.queryByRole("button", { name: /Remove recipient/ }),
    ).toBeNull(),
  );
  change("Message", `@${firstRun} @Reader`);
  fireEvent.click(send());
  await waitFor(() =>
    expect(posted[1]).toEqual({
      body: `@${firstRun} @Reader`,
      board_kind: "announcement",
    }),
  );
});

test("a quoted ID stays literal in a post and reply preview, and an urgent reply must target its author", async () => {
  const body = `Quoted "@${firstRun}"`;
  const original = message({
    from: secondRun,
    body,
    recipient_run_ids: [],
    task_seq: 10,
  });
  const posted = await mount(<ConversationView active />, {
    messages: [original],
  });
  expect(await screen.findByText(body)).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Reply to Reader" }));
  expect(screen.getByText(/Replying to Reader/).textContent).toContain(body);
  change("Priority", "urgent");
  change("Reason for urgency", "New evidence");
  pick(firstRun);
  change("Message", "Please review");
  expect(send().hasAttribute("disabled")).toBe(true);
  fireEvent.click(
    screen.getByRole("button", { name: /Remove recipient Reader.*00000031/ }),
  );
  pick(secondRun);
  change("Message", "Please review");
  fireEvent.click(send());
  await waitFor(() =>
    expect(posted).toEqual([
      {
        body: "Please review",
        reply_to_id: original.id,
        recipient_run_ids: [secondRun],
        priority: "urgent",
        reason: "New evidence",
      },
    ]),
  );
});

test("urgent delivery requires a reason and just one chosen Run for a non-Requester", async () => {
  const posted = await mount(<ConversationView active />);
  change("Message", "Wait");
  change("Priority", "urgent");
  change("Reason for urgency", "  Duplicate work  ");
  expect(send().hasAttribute("disabled")).toBe(true);
  fireEvent.keyDown(screen.getByLabelText("Message"), { key: "Enter" });
  pick(firstRun);
  pick(secondRun);
  change("Message", "Wait");
  expect(send().hasAttribute("disabled")).toBe(true);
  fireEvent.click(
    screen.getByRole("button", { name: /Remove recipient Reader.*00000031/ }),
  );
  change("Reason for urgency", "  ");
  expect(send().hasAttribute("disabled")).toBe(true);
  change("Reason for urgency", "  Duplicate work  ");
  fireEvent.click(send());
  await waitFor(() =>
    expect(posted).toEqual([
      {
        body: "Wait",
        recipient_run_ids: [secondRun],
        priority: "urgent",
        reason: "Duplicate work",
      },
    ]),
  );
});

test("the Requester can broadcast urgently without expanding the recipient list", async () => {
  const posted = await mount(<ConversationView active />, { requester: true });
  change("Message", "Stop editing");
  change("Priority", "urgent");
  expect(
    screen.getByText("Urgent message to all Participants").getAttribute("role"),
  ).toBe("status");
  change("Reason for urgency", "Input changed");
  fireEvent.click(send());
  await waitFor(() =>
    expect(posted).toEqual([
      {
        body: "Stop editing",
        board_kind: "announcement",
        recipient_run_ids: [],
        priority: "urgent",
        reason: "Input changed",
      },
    ]),
  );
});

const notice: TaskNoticeItem = {
  id: uuid(701),
  run_id: firstRun,
  message_id: uuid(100),
  kind: "mention",
  priority: "urgent",
  delivery_state: "pending",
  created_at: minutes(-1),
  presented_at: null,
};
test("Runs show dependencies, distinct delivery outcomes and an original link without copying content", async () => {
  const task = detail({
    runs: [
      run({
        phase: "waiting_for_operation",
        wait_reason: "peer",
        wait_detail: "peer_wait",
        peer_wait: {
          registered_at: minutes(-3),
          registered_at_task_seq: 14,
          deadline_at: minutes(2),
          any_of: [
            { kind: "message_from", run_id: secondRun },
            { kind: "reply", message_id: uuid(101) },
            { kind: "artifact", artifact_id: uuid(311), minimum_version: 3 },
            { kind: "claim_released", claim_id: uuid(99), claim_generation: 7 },
            { kind: "mention" },
            { kind: "elapsed", seconds: 30 },
          ],
          impossible: [
            {
              condition: { kind: "message_from", run_id: secondRun },
              reason: "run_unavailable",
            },
          ],
        },
      }),
    ],
    notices: [
      notice,
      {
        ...notice,
        id: uuid(702),
        delivery_state: "presented",
        presented_at: minutes(0),
        interrupted_at: minutes(-0.5),
      },
      {
        ...notice,
        id: uuid(703),
        delivery_state: "downgraded",
        priority: "high",
      },
    ],
  });
  await mount(<RunsView thread={null} beside showThread={vi.fn()} />, { task });
  const card = screen.getByRole("article");
  for (const label of [
    "Peer Wait",
    "Reader · 00000032",
    "Run unavailable",
    "Reply to message",
    "≥ v3",
    "Work Claim 00000099 #7",
    "A direct mention",
    "After 30 seconds",
    "Deadline",
    "Pending",
    "Presented",
    "Downgraded",
    "Inference interrupted",
  ])
    expect(card.textContent).toContain(label);
  const notices = within(screen.getByRole("region", { name: "Notices" }));
  expect(
    notices
      .getAllByRole("link", { name: "Open original message" })[0]
      .getAttribute("href"),
  ).toContain(`?message=${uuid(100)}`);
  expect(card.textContent).not.toContain(message().body);
});

test("Graph replay opens the original from an interruption without exposing a later presentation", async () => {
  const story = tell({
    task: detail(),
    messages: [
      message({
        id: uuid(100),
        body: "Original body only",
        recipient_run_ids: [firstRun],
      }),
    ],
    notices: [
      {
        ...notice,
        interrupted_at: minutes(-0.5),
        presented_at: minutes(0),
        delivery_state: "presented",
      },
    ],
    approvals: [],
    activities: [],
    candidates: [],
    artifacts: [],
    claims: [],
    judgments: [],
  });
  const event = story.events.find((e) => e.verb === "interrupted");
  if (!event) throw new Error("No interruption in replay");
  const Replay = () => (
    <Details
      picked={{ event }}
      story={story}
      at={event.at}
      live={false}
      cast={castOf(story)}
      words={useWords(story)}
      close={vi.fn()}
      pick={vi.fn()}
      goTo={vi.fn()}
    />
  );
  await mount(<Replay />);
  expect(
    screen.getByRole("heading", { name: /Inference interrupted/ }),
  ).toBeTruthy();
  expect(screen.getByText("Pending")).toBeTruthy();
  expect(screen.queryByText("Presented")).toBeNull();
  expect(screen.queryByText("Original body only")).toBeNull();
  expect(
    screen
      .getByRole("link", { name: "Open original message" })
      .getAttribute("href"),
  ).toContain(`?message=${uuid(100)}`);
});

const blocked: RunAlert = {
  id: uuid(600),
  kind: "notice_delivery_blocked",
  task_id: taskId,
  task_title: "Research",
  run_id: firstRun,
  role_kind: "participant",
  agent_id: agentId,
  agent_version: "1",
  engine_kind: "internal_model",
  started_at: minutes(-9),
  detected_at: minutes(-4),
  subject: null,
  streak_count: null,
  summary: "",
  acknowledged: false,
  may_act: false,
};
test.each([
  [
    "en-US",
    "Notice delivery blocked",
    "preventing this Run",
    "Peer Wait",
    "Inference interruptions",
    "Runs in Peer Wait",
  ],
  [
    "ja-JP",
    "通知の提示が遅延",
    "作業を進められません",
    "他の参加者を待機中",
    "推論の中断",
    "他の参加者を待機中の Run",
  ],
] as const)(
  "Monitoring explains delays and shows the measured latency and wait counts in %s",
  async (locale, title, explanation, peer, interruptions, waiting) => {
    await mount(<MonitoringPage />, {
      locale,
      monitoring: {
        environments: [
          {
            run: {
              task_id: taskId,
              task_title: "Checkpoint example",
              run_id: firstRun,
              agent_id: agentId,
            },
            base_image: {
              name: "ghcr.io/aidash/base",
              digest:
                "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            },
            pod: {
              state: "running",
              pod_generation: 2,
              replacements: 1,
            },
            os_packages: {
              installed: 1,
              upgraded: 0,
              removed: 0,
              last_changed_at: minutes(-5),
              recent: [
                {
                  change: "installed",
                  manager: "dpkg",
                  name: "curl",
                  version: "8.5.0",
                  at: minutes(-5),
                },
              ],
            },
            temporary_disk: {
              used_bytes: 16384,
              root_bytes: 4096,
              limit_bytes: 1048576,
              measured_at: minutes(-4),
            },
            storage: {
              used_bytes: 8192,
              quota_bytes: 1073741824,
            },
            checkpoint: {
              saved_at: minutes(-8),
              bytes: 16384,
              archive_bytes: 8192,
              purpose: "periodic",
            },
            save: {
              state: "unsaved",
              since: minutes(-3),
              reason: "storage",
              unsaved_since: minutes(-3),
            },
            recovery: {
              status: "previous",
              at: minutes(-10),
              gap: true,
              rebuild_needed: true,
            },
          },
          {
            run: {
              task_id: taskId,
              task_title: "Deferred periodic example",
              run_id: secondRun,
              agent_id: agentId,
            },
            pod: {
              state: "running",
              pod_generation: 1,
              replacements: 0,
            },
            os_packages: {
              installed: 0,
              upgraded: 0,
              removed: 0,
              recent: [],
            },
            storage: {
              used_bytes: 4096,
              quota_bytes: 1073741824,
            },
            checkpoint: {
              saved_at: minutes(-12),
              bytes: 8192,
              archive_bytes: 4096,
              purpose: "periodic",
            },
            save: {
              state: "saved",
              unsaved_since: minutes(-2),
            },
            recovery: {
              status: "none",
              gap: false,
              rebuild_needed: false,
            },
          },
        ],
        generated_at: minutes(0),
        window_minutes: 360,
        bucket_minutes: 10,
        transitions_recorded_from: null,
        alerts: [
          blocked,
          {
            ...blocked,
            id: uuid(601),
            kind: "waiting_overdue",
            subject: "peer_wait",
          },
        ],
        state_series: [],
        reply_latency_series: [],
        usage_series: [],
        tool_failures: [],
        notice_delivery: {
          p50_ms: null,
          p95_ms: 243,
          interruptions: 5,
          downgraded: 2,
          deferred: 1,
          peer_waiting_runs: 7,
        },
      },
    });
    expect(
      await screen.findByRole("link", { name: new RegExp(title) }),
    ).toBeTruthy();
    const checkpoint = screen.getByRole("link", { name: /Checkpoint example/ });
    expect(checkpoint.textContent).toContain("ghcr.io/aidash/base");
    expect(checkpoint.textContent).toContain(
      locale === "ja-JP" ? "一つ前から復旧" : "Restored previous",
    );
    expect(checkpoint.textContent).toContain(
      locale === "ja-JP" ? "未保存の変更が欠落" : "Unsaved changes lost",
    );
    expect(
      screen.getByText(
        locale === "ja-JP" ? /未保存の変更があります/ : /Unsaved changes:/,
      ),
    ).toBeTruthy();
    expect(
      screen.getByText(
        locale === "ja-JP"
          ? /時間内にストレージへ保存/
          : /could not be saved to storage/,
      ),
    ).toBeTruthy();
    expect(screen.getByText(/\+1 \/ ~0 \/ -0/)).toBeTruthy();
    expect(screen.getByText(new RegExp(explanation))).toBeTruthy();
    expect(screen.getAllByRole("article")[1].textContent).toContain(peer);
    for (const [label, value] of [
      ["p50", "—"],
      ["p95", "243 ms"],
      [interruptions, "5"],
      [waiting, "7"],
    ])
      expect(screen.getByText(label).nextElementSibling?.textContent).toBe(
        value,
      );
  },
);

test("a task inherits its agents' images unless the creator selects an override", async () => {
  await mount(
    <form aria-label="Task">
      <BaseImageField override />
    </form>,
  );
  const form = screen.getByRole<HTMLFormElement>("form", { name: "Task" });
  const request = () =>
    newTask(new FormData(form), { input_file_ids: [], agents: [] });
  expect(request()).not.toHaveProperty("base_image");
  const picker = screen.getByRole("combobox");
  fireEvent.change(picker, { target: { value: "office" } });
  expect(request().base_image).toBe("office");
  fireEvent.change(picker, { target: { value: "base" } });
  expect(request().base_image).toBe("base");
});
