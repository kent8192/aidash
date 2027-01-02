import type { Approval, OperationReceipt } from "../api/types";
import { Facts, RowList, type Fact } from "../components/patterns";
import { formatDateTime } from "../format";
import { McpProvenance } from "../mcp/provenance";
import { usePeople } from "../people";
import { RunName } from "../tasks/run-name";
import { useCopy, useI18n } from "../ui";
import { approvalWords } from "./copy";

/** Everything that identifies the call, except its arguments. */
export const CallFacts = ({ approval }: { approval: Approval }) => {
  const words = useCopy(approvalWords);
  const { locale } = useI18n();
  const { nameOf } = usePeople();
  const { call } = approval;
  const facts: Fact[] = [
    [words.operationName, call.operation, true],
    [words.target, call.target, true],
    [words.destination, call.destination, true],
    [words.connection, approval.connection_name],
    [words.run, <RunName key="run" id={approval.run_id} />],
    [words.asked, formatDateTime(approval.created_at, locale), true],
  ];
  if (approval.kind === "consent" && approval.decided_by)
    facts.push([words.decidedBy, nameOf(approval.decided_by)]);
  if (approval.kind === "consent" && approval.decided_at)
    facts.push([
      words.decidedAt,
      formatDateTime(approval.decided_at, locale),
      true,
    ]);
  if (approval.kind === "consent" && approval.mcp_client)
    facts.push([
      words.decidedVia,
      <McpProvenance key="mcp" provenance={approval.mcp_client} />,
    ]);
  if (approval.kind === "operation" && approval.dispatched_at)
    facts.push([
      words.sent,
      formatDateTime(approval.dispatched_at, locale),
      true,
    ]);
  return <Facts items={facts} />;
};

/** What is known from the service about the call, oldest first. */
export const Receipts = ({ receipts }: { receipts: OperationReceipt[] }) => {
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
};
