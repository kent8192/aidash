import { useQuery } from "@tanstack/react-query";
import { queries } from "../api/queries";
import type { CompletionCandidate } from "../api/types";
import { Loaded } from "../components/form";
import {
  Disclosure,
  Facts,
  Hint,
  InspectorSection,
  Loading,
} from "../components/patterns";
import { MarkdownText } from "../file-preview/markdown-preview";
import { formatDateTime } from "../format";
import { localized, useCopy, useI18n } from "../ui";
import { AllowanceView } from "../usage/allowance";
import { useWorkspace } from "../workspaces/context";
import { useTask } from "./context";
import { ArtifactLinks } from "./message";
import { currentGoal, deliverableOf, isWorking } from "./model";

const text = localized(
  {
    goal: "Goal",
    revision: (revision: number) => `Revision ${revision}`,
    agreed: (name: string, time: string) => `Agreed by ${name}, ${time}`,
    earlier: "Earlier revisions",
    requesterOnly: "Only the Requester changes the Goal.",
    result: "Result",
    noResult:
      "Nothing is adopted yet. The Goal judge has to accept a submission first; what is published so far is not the result.",
    noResultEnded:
      "This Task ended without an accepted result. Its Artifacts stay available as unfinished work.",
    participation: "Participation",
    working: "Working now",
    started: "Started with",
    concurrency: "At most at once",
    judgments: "Judgments started",
    reviews: "Look-again rounds",
    judgmentsHelp:
      "Every started judgment counts, also a discarded one. At the limit, the Task asks the Requester.",
    spending: "Spending",
    unused: "Nothing spent yet.",
  },
  {
    goal: "ゴール",
    revision: (revision) => `第 ${revision} 版`,
    agreed: (name, time) => `${name} が承認（${time}）`,
    earlier: "以前の版",
    requesterOnly: "ゴールを変更できるのは依頼者だけです。",
    result: "成果物",
    noResult:
      "まだ何も採用されていません。ゴール判定者が提出物を認めるまで、公開済みのものは成果物になりません。",
    noResultEnded:
      "このタスクは、結果が認められないまま終了しました。アーティファクトは未完成の作業として残ります。",
    participation: "参加状況",
    working: "作業中",
    started: "開始時の参加数",
    concurrency: "同時実行の上限",
    judgments: "開始した判定",
    reviews: "見直しの回数",
    judgmentsHelp:
      "開始した判定は、破棄されたものも回数に数えます。上限に達すると依頼者に確認します。",
    spending: "費用",
    unused: "まだ費用は発生していません。",
  },
);

/** What the Task is for, what it produced and what it used up. */
export function TaskInspector() {
  const copy = useCopy(text);
  const { task, requester } = useTask();
  return (
    <>
      <GoalSection />
      <ResultSection />
      <InspectorSection title={copy.participation}>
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
      </InspectorSection>
      <SpendingSection />
      {!requester && (
        <div className="px-4 py-3">
          <Hint>{copy.requesterOnly}</Hint>
        </div>
      )}
    </>
  );
}

function GoalSection() {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { task, personName } = useTask();
  const goal = currentGoal(task);
  const earlier = task.goals
    .filter((entry) => entry.revision < task.current_goal_revision)
    .sort((left, right) => right.revision - left.revision);
  return (
    <InspectorSection
      title={copy.goal}
      action={
        <span className="text-[11px] text-faint">
          {copy.revision(task.current_goal_revision)}
        </span>
      }
    >
      {goal && (
        <>
          <p className="max-h-72 overflow-y-auto whitespace-pre-wrap text-[13px] leading-relaxed [overflow-wrap:anywhere]">
            {goal.text}
          </p>
          <p className="text-[11px] text-faint">
            {copy.agreed(
              personName(goal.agreed_by),
              formatDateTime(goal.created_at, locale),
            )}
          </p>
        </>
      )}
      {earlier.length > 0 && (
        <Disclosure summary={copy.earlier}>
          {earlier.map((entry) => (
            <div key={entry.revision} className="grid gap-1">
              <p className="text-[11px] text-faint">
                {copy.revision(entry.revision)} ·{" "}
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

function ResultSection() {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const { task, open } = useTask();
  const adopted = task.deliverable_candidate_id !== null;
  const candidates = useQuery({
    ...queries.candidates(workspace.id, task.id, open),
    enabled: adopted,
  });
  return (
    <InspectorSection title={copy.result}>
      {!adopted ? (
        <Hint>{open ? copy.noResult : copy.noResultEnded}</Hint>
      ) : (
        <Loaded query={candidates}>
          {(all) => <Deliverable candidate={deliverableOf(task, all)} />}
        </Loaded>
      )}
    </InspectorSection>
  );
}

function Deliverable({ candidate }: { candidate: CompletionCandidate | null }) {
  // The submission was adopted after the list was last read.
  if (!candidate) return <Loading />;
  return (
    <>
      <MarkdownText source={candidate.answer_text} className="text-[13px]" />
      <ArtifactLinks refs={candidate.artifact_versions} />
    </>
  );
}

function SpendingSection() {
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
            <AllowanceView allowance={spending} />
          ) : (
            <Hint>{copy.unused}</Hint>
          );
        }}
      </Loaded>
    </InspectorSection>
  );
}
