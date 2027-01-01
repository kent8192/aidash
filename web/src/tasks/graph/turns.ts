import { bisectRight, min } from "d3";
import type { JsonObject, RunActivityItem } from "../../api/types.ts";

/** One call of a model, or one turn of an External Agent. */
export type Turn = {
  id: string;
  /** Calls that a gateway pays for lie inside the turn of their Agent. */
  kind: "call" | "turn";
  from: number;
  /** `null` while it goes on. */
  until: number | null;
  /** Whether it ended without a result. */
  refused: boolean;
  label: string;
  status: string | null;
  input: number | null;
  output: number | null;
  cost: number | null;
  /** Bytes of files and Artifacts that reached the model with it. */
  bytes: number;
};
/** Anything else a Run did: a tool, a plan, something it read. */
export type Step = {
  id: string;
  kind: Exclude<
    RunActivityItem["activity_kind"],
    | "dispatch_started"
    | "dispatch_finished"
    | "acp_turn_started"
    | "acp_turn_finished"
    | "tool_update"
  >;
  from: number;
  /** `null` while a tool still works. */
  until: number | null;
  label: string;
  status: string | null;
  bytes: number;
  payload: JsonObject;
};

/** Whether a Run did it itself; a notice only reaches it. */
export const isAction = ({ kind }: Step): boolean =>
  kind !== "notice_delivered";

/** A status is free text of whoever reports it, so only its sense counts. */
const refusal =
  /reject|refus|fail|error|denied|cancel|abort|throttl|timed?_?out/i;
const success = /^(ok|done|succe|complet|finish)/i;
/** Whether an outcome is the usual one, which needs no words. */
export const wentWell = (status: string) => success.test(status);
export const wentBadly = (status: string) => refusal.test(status);

/** The last entry that passes; the wanted one is mostly near the end. */
export const last = <T>(
  list: readonly T[],
  test: (entry: T) => boolean,
): T | undefined => {
  for (let index = list.length - 1; index >= 0; index -= 1)
    if (test(list[index])) return list[index];
  return undefined;
};

/** Which call of a tool some news is about, in the words of its protocol. */
const callOf = ({ payload }: RunActivityItem): string | null => {
  const id = payload.tool_call_id ?? payload.toolCallId;
  return typeof id === "string" ? id : null;
};

/** Which call of a model a row is about. Those of one Run can overlap. */
const attemptOf = (
  kind: Turn["kind"],
  { payload }: RunActivityItem,
): string | null => {
  const id = payload?.attempt_id;
  return kind === "call" && typeof id === "string" && id.length > 0 ? id : null;
};

/**
 * Puts together what is logged as separate rows: the start and the end of a
 * call or a turn, and a tool with the news about it.
 *
 * `rows` are those of one Run. `ended` is when it left the Task; nothing goes
 * on after that.
 */
