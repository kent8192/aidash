import type { StreamEvent } from "../api/event-stream.ts";
import type {
  ConfiguratorActionCard,
  ConfiguratorDiff,
  ConfiguratorMessage,
  ConfiguratorToolCall,
} from "../api/types.ts";
import { isJsonObject, parseJson } from "../json.ts";
import { isAsked } from "./model.ts";

/** A tool that has not answered yet. */
type RunningCall = Pick<
  ConfiguratorToolCall,
  "id" | "name" | "arguments" | "started_at"
> & { status: "running" };
export type ShownCall = ConfiguratorToolCall | RunningCall;
/** What the stream shows of a message, whether it is stored or still grows. */
export type ShownMessage = Pick<
  ConfiguratorMessage,
  "id" | "author_kind" | "author_id" | "body" | "diffs" | "action_cards"
> & { tool_calls: ShownCall[] };

/** What a turn says while it runs, one thing at a time. */
type TurnEvent =
  | { event: "tool_start"; data: Omit<RunningCall, "status"> }
  | {
      event: "tool_end";
      data: Pick<
        ConfiguratorToolCall,
        "id" | "status" | "result" | "finished_at"
      >;
    }
  | { event: "delta"; data: { text: string } }
  | { event: "diff"; data: ConfiguratorDiff }
  | { event: "action_card"; data: ConfiguratorActionCard }
  /** The answer as the session keeps it. It ends the turn. */
  | { event: "message"; data: ConfiguratorMessage };

const events = [
  "tool_start",
  "tool_end",
  "delta",
  "diff",
  "action_card",
  "message",
] as const satisfies readonly TurnEvent["event"][];

/** One event of the stream; `null` for one that this version does not know. */
export const turnEvent = ({ event, data }: StreamEvent): TurnEvent | null => {
  const value = parseJson(data);
  return events.some((known) => known === event) && isJsonObject(value)
    ? // The fields are the server's word, as in every other answer of its API.
      ({ event, data: value } as unknown as TurnEvent)
    : null;
};

/** What a running turn has told so far. */
export type LiveTurn = {
  /** `null` for a turn that goes on after an approval. */
  prompt: string | null;
  /** The newest message there was when the prompt went out. */
  after: number;
  message: ShownMessage;
  /** Whether the answer is whole, rather than cut off. */
  complete: boolean;
};
export const beginTurn = (prompt: string | null, after: number): LiveTurn => {
  return {
    prompt,
    after,
    message: {
      id: "live",
      author_kind: "configurator",
      author_id: null,
      body: "",
      tool_calls: [],
      diffs: [],
      action_cards: [],
    },
    complete: false,
  };
};
export const continueTurn = (
  turn: LiveTurn,
  { event, data }: TurnEvent,
): LiveTurn => {
  const { message } = turn;
  const grown = (parts: Partial<ShownMessage>): LiveTurn => ({
    ...turn,
    message: { ...message, ...parts },
  });
  switch (event) {
    case "tool_start":
      return grown({
        tool_calls: [...message.tool_calls, { ...data, status: "running" }],
      });
    case "tool_end":
      return grown({
        tool_calls: message.tool_calls.map((call) =>
          call.id === data.id ? { ...call, ...data } : call,
        ),
      });
    case "delta":
      return grown({ body: message.body + data.text });
    case "diff":
      return grown({ diffs: [...message.diffs, data] });
    case "action_card":
      return grown({ action_cards: [...message.action_cards, data] });
    case "message":
      return { ...turn, message: data, complete: true };
  }
};

/** Whether the session keeps the answer to a prompt sent after `sequence`. */
export const hasAnswerAfter = (
  messages: readonly ConfiguratorMessage[],
  sequence: number,
): boolean => {
  return messages.some(
    (message) => !isAsked(message) && message.sequence > sequence,
  );
};
/** The items that the newest turn wrote, for the screen beside the session. */
export const changedItems = (
  messages: readonly ConfiguratorMessage[],
  live: LiveTurn | null,
): ReadonlySet<string> => {
  // An approval goes on with the same request.
  const asked = messages.reduce(
    (last, { author_kind }, at) => (author_kind === "person" ? at : last),
    -1,
  );
  const newest: { diffs: ConfiguratorDiff[] }[] =
    live && !hasAnswerAfter(messages, live.after)
      ? [live.message]
      : messages.slice(asked + 1);
  return new Set(
    newest
      .flatMap(({ diffs }) => diffs)
      .flatMap(({ change, target_id }) =>
        change !== "removed" && target_id !== null ? [target_id] : [],
      ),
  );
};
