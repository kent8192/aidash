import type { CompletionCandidate, Defect, Judgment } from "../api/types";
import { Disclosure, Hint, StateBadge } from "../components/patterns";
import { MarkdownText } from "../file-preview/markdown-preview";
import { formatDateTime } from "../format";
import { localized, useCopy, useI18n } from "../ui";
import {
  candidateLanes,
  candidateTone,
  isOutdated,
  judgmentsOf,
  judgmentTone,
  replacementOf,
} from "./candidates-model";
import { useTask } from "./context";
import { taskWords } from "./copy";
import { ArtifactLinks } from "./message";
import { RunName } from "./run-name";

const text = localized(
  {
    activeRule: (name: string) =>
      `Only ${name} can replace this submission while it is judged. The others wait for their turn.`,
    settled: (count: number) => `Earlier submissions (${count})`,
    position: (index: number) => `Number ${index} in line`,
    outdated: (revision: number) =>
      `Submitted for Goal revision ${revision}, which has been replaced. It is no longer judged.`,
    replacedBy: (time: string) =>
      `Its Agent replaced it with a newer submission at ${time}.`,
    answer: "Submitted answer",
    judgment: (number: number) => `Judgment ${number}`,
    calls: (count: number) =>
      count === 1 ? "1 model call" : `${count} model calls`,
    unmet: "Unmet condition",
    where: "Where",
    inAnswer: "In the answer",
    reproduce: "How to reproduce",
    correction: "What would fix it",
    defects: (count: number) => (count === 1 ? "1 defect" : `${count} defects`),
    question: "Question for the Requester",
  },
  {
    activeRule: (name) =>
      `判定中にこの提出物を差し替えられるのは ${name} だけです。ほかの提出物は順番を待ちます。`,
    settled: (count) => `これまでの提出物（${count}）`,
    position: (index) => `${index} 番目`,
    outdated: (revision) =>
      `ゴール第 ${revision} 版に対する提出物です。ゴールが改訂されたため、もう判定されません。`,
    replacedBy: (time) =>
      `提出したエージェントが ${time} に新しい提出物へ差し替えました。`,
    answer: "提出された回答",
    judgment: (number) => `判定 ${number}`,
    calls: (count) => `モデル呼び出し ${count} 回`,
    unmet: "満たしていない条件",
    where: "該当箇所",
    inAnswer: "回答の本文",
    reproduce: "再現手順",
    correction: "修正案",
    defects: (count) => `不備 ${count} 件`,
    question: "依頼者への質問",
  },
);

/** What was submitted as a result, and what the Goal judge made of it. */
export function CandidateList({
  candidates,
  judgments,
}: {
  candidates: CompletionCandidate[];
  judgments: Judgment[];
}) {
  const copy = useCopy(text);
  const { task, runName } = useTask();
  const lanes = candidateLanes(candidates, task.current_goal_revision);
  const { active, queue } = lanes;
  // The adopted one stands above all of them, as the result.
  const settled = lanes.settled.filter(
    ({ id }) => id !== task.deliverable_candidate_id,
  );
  const card = (candidate: CompletionCandidate) => (
    <CandidateCard
      key={candidate.id}
      candidate={candidate}
      replacement={replacementOf(candidate, candidates)}
      judgments={judgmentsOf(candidate, judgments)}
    />
  );
  return (
    <>
      {active && (
        <div className="grid min-w-0 gap-1.5">
          {card(active)}
          {queue.length > 0 && (
            <Hint>{copy.activeRule(runName(active.submitter_run_id))}</Hint>
          )}
        </div>
      )}
      {queue.length > 0 && (
        <ol className="grid min-w-0 gap-3">
          {queue.map((candidate, index) => (
            <li key={candidate.id} className="grid min-w-0 gap-1.5">
              <p className="text-xs text-muted-foreground">
                {copy.position(index + 1)}
              </p>
              {card(candidate)}
            </li>
          ))}
        </ol>
      )}
      {settled.length > 0 && (
        <Disclosure
          summary={copy.settled(settled.length)}
          // What the judge just said about the last one is what matters now.
          open={(!active && queue.length === 0) || undefined}
        >
          {settled.map(card)}
        </Disclosure>
      )}
    </>
  );
}

