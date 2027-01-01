import { formatDuration } from "../../format";
import { useCopy, useI18n } from "../../ui";
import { useDependency } from "../coordination";
import { useTask } from "../context";
import { taskWords } from "../copy";
import type { Axis } from "./axis";
import { alone } from "./cast";
import { graphCopy } from "./copy";
import type { LaneRow } from "./lanes";
import { lookOf } from "./look";
import {
  claimAt,
  heldAt,
  isPending,
  joinedBy,
  presentAt,
  turnAt,
} from "./moment";
import type { Story, StoryNode } from "./story";
import { last } from "./turns";
import { workOf as nameOfWork, type Words } from "./words";

/** What a line has to say about one of its moments. */
export const useLaneTip = (story: Story, words: Words, axis: Axis) => {
  const copy = useCopy(graphCopy);
  const task = useCopy(taskWords);
  const describe = useDependency();
  const { locale } = useI18n();
  const { runName, agentName } = useTask();
  const stateOf = (node: StoryNode, at: number) => {
    const figure = alone(node);
    return node.born > at
      ? words.later
      : words.state(figure, lookOf(figure, at, story), at);
  };
  return (
    row: LaneRow,
    at: number,
  ): { time: string; title: string; lines: string[] } => {
    const says = (title: string, ...lines: string[]) => {
      const fold = axis.folds.find(
        ({ from, until }) => from < at && at < until,
      );
      return {
        time: words.clock(at),
        title,
        lines: [
          ...lines,
          fold
            ? copy.waited(formatDuration(fold.until - fold.from, locale))
            : "",
        ].filter(Boolean),
      };
    };
    switch (row.kind) {
      case "presence": {
        const { present, busy } = presentAt(story, at);
        return says(copy.present, copy.busy(busy, present));
      }
      case "runs":
      case "agent": {
        const { present, busy } = presentAt({ runs: row.nodes }, at);
        return says(
          row.kind === "agent"
            ? agentName(row.agent)
            : copy.agentsGroup(present, joinedBy(row.nodes, at).length),
          copy.busy(busy, present),
        );
      }
      case "people": {
        const ask = last(
          row.asks,
          (node) => node.born <= at && isPending(node, at),
        );
        if (!ask) return says(copy.people);
        return ask.kind === "question"
          ? says(copy.question, ask.text)
          : says(copy.consent, ask.approvals[0].call.operation);
      }
      case "run": {
        const turn = turnAt(row.node, at);
        const peer = row.node.waits.find(
          (wait) =>
            wait.peer &&
            wait.from <= at &&
            (wait.until === null || at < wait.until),
        )?.peer;
        const dependencies = peer && describe(peer);
        const event = last(
          row.events,
          (event) =>
            event.at <= at && Math.abs(axis.x(at) - axis.x(event.at)) <= 6,
        );
        return says(
          runName(row.id),
          stateOf(row.node, at),
          event ? words.title(event) : "",
          ...(dependencies
            ? [
                ...dependencies.conditions.map((c) => c.name),
                dependencies.deadline,
              ]
            : []),
          turn ? words.turn(turn, story.until) : "",
          turn?.refused ? words.result(turn.status) : "",
        );
      }
      case "claim": {
        const { state, grant } = claimAt(row.node, at);
        return says(
          nameOfWork(row.node.claim),
          stateOf(row.node, at),
          state === "held" && row.node.born <= at ? runName(grant.holder) : "",
        );
      }
      case "claims":
        return says(copy.claims, copy.held(heldAt(row.nodes, at).length));
      case "judge": {
        const judgment = row.judgments.find(
          ({ started_at, settled_at }) =>
            Date.parse(started_at) <= at &&
            (settled_at === null || at <= Date.parse(settled_at)),
        );
        const ended = story.events.find(
          ({ id }) => judgment && id === `judged:${judgment.id}`,
        );
        return says(
          task.judge,
          ended
            ? words.title(ended)
            : judgment
              ? copy.judging(judgment.number)
              : "",
        );
      }
    }
  };
};
