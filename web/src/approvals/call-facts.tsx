import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { queries } from "../api/queries";
import type { Approval, OperationReceipt } from "../api/types";
import { Facts, RowList, type Fact } from "../components/patterns";
import { formatDateTime, shortId } from "../format";
import { usePeople } from "../people";
import { useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { approvalWords } from "./copy";

/** Everything that identifies the call, except its arguments. */
export function CallFacts({ approval }: { approval: Approval }) {
  const words = useCopy(approvalWords);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const task = useQuery(queries.tasks(workspace.id)).data?.find(
    (entry) => entry.id === approval.task_id,
  );
  const { call } = approval;
  const facts: Fact[] = [
    [words.connection, approval.connection_label],
    [words.destination, call.destination, true],
    [words.operationName, call.operation, true],
    [words.target, call.target, true],
    [words.digest, call.arguments_sha256, true],
    [
      words.task,
      <Link
        key="task"
        to="/w/$ws/tasks/$task"
        params={{ ws: workspace.id, task: approval.task_id }}
        className="text-brand underline underline-offset-2"
      >
        {task?.title ?? shortId(approval.task_id)}
      </Link>,
    ],
    [
      words.run,
      <Link
        key="run"
        to="/w/$ws/tasks/$task"
        params={{ ws: workspace.id, task: approval.task_id }}
        search={{ view: "runs" }}
        className="underline underline-offset-2"
      >
        {shortId(approval.run_id)}
      </Link>,
      true,
    ],
    [words.asked, formatDateTime(approval.created_at, locale), true],
  ];
  if (approval.kind === "operation" && approval.dispatched_at)
    facts.push([
      words.sent,
      formatDateTime(approval.dispatched_at, locale),
      true,
    ]);
  return <Facts items={facts} />;
}

/** What is known from the service about the call, oldest first. */
export function Receipts({ receipts }: { receipts: OperationReceipt[] }) {
  const words = useCopy(approvalWords);
  const { locale } = useI18n();
  const { nameOf } = usePeople();
  return (
    <RowList>
      {receipts.map((receipt, index) => (
        <div key={index} className="grid gap-0.5 py-2 text-xs">
          <span className="flex flex-wrap gap-x-2">
            <span>
              {words.receiptSource[receipt.source]}:{" "}
              {words.receiptOutcome[receipt.outcome]}
            </span>
            <span className="text-faint">
              {receipt.supplied_by && `${nameOf(receipt.supplied_by)} · `}
              {formatDateTime(receipt.recorded_at, locale)}
            </span>
          </span>
          <span className="font-mono text-muted-foreground [overflow-wrap:anywhere]">
            {receipt.reference}
          </span>
        </div>
      ))}
    </RowList>
  );
}
