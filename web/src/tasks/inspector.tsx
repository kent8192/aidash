import { useQuery } from "@tanstack/react-query";
import { Target } from "lucide-react";
import { queries } from "../api/queries";
import { Loaded } from "../components/form";
import {
  Disclosure,
  Facts,
  Hint,
  InspectorSection,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { formatDateTime } from "../format";
import { McpProvenance } from "../mcp/provenance";
import { localized, useCopy, useI18n } from "../ui";
import { SpendingFacts } from "../usage/spending-facts";
import { useWorkspace } from "../workspaces/context";
import { useTask } from "./context";
import { currentGoal, isWorking, mayReviseGoal } from "./model";
import { OutcomesSection } from "./outcomes";

const text = localized(
  {
    goal: "Goal",
    revision: (revision: number) => `Rev ${revision}`,
    revise: "Revise Goal",
    agreed: (name: string, time: string) => `Approved by ${name} · ${time}`,
    earlier: "Revision history",
    requesterOnly: "Only the Task Requester can revise the Goal.",
    spending: "Usage",
    unused: "No usage recorded yet.",
    participation: "Runs & limits",
    working: "Active Runs",
    started: "Initial Participants",
    concurrency: "Max concurrency",
    judgments: "Judgment attempts",
    reviews: "Review rounds",
    judgmentsHelp:
      "Every initiated judgment counts toward the limit, including discarded verdicts. Reaching the cap pauses for Requester input.",
  },
  {
    goal: "ゴール",
    revision: (revision) => `v${revision}`,
    revise: "ゴールを改訂",
    agreed: (name, time) => `承認者: ${name}（${time}）`,
    earlier: "改訂履歴",
    requesterOnly: "ゴールを改訂できるのはタスクの依頼者のみです。",
    spending: "利用状況",
    unused: "まだ利用は記録されていません。",
    participation: "実行数と各種上限",
    working: "稼働中の Run",
    started: "開始時の参加者数",
    concurrency: "最大同時実行数",
    judgments: "判定試行回数",
    reviews: "見直しラウンド数",
    judgmentsHelp:
      "開始された判定は破棄分を含めすべて回数に計上されます。上限に達すると依頼者へ確認を求めます。",
  },
);

/** What the Task is for, what it produced and what it used up. */
export const TaskInspector = () => {
  return (
    <>
      <GoalSection />
      <OutcomesSection />
      <SpendingSection />
    </>
  );
};

const GoalSection = () => {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { workspace, identity } = useWorkspace();
  const { task, open, requester, personName, reviseGoal } = useTask();
  const goal = currentGoal(task);
  const earlier = task.goals
    .filter((entry) => entry.revision < task.current_goal_revision)
    .sort((left, right) => right.revision - left.revision);
  return (
    <InspectorSection
      title={copy.goal}
      action={
        <span className="flex items-center gap-2 text-[11px] text-faint">
          {copy.revision(task.current_goal_revision)}
          {mayReviseGoal(task, identity) && (
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => reviseGoal()}
            >
              <Target aria-hidden />
              {copy.revise}
            </Button>
          )}
        </span>
      }
    >
      {goal && (
        <>
          <p className="max-h-72 overflow-y-auto whitespace-pre-wrap text-[13px] leading-relaxed [overflow-wrap:anywhere]">
            {goal.text}
          </p>
          <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-[11px] text-faint">
            <span>
              {workspace.tenant_kind === "shared"
                ? copy.agreed(
                    personName(goal.agreed_by),
                    formatDateTime(goal.created_at, locale),
                  )
                : formatDateTime(goal.created_at, locale)}
            </span>
            {task.mcp_client && <McpProvenance provenance={task.mcp_client} />}
          </div>
        </>
      )}
      {open && !requester && <Hint>{copy.requesterOnly}</Hint>}
      {earlier.length > 0 && (
        <Disclosure summary={copy.earlier}>
          {earlier.map((entry) => (
            <div key={entry.revision} className="grid gap-1">
              <p className="text-[11px] text-faint">
                {copy.revision(entry.revision)},{" "}
                {formatDateTime(entry.created_at, locale)}
              </p>
              <p className="whitespace-pre-wrap text-xs text-muted-foreground [overflow-wrap:anywhere]">
                {entry.text}
              </p>
            </div>
          ))}
        </Disclosure>
      )}
    </InspectorSection>
  );
};

const SpendingSection = () => {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const { task } = useTask();
  const usage = useQuery(queries.usage(workspace.id));
  return (
    <InspectorSection title={copy.spending}>
      <Loaded query={usage}>
        {({ tasks }) => {
          const spending = tasks.find((entry) => entry.task_id === task.id);
          return spending ? (
            <SpendingFacts spending={spending} />
          ) : (
            <Hint>{copy.unused}</Hint>
          );
        }}
      </Loaded>
      <Disclosure summary={copy.participation}>
        <Facts
          items={[
            [
              copy.working,
              task.runs.filter(
                (run) => run.role_kind === "participant" && isWorking(run),
              ).length,
              true,
            ],
            [copy.started, task.initial_participants, true],
            [copy.concurrency, task.max_concurrency, true],
            [
              copy.judgments,
              `${task.started_judgment_attempts} / ${task.max_judgment_attempts}`,
              true,
            ],
            [
              copy.reviews,
              `${task.all_retired_review_rounds} / ${task.max_all_retired_review_rounds}`,
              true,
            ],
          ]}
        />
        <Hint>{copy.judgmentsHelp}</Hint>
      </Disclosure>
    </InspectorSection>
  );
};
