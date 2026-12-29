import { useQuery } from "@tanstack/react-query";
import { ShieldCheck } from "lucide-react";
import { useState } from "react";
import { queries } from "../api/queries";
import type { Approval } from "../api/types";
import { Loaded } from "../components/form";
import {
  EmptyState,
  HistoryRow,
  MainColumn,
  Notice,
  RowList,
  ScreenHeader,
  Section,
  StateBadge,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { formatDateTime, formatRelative } from "../format";
import { JsonView, localized, useCopy, useI18n } from "../ui";
import { useNow } from "../use-now";
import { useWorkspace } from "../workspaces/context";
import { CallFacts, Receipts } from "./call-facts";
import { approvalWords, consentTone, operationTone } from "./copy";
import {
  closedApprovals,
  decisionOf,
  isUnsettled,
  openApprovals,
} from "./model";
import { ReviewDialog } from "./review-dialog";

const text = localized(
  {
    title: "Approvals",
    open: "Waiting for a decision",
    openBody:
      "The Requester of the Task or the Workspace's Owner answers. Other work goes on meanwhile.",
    none: "Nothing waits for a decision",
    noneBody:
      "Calls that need your consent, and calls whose outcome nobody knows, appear here.",
    review: "Review",
    closed: "Decided",
    stopped: "Dependent work stopped",
    settle: "Add a reference",
    settleBody:
      "The outcome is still unknown. A record at the service can settle it.",
  },
  {
    title: "承認",
    open: "判断待ち",
    openBody:
      "タスクの依頼者か、ワークスペースのオーナーが回答します。その間も、ほかの作業は進みます。",
    none: "判断待ちはありません",
    noneBody:
      "同意が必要な呼び出しと、結果が分からない呼び出しがここに表示されます。",
    review: "確認する",
    closed: "判断済み",
    stopped: "依存する作業を停止済み",
    settle: "参照を添える",
    settleBody: "結果はまだ不明です。サービス側の記録があれば確定できます。",
  },
);

export function ApprovalsPage() {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const approvals = useQuery(queries.approvals(workspace.id));
  const [opened, setOpened] = useState<Approval>();
  return (
    <>
      <ScreenHeader title={copy.title} />
      <MainColumn wide>
        <Loaded query={approvals}>
          {(all) => {
            const open = openApprovals(all);
            const closed = closedApprovals(all);
            return (
              <>
                <Section title={copy.open} description={copy.openBody}>
                  {open.length === 0 ? (
                    <EmptyState icon={<ShieldCheck />} title={copy.none}>
                      {copy.noneBody}
                    </EmptyState>
                  ) : (
                    <RowList>
                      {open.map((approval) => (
                        <OpenRow
                          key={approval.id}
                          approval={approval}
                          review={() => setOpened(approval)}
                        />
                      ))}
                    </RowList>
                  )}
                </Section>
                {closed.length > 0 && (
                  <Section title={copy.closed}>
                    <RowList>
                      {closed.map((approval) => (
                        <ClosedRow
                          key={approval.id}
                          approval={approval}
                          settle={() => setOpened(approval)}
                        />
                      ))}
                    </RowList>
                  </Section>
                )}
              </>
            );
          }}
        </Loaded>
      </MainColumn>
      {opened && (
        <ReviewDialog
          key={opened.id}
          opened={opened}
          close={() => setOpened(undefined)}
        />
      )}
    </>
  );
}

/** The call in one line: what it does, to what, over which Connection. */
function CallLine({ approval }: { approval: Approval }) {
  return (
    <>
      <span className="font-mono text-xs">{approval.call.operation}</span>{" "}
      <span className="text-faint">→</span>{" "}
      <span className="font-mono text-xs">{approval.call.target}</span>{" "}
      <span className="text-muted-foreground">
        · {approval.connection_label}
      </span>
    </>
  );
}

function OpenRow({
  approval,
  review,
}: {
  approval: Approval;
  review: () => void;
}) {
  const copy = useCopy(text);
  const words = useCopy(approvalWords);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const now = useNow(30_000);
  const task = useQuery(queries.tasks(workspace.id)).data?.find(
    (entry) => entry.id === approval.task_id,
  );
  const decision = decisionOf(approval);
  return (
    <div className="flex flex-wrap items-center gap-x-4 gap-y-2 px-1 py-2.5 sm:px-2">
      <div className="grid min-w-0 flex-1 basis-64 gap-0.5">
        <p className="min-w-0 text-[13px] [overflow-wrap:anywhere]">
          <CallLine approval={approval} />
        </p>
        <p className="flex flex-wrap gap-x-2 text-[11px] text-faint">
          {task && <span className="truncate">{task.title}</span>}
          <time
            dateTime={approval.created_at}
            title={formatDateTime(approval.created_at, locale)}
          >
            {formatRelative(approval.created_at, now, locale)}
          </time>
        </p>
      </div>
      {decision && (
        <StateBadge tone="warning">{words.decision[decision]}</StateBadge>
      )}
      <Button
        type="button"
        size="sm"
        aria-label={`${copy.review}: ${approval.call.operation} → ${approval.call.target}`}
        onClick={review}
      >
        {copy.review}
      </Button>
    </div>
  );
}

function ClosedRow({
  approval,
  settle,
}: {
  approval: Approval;
  settle: () => void;
}) {
  const copy = useCopy(text);
  const words = useCopy(approvalWords);
  const { locale } = useI18n();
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
          <span className="min-w-0 truncate">
            <CallLine approval={approval} />
          </span>
        </span>
      }
    >
      <div className="grid gap-3">
        {isUnsettled(approval) && (
          <Notice tone="warning">
            <p>
              {copy.stopped}. {copy.settleBody}
            </p>
            <Button
              type="button"
              variant="outline"
              size="sm"
              className="mt-2"
              onClick={settle}
            >
              {copy.settle}
            </Button>
          </Notice>
        )}
        <CallFacts approval={approval} />
        <JsonView value={approval.arguments} />
        {approval.kind === "operation" && approval.receipts.length > 0 && (
          <Receipts receipts={approval.receipts} />
        )}
      </div>
    </HistoryRow>
  );
}
