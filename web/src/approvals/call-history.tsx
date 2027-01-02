import { useQuery } from "@tanstack/react-query";
import { queries } from "../api/queries";
import type { Approval } from "../api/types";
import {
  Disclosure,
  HistoryRow,
  RowList,
  StateBadge,
} from "../components/patterns";
import { formatDateTime } from "../format";
import { McpProvenance } from "../mcp/provenance";
import { useTask } from "../tasks/context";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { CallFacts, Receipts } from "./call-facts";
import { approvalWords, consentTone, operationTone } from "./copy";
import { Arguments, UnknownOutcome } from "./decision";
import { closedApprovals, isUnsettled } from "./model";

const text = localized(
  { calls: (count: number) => `External call history (${count})` },
  { calls: (count) => `外部操作の履歴（${count}）` },
);

/** The calls of this Task that people have decided about, newest first. */
export const CallHistory = () => {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const { task } = useTask();
  const approvals = useQuery(queries.approvals(workspace.id)).data ?? [];
  const calls = closedApprovals(approvals).filter(
    ({ task_id }) => task_id === task.id,
  );
  if (calls.length === 0) return null;
  return (
    <Disclosure
      summary={copy.calls(calls.length)}
      className="border-t border-border pt-4"
    >
      <RowList>
        {calls.map((approval) => (
          <CallRow key={approval.id} approval={approval} />
        ))}
      </RowList>
    </Disclosure>
  );
};

const CallRow = ({ approval }: { approval: Approval }) => {
  const words = useCopy(approvalWords);
  const { locale } = useI18n();
  const { call } = approval;
  return (
    <HistoryRow
      time={formatDateTime(approval.created_at, locale)}
      summary={
        <span className="flex min-w-0 flex-wrap items-center gap-2">
          {approval.kind === "consent" ? (
            <StateBadge tone={consentTone[approval.status]}>
              {words.consent[approval.status]}
            </StateBadge>
          ) : (
            <StateBadge tone={operationTone[approval.state]}>
              {words.operation[approval.state]}
            </StateBadge>
          )}
          <span className="min-w-0 truncate font-mono text-xs">
            {call.operation} → {call.target}
          </span>
          {approval.kind === "consent" && approval.mcp_client && (
            <McpProvenance provenance={approval.mcp_client} />
          )}
        </span>
      }
    >
      <div className="grid gap-3">
        <CallFacts approval={approval} />
        <Arguments value={approval.arguments} />
        {approval.kind === "operation" && approval.receipts.length > 0 && (
          <Receipts receipts={approval.receipts} />
        )}
        {approval.kind === "operation" && isUnsettled(approval) && (
          <UnknownOutcome approval={approval} />
        )}
      </div>
    </HistoryRow>
  );
};