export const readActivity = (
  rows: readonly RunActivityItem[],
  ended: number | null,
): { turns: Turn[]; steps: Step[] } => {
  const turns: Turn[] = [];
  const steps: Step[] = [];
  /** What goes on without an id of its own, so there is only one of a kind. */
  const going = new Map<Turn["kind"], Turn>();
  const calls = new Map<string, Turn>();
  const tools = new Map<string, Step>();

  const begin = (kind: Turn["kind"], row: RunActivityItem) => {
    const from = Date.parse(row.started_at);
    const until = row.finished_at === null ? null : Date.parse(row.finished_at);
    const attempt = attemptOf(kind, row);
    if (attempt === null) {
      // The next one can only start when the last one is over.
      const last = going.get(kind);
      if (last) last.until = from;
    }
    const turn: Turn = {
      id: row.id,
      kind,
      from,
      until,
      refused: false,
      label: row.label,
      status: null,
      input: null,
      output: null,
      cost: null,
      bytes: 0,
    };
    report(turn, row);
    turns.push(turn);
    if (attempt !== null) calls.set(attempt, turn);
    else if (until === null) going.set(kind, turn);
    else going.delete(kind);
  };
  const finish = (kind: Turn["kind"], row: RunActivityItem) => {
    const from = Date.parse(row.started_at);
    const until = Date.parse(row.finished_at ?? row.started_at);
    const attempt = attemptOf(kind, row);
    if (attempt !== null) {
      const call = calls.get(attempt);
      if (!call) {
        begin(kind, { ...row, finished_at: new Date(until).toISOString() });
        return;
      }
      // A bill can come long after the call was over.
      call.until ??= Math.max(until, call.from);
      report(call, row);
      return;
    }
    let turn = going.get(kind);
    if (!turn) {
      // Its start may name the end already, or may not be known at all.
      turn = last(turns, (known) => known.kind === kind);
      if (!turn || turn.until === null || from >= turn.until) {
        begin(kind, { ...row, finished_at: new Date(until).toISOString() });
        return;
      }
    }
    turn.until = Math.max(until, turn.from);
    report(turn, row);
    going.delete(kind);
  };

  const start = (kind: Step["kind"], row: RunActivityItem) => {
    const step: Step = {
      id: row.id,
      kind,
      from: Date.parse(row.started_at),
      until: row.finished_at ? Date.parse(row.finished_at) : null,
      label: row.label,
      status: row.status,
      bytes: row.source_bytes_read,
      payload: row.payload,
    };
    steps.push(step);
    const call = callOf(row);
    if (call) tools.set(call, step);
  };

  for (const row of [...rows].sort((a, b) => a.sequence - b.sequence)) {
    switch (row.activity_kind) {
      case "dispatch_started":
        begin("call", row);
        break;
      case "dispatch_finished":
        finish("call", row);
        break;
      case "acp_turn_started":
        begin("turn", row);
        break;
      case "acp_turn_finished":
        finish("turn", row);
        break;
      case "tool_update": {
        const call = callOf(row);
        const step = call
          ? tools.get(call)
          : last(
              steps,
              ({ kind, label }) => kind === "tool_call" && label === row.label,
            );
        if (!step) {
          // Its beginning got lost, which is no reason to hide the call.
          start("tool_call", row);
          break;
        }
        step.status = row.status ?? step.status;
        step.bytes += row.source_bytes_read;
        // Each row only knows whether it brought texts itself. They are all
        // kept under the row that began the call.
        const has_content =
          step.payload.has_content === true || row.payload.has_content === true;
        step.payload = {
          ...step.payload,
          ...row.payload,
          ...(has_content && { has_content }),
        };
        if (row.finished_at) step.until = Date.parse(row.finished_at);
        break;
      }
      case "tool_call":
      case "plan_update":
      case "coordination_call":
      case "notice_delivered":
      case "source_read":
      case "execution_pod":
      case "environment":
        start(row.activity_kind, row);
        break;
      default:
        row.activity_kind satisfies never;
    }
  }
  for (const step of steps) step.until ??= lastOf(step, turns);
  if (ended !== null)
    for (const span of [...turns, ...steps])
      if (span.until === null || span.until > ended)
        span.until = Math.max(span.from, ended);
  return { turns, steps };
};
/** When a step was over at the latest that nobody reported as finished. */
const lastOf = (
  { kind, from }: Step,
  turns: readonly Turn[],
): number | null => {
  if (kind !== "tool_call") return from;
  // An Agent's tools end with its turn, and a model is only asked again once it
  // can read what they returned.
  const ends = turns
    .map((turn) => (turn.from > from ? turn.from : turn.until))
    .filter((end): end is number => end !== null && end > from);
  return min(ends) ?? null;
};

const report = (turn: Turn, row: RunActivityItem): void => {
  turn.status = row.status ?? turn.status;
  turn.refused = turn.status !== null && wentBadly(turn.status);
  turn.input = row.input_tokens ?? turn.input;
  turn.output = row.output_tokens ?? turn.output;
  turn.cost = row.cost_nanocredits ?? turn.cost;
  // Both rows can name the same bytes.
  turn.bytes = Math.max(turn.bytes, row.source_bytes_read);
};

/** What was used until some moment. */
export type Used = {
  calls: number;
  input: number;
  output: number;
  cost: number;
  bytes: number;
};
/** Running totals, so that any moment is found without adding up again. */
export type Tally = { times: number[]; totals: Used[] };
const nothing: Used = { calls: 0, input: 0, output: 0, cost: 0, bytes: 0 };

export const tallyOf = (
  turns: readonly Turn[],
  steps: readonly Step[],
): Tally => {
  // A gateway counts each call. What an Agent says of its turn is the same
  // use once more.
  const calls = turns.filter(({ kind }) => kind === "call");
  const counted = calls.some(({ input }) => input !== null) ? calls : turns;
  const entries = [
    ...counted
      .filter((turn) => turn.until !== null)
      .map((turn) => ({
        at: turn.until ?? turn.from,
        calls: 1,
        input: turn.input ?? 0,
        output: turn.output ?? 0,
        cost: turn.cost ?? 0,
        bytes: turn.bytes,
      })),
    ...steps
      .filter(({ bytes }) => bytes > 0)
      .map(({ from, bytes }) => ({ ...nothing, at: from, bytes })),
  ].sort((left, right) => left.at - right.at);
  const totals: Used[] = [];
  let sum = nothing;
  for (const entry of entries) {
    sum = {
      calls: sum.calls + entry.calls,
      input: sum.input + entry.input,
      output: sum.output + entry.output,
      cost: sum.cost + entry.cost,
      bytes: sum.bytes + entry.bytes,
    };
    totals.push(sum);
  }
  return { times: entries.map(({ at }) => at), totals };
};
export const usedAt = ({ times, totals }: Tally, at: number): Used => {
  return totals[bisectRight(times, at) - 1] ?? nothing;
};
export const addUsed = (all: readonly Used[]): Used => {
  return all.reduce(
    (sum, used) => ({
      calls: sum.calls + used.calls,
      input: sum.input + used.input,
      output: sum.output + used.output,
      cost: sum.cost + used.cost,
      bytes: sum.bytes + used.bytes,
    }),
    nothing,
  );
};
