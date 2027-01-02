/** What the Runs of a Workspace did over time, and which ones look stuck. */
import type * as Api from "../../src/api/types.ts";
import {
  found,
  here,
  refuse,
  workspaceRoute as ws,
  type Call,
  type InTenant,
  type Routes,
} from "./call.ts";
import type { Shelf } from "./world.ts";

type State = "ready" | "running" | "waiting" | "stalled";
/** What happened, each at its moment. The server sorts it into periods. */
export type Measured = {
  /** Since when changes of state are recorded. */
  recordedFrom: string | null;
  /** Without an end it still lasts. */
  spells: { run: string; state: State; from: string; to?: string }[];
  replies: { run: string; at: string; ms: number }[];
  calls: { run: string; at: string; tool: string; failed: boolean }[];
  usage: {
    run: string;
    at: string;
    input: number;
    output: number;
    nanocredits: number;
    unknown?: number;
    included?: number;
  }[];
};
export const nothingMeasured = (): Measured => ({
  recordedFrom: null,
  spells: [],
  replies: [],
  calls: [],
  usage: [],
});

export const hasEnded = ({ phase }: Api.TaskRun): boolean =>
  ["completed", "retired", "stopped", "failed"].includes(phase);
const isOpen = ({ status }: Api.Task) =>
  status === "active" || status === "waiting_for_human";

/** The alerts that still hold, as this person sees them. */
export const alertsOf = (
  shelf: Shelf,
  me: string,
  { role }: Pick<InTenant, "role">,
): Api.RunAlert[] => {
  return shelf.alerts.flatMap((alert) => {
    const task = shelf.tasks.find(({ id }) => id === alert.task_id);
    const run = task?.runs.find(({ id }) => id === alert.run_id);
    if (!task || !run || hasEnded(run)) return [];
    const may_act =
      isOpen(task) && (role !== "member" || task.requester_identity_id === me);
    return [{ ...alert, task_title: task.title, may_act }];
  });
};

const MINUTE = 60_000;
const bucketMinutes = (window: number) =>
  [1, 2, 5, 10, 30, 60, 120, 360].find((width) => window / width <= 48) ?? 360;
const inside = <T extends { at: string }>(
  rows: T[],
  from: number,
  to: number,
) => rows.filter(({ at }) => Date.parse(at) >= from && Date.parse(at) < to);
/** The one with the most of something. */
const most = <T>(rows: T[], much: (row: T) => number): T | undefined =>
  rows.reduce<T | undefined>(
    (best, row) => (best && much(best) >= much(row) ? best : row),
    undefined,
  );

const monitoring = (call: Call): Api.WorkspaceMonitoring => {
  const { shelf, role } = here(call);
  const { measured } = shelf;
  const asked = Number(call.query.get("window_minutes") ?? 360);
  if (!Number.isInteger(asked)) refuse(400, "INVALID_WINDOW");
  const window_minutes = Math.min(10_080, Math.max(15, asked));
  const bucket_minutes = bucketMinutes(window_minutes);
  const width = bucket_minutes * MINUTE;
  const end = Math.ceil(call.world.now / width) * width;
  const count = Math.ceil(window_minutes / bucket_minutes);
  const starts = Array.from(
    { length: count },
    (_, at) => end - (count - at) * width,
  );
  const link = (run?: string): Api.MonitoringRunLink | null => {
    const task = shelf.tasks.find(({ runs }) =>
      runs.some(({ id }) => id === run),
    );
    if (!task || !run) return null;
    return {
      task_id: task.id,
      task_title: task.title,
      run_id: run,
      agent_id: found(task.runs.find(({ id }) => id === run)).agent_id,
    };
  };
  const period = (from: number) => ({
    bucket_start: new Date(from).toISOString(),
    bucket_end: new Date(from + width).toISOString(),
  });
  const recent = inside(measured.calls, starts[0], end);
  return {
    generated_at: new Date(call.world.now).toISOString(),
    window_minutes,
    bucket_minutes,
    transitions_recorded_from: measured.recordedFrom,
    alerts: alertsOf(shelf, call.me, { role }),
    state_series: starts.map((from) => {
      const last = Math.min(from + width, call.world.now) - 1;
      const now = measured.spells.filter(
        (spell) =>
          Date.parse(spell.from) <= last &&
          (!spell.to || Date.parse(spell.to) > last),
      );
      const of = (state: State) => now.filter((spell) => spell.state === state);
      const [focus] = [
        ...of("stalled"),
        ...of("waiting"),
        ...of("running"),
        ...of("ready"),
      ];
      return {
        ...period(from),
        ready: of("ready").length,
        running: of("running").length,
        waiting: of("waiting").length,
        stalled: of("stalled").length,
        focus_run: link(focus?.run),
      };
    }),
    reply_latency_series: starts.map((from) => {
      const replies = inside(measured.replies, from, from + width).sort(
        (left, right) => left.ms - right.ms,
      );
      const rank = (share: number) =>
        replies[Math.ceil(share * replies.length) - 1]?.ms ?? null;
      return {
        ...period(from),
        sample_count: replies.length,
        p50_ms: rank(0.5),
        p95_ms: rank(0.95),
        slowest_run: link(replies.at(-1)?.run),
      };
    }),
    tool_failures: [...new Set(recent.map(({ tool }) => tool))].map((tool) => {
      const calls = recent.filter((entry) => entry.tool === tool);
      const failed = calls.filter((entry) => entry.failed);
      return {
        tool_name: tool,
        total_calls: calls.length,
        failed_calls: failed.length,
        failure_rate: failed.length / calls.length,
        latest_failed_run: link(most(failed, ({ at }) => Date.parse(at))?.run),
      };
    }),
    usage_series: starts.map((from) => {
      const used = inside(measured.usage, from, from + width);
      const sum = (much: (row: (typeof used)[number]) => number) =>
        used.reduce((total, row) => total + much(row), 0);
      return {
        ...period(from),
        input_tokens: sum(({ input }) => input),
        output_tokens: sum(({ output }) => output),
        spent_nanocredits: sum(({ nanocredits }) => nanocredits),
        unknown_cost_calls: sum(({ unknown }) => unknown ?? 0),
        included_calls: sum(({ included }) => included ?? 0),
        top_run: link(most(used, ({ input, output }) => input + output)?.run),
      };
    }),
  };
};

export const monitoringRoutes: Routes = {
  [`GET ${ws}/monitoring`]: monitoring,
};
