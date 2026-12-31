import { useQuery } from "@tanstack/react-query";
import { queries } from "../api/queries";
import { useWorkspace } from "../workspaces/context";
import { cardsOf, neededReads, type Card, type Reads } from "./attention-model";
import { useTask } from "./context";

/** What the open Task waits for a person to settle. */
export const useAttention = (): {
  cards: Card[];
  /** Whether the list is whole, and not just what has arrived so far. */
  complete: boolean;
  /** Asks again for what could not be read; `null` when nothing failed. */
  retry: (() => void) | null;
} => {
  const { workspace } = useWorkspace();
  const { task, open } = useTask();
  const approvals = useQuery(queries.approvals(workspace.id));
  // A question can stay open while the judge takes up another submission.
  const candidates = useQuery({
    ...queries.candidates(workspace.id, task.id, open),
    enabled: open,
  });
  const needed = neededReads(task, candidates.data);
  const judgments = useQuery({
    ...queries.judgments(workspace.id, task.id, open),
    enabled: needed.judgments,
  });
  const messages = useQuery({
    ...queries.messages(workspace.id, task.id, open),
    enabled: needed.messages,
  });
  const reads = { approvals, candidates, judgments, messages };
  const wanted = (Object.keys(reads) as (keyof Reads)[])
    .filter((name) => needed[name])
    .map((name) => reads[name]);
  const failed = wanted.filter(
    ({ data, isError }) => isError && data === undefined,
  );
  return {
    cards: cardsOf(task, {
      approvals: approvals.data,
      candidates: candidates.data,
      judgments: judgments.data,
      messages: messages.data,
    }),
    complete: wanted.every(({ data }) => data !== undefined),
    retry:
      failed.length > 0
        ? () => {
            for (const read of failed) void read.refetch();
          }
        : null,
  };
};