function CandidateCard({
  candidate,
  replacement,
  judgments,
}: {
  candidate: CompletionCandidate;
  replacement: CompletionCandidate | null;
  judgments: Judgment[];
}) {
  const copy = useCopy(text);
  const words = useCopy(taskWords);
  const { locale } = useI18n();
  const { task } = useTask();
  return (
    <article className="grid min-w-0 grid-cols-[minmax(0,1fr)] gap-2.5 rounded-md border border-border bg-background p-3">
      <header className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
        <RunName
          id={candidate.submitter_run_id}
          className="text-[13px] font-medium"
        />
        <StateBadge tone={candidateTone[candidate.status]}>
          {words.candidate[candidate.status]}
        </StateBadge>
        <time
          dateTime={candidate.created_at}
          className="font-mono text-[11px] text-faint"
        >
          {formatDateTime(candidate.created_at, locale)}
        </time>
      </header>
      {isOutdated(candidate, task.current_goal_revision) && (
        <Hint>{copy.outdated(candidate.goal_revision)}</Hint>
      )}
      {replacement && (
        <Hint>
          {copy.replacedBy(formatDateTime(replacement.created_at, locale))}
        </Hint>
      )}
      <Disclosure summary={copy.answer}>
        <MarkdownText source={candidate.answer_text} />
      </Disclosure>
      <ArtifactLinks refs={candidate.artifact_versions} />
      <JudgmentRecords judgments={judgments} />
    </article>
  );
}

/** Every judgment of one submission, newest first. */
export function JudgmentRecords({ judgments }: { judgments: Judgment[] }) {
  if (judgments.length === 0) return null;
  return (
    <div className="grid min-w-0 gap-3 border-t border-border pt-2.5">
      {judgments.map((judgment) => (
        <JudgmentRecord key={judgment.id} judgment={judgment} />
      ))}
    </div>
  );
}

function JudgmentRecord({ judgment }: { judgment: Judgment }) {
  const copy = useCopy(text);
  const words = useCopy(taskWords);
  const { locale } = useI18n();
  const { verdict } = judgment;
  return (
    <div className="grid min-w-0 gap-2.5">
      <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-xs">
        <span className="font-medium">{copy.judgment(judgment.number)}</span>
        <RunName id={judgment.judge_run_id} className="text-muted-foreground" />
        <StateBadge tone={judgmentTone[judgment.state]}>
          {words.judgment[judgment.state]}
        </StateBadge>
        <span className="font-mono text-[11px] text-faint">
          {formatDateTime(judgment.started_at, locale)}{" "}
          {copy.calls(judgment.dispatches)}
        </span>
      </div>
      {verdict?.verdict === "accepted" && (
        <MarkdownText source={verdict.reason} />
      )}
      {verdict?.verdict === "defect_reported" && (
        <Disclosure
          open
          summary={
            <span className="text-destructive">
              {copy.defects(verdict.defects.length)}
            </span>
          }
        >
          <DefectList defects={verdict.defects} />
        </Disclosure>
      )}
      {verdict?.verdict === "needs_human_decision" && (
        <div className="grid gap-1 border-l-2 border-warning/60 pl-3">
          <p className="text-xs font-medium text-warning">{copy.question}</p>
          <MarkdownText source={verdict.question} />
          <p className="whitespace-pre-wrap text-xs text-muted-foreground">
            {verdict.reason}
          </p>
        </div>
      )}
    </div>
  );
}

/** What keeps a submission from meeting the Goal, one condition after another. */
function DefectList({ defects }: { defects: Defect[] }) {
  return (
    <ol className="grid min-w-0 gap-3">
      {defects.map((entry, index) => (
        <DefectReport key={index} defect={entry} />
      ))}
    </ol>
  );
}

/** One unmet condition with what anyone needs to see it and to repair it. */
function DefectReport({ defect }: { defect: Defect }) {
  const copy = useCopy(text);
  const { affected } = defect;
  return (
    <li className="grid min-w-0 gap-2 border-l-2 border-destructive/50 pl-3">
      <div>
        <p className="text-[11px] text-faint">{copy.unmet}</p>
        <MarkdownText source={defect.unmet_condition} />
      </div>
      <div>
        <p className="text-[11px] text-faint">{copy.where}</p>
        {affected.in === "answer" ? (
          <p className="text-[13px]">{copy.inAnswer}</p>
        ) : (
          <div className="flex flex-wrap items-center gap-2">
            <ArtifactLinks refs={[affected.version]} />
            {affected.location && (
              <span className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
                {affected.location}
              </span>
            )}
          </div>
        )}
      </div>
      <div>
        <p className="text-[11px] text-faint">{copy.reproduce}</p>
        <MarkdownText source={defect.reproduction} />
      </div>
      <div>
        <p className="text-[11px] text-faint">{copy.correction}</p>
        <MarkdownText source={defect.correction} />
      </div>
    </li>
  );
}
