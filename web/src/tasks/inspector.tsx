import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Target } from "lucide-react";
import { toast } from "sonner";
import { api } from "../api/client";
import { queries, taskKey } from "../api/queries";
import { CreditsField } from "../components/credits-field";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import {
  Disclosure,
  Facts,
  Hint,
  InspectorSection,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { formatDateTime, parseCredits } from "../format";
import { localized, useCopy, useI18n } from "../ui";
import { AllowanceView } from "../usage/allowance";
import { useWorkspace } from "../workspaces/context";
import { useTask } from "./context";
import { currentGoal, isWorking, mayDecide, mayReviseGoal } from "./model";
import { OutcomesSection } from "./outcomes";

const text = localized(
  {
    goal: "Goal",
    revision: (revision: number) => `Revision ${revision}`,
    revise: "Revise Goal",
    agreed: (name: string, time: string) => `Agreed by ${name}, ${time}`,
    earlier: "Earlier revisions",
    requesterOnly: "Only the Requester changes the Goal.",
    spending: "Spending",
    unused: "Nothing spent yet.",
    change: "Change the limit of this Task",
    limit: "Limit in credits",
    limitHint:
      "Leave it empty for no limit of its own. The Budgets around it apply in any case. More room lets waiting Agents go on.",
    save: "Save limit",
    saved: "Saved",
    participation: "Agents and judgments",
    working: "Working now",
    started: "Started with",
    concurrency: "At most at once",
    judgments: "Judgments started",
    reviews: "Look-again rounds",
    judgmentsHelp:
      "Every started judgment counts, also a discarded one. At the limit, the Task asks the Requester.",
  },
  {
    goal: "ゴール",
    revision: (revision) => `第 ${revision} 版`,
    revise: "ゴールを改訂",
    agreed: (name, time) => `${name} が承認（${time}）`,
    earlier: "以前の版",
    requesterOnly: "ゴールを変更できるのは依頼者だけです。",
    spending: "費用",
    unused: "まだ費用は発生していません。",
    change: "このタスクの上限を変更",
    limit: "上限（クレジット）",
    limitHint:
      "空のままにすると、タスク自体の上限はなくなります。ワークスペースとテナントの予算は必ず適用されます。余裕ができると、待機中のエージェントが再開します。",
    save: "上限を保存",
    saved: "保存しました",
    participation: "エージェントと判定",
    working: "作業中",
    started: "開始時の参加数",
    concurrency: "同時実行の上限",
    judgments: "開始した判定",
    reviews: "見直しの回数",
    judgmentsHelp:
      "開始した判定は、破棄されたものも回数に数えます。上限に達すると依頼者に確認します。",
  },
);

/** What the Task is for, what it produced and what it used up. */
export function TaskInspector() {
  return (
    <>
      <GoalSection />
      <OutcomesSection />
      <SpendingSection />
    </>
  );
}

function GoalSection() {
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
          <p className="text-[11px] text-faint">
            {workspace.tenant_kind === "shared"
              ? copy.agreed(
                  personName(goal.agreed_by),
                  formatDateTime(goal.created_at, locale),
                )
              : formatDateTime(goal.created_at, locale)}
          </p>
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
}

function SpendingSection() {
  const copy = useCopy(text);
  const { workspace, identity } = useWorkspace();
  const { task } = useTask();
  const usage = useQuery(queries.usage(workspace.id));
  return (
    <InspectorSection title={copy.spending}>
      <Loaded query={usage}>
        {({ tasks }) => {
          const spending = tasks.find((entry) => entry.task_id === task.id);
          return spending ? (
            <AllowanceView allowance={spending} />
          ) : (
            <Hint>{copy.unused}</Hint>
          );
        }}
      </Loaded>
      {mayDecide(task, workspace, identity) && (
        // A limit that someone else changes meanwhile shows here at once.
        <LimitForm key={task.budget_limit_nanocredits} />
      )}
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
}

function LimitForm() {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const { task } = useTask();
  const save = useMutation({
    mutationFn: (limit: number | null) =>
      api.tasks.update(workspace.id, task.id, {
        budget_limit_nanocredits: limit,
      }),
    onSuccess: () => {
      toast.success(copy.saved);
      void client.invalidateQueries({
        queryKey: taskKey(workspace.id, task.id),
      });
      void client.invalidateQueries(queries.usage(workspace.id));
      void client.invalidateQueries(queries.inbox());
    },
  });
  return (
    <Disclosure summary={copy.change}>
      <form
        className="grid min-w-0 gap-3"
        onSubmit={onSubmit((form) =>
          save.mutate(parseCredits(String(form.get("limit")))),
        )}
      >
        <CreditsField
          name="limit"
          label={copy.limit}
          hint={copy.limitHint}
          initial={task.budget_limit_nanocredits}
        />
        <FormFooter
          label={copy.save}
          pending={save.isPending}
          error={save.error}
        />
      </form>
    </Disclosure>
  );
}
