import { useQuery } from "@tanstack/react-query";
import { Scale } from "lucide-react";
import { queries } from "../api/queries";
import type { CompletionCandidate, Defect, Judgment } from "../api/types";
import { Loaded } from "../components/form";
import {
  Disclosure,
  EmptyState,
  Facts,
  Hint,
  Section,
  StateBadge,
} from "../components/patterns";
import { MarkdownText } from "../file-preview/markdown-preview";
import { formatDateTime } from "../format";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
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

const text = localized(
  {
    help: "An Agent submits an answer with exact Artifact versions. An independent Goal judge, who cannot repair anything, decides whether it meets the Goal. Only that verdict completes the Task.",
    active: "Being judged",
    activeRule: (name: string) =>
      `Only ${name} can replace this submission while it is judged. Submissions from other Agents wait below and leave this judgment alone.`,
    noActive: "Nothing is being judged now. The next submission is.",
    queue: "Waiting for judgment",
    settled: "Earlier submissions",
    empty: "No Agent has submitted a result yet",
    submittedBy: "Submitted by",
    submittedAt: "Submitted",
    goal: "Goal revision",
    position: (index: number) => `Number ${index} in line`,
    outdated: (revision: number) =>
      `Submitted for Goal revision ${revision}, which has been replaced. It is no longer judged.`,
    replacedBy: (time: string) =>
      `Its Agent replaced it with a newer submission at ${time}.`,
    answer: "Submitted answer",
    judgments: "Judgments",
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
    help: "エージェントは回答と、対象となるアーティファクトの版を指定して提出します。修正には関わらない独立したゴール判定者が、ゴールを満たしているかを判断します。タスクが完了するのは、この判定が出たときだけです。",
    active: "判定中",
    activeRule: (name) =>
      `判定中にこの提出物を差し替えられるのは ${name} だけです。ほかのエージェントの提出物は下で順番を待ち、この判定を中断しません。`,
    noActive:
      "いま判定中の提出物はありません。次の提出物がすぐに判定されます。",
    queue: "判定待ち",
    settled: "これまでの提出物",
    empty: "まだ結果は提出されていません",
    submittedBy: "提出者",
    submittedAt: "提出日時",
    goal: "ゴールの版",
    position: (index) => `${index} 番目`,
    outdated: (revision) =>
      `ゴール第 ${revision} 版に対する提出物です。ゴールが改訂されたため、もう判定されません。`,
    replacedBy: (time) =>
      `提出したエージェントが ${time} に新しい提出物へ差し替えました。`,
    answer: "提出された回答",
    judgments: "判定",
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
export function CandidatesView() {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const { task, open } = useTask();
  const candidates = useQuery(queries.candidates(workspace.id, task.id, open));
  const judgments = useQuery(queries.judgments(workspace.id, task.id, open));
  return (
    <div className="grid max-w-4xl gap-6">
      <Hint>{copy.help}</Hint>
      <Loaded query={judgments}>
        {(judged) => (
          <Loaded query={candidates}>
            {(all) => <Lanes candidates={all} judgments={judged} />}
          </Loaded>
        )}
      </Loaded>
    </div>
  );
}

function Lanes({
  candidates,
  judgments,
}: {
  candidates: CompletionCandidate[];
  judgments: Judgment[];
}) {
  const copy = useCopy(text);
  const { task, open, runName } = useTask();
  if (candidates.length === 0)
    return <EmptyState icon={<Scale />} title={copy.empty} />;
  const { active, queue, settled } = candidateLanes(
    candidates,
    task.current_goal_revision,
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
      {open && (
        <Section
          title={copy.active}
          description={
            active
              ? copy.activeRule(runName(active.submitter_run_id))
              : copy.noActive
          }
        >
          {active && card(active)}
        </Section>
      )}
      {queue.length > 0 && (
        <Section title={copy.queue}>
          <ol className="grid gap-3">
            {queue.map((candidate, index) => (
              <li key={candidate.id} className="grid gap-1.5">
                <p className="text-xs text-muted-foreground">
                  {copy.position(index + 1)}
                </p>
                {card(candidate)}
              </li>
            ))}
          </ol>
        </Section>
      )}
      {settled.length > 0 && (
        <Section title={copy.settled}>{settled.map(card)}</Section>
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
  const { task, runName } = useTask();
  return (
    <article className="grid min-w-0 gap-3 rounded-lg border border-border bg-surface p-4">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <Facts
          items={[
            [copy.submittedBy, runName(candidate.submitter_run_id)],
            [
              copy.submittedAt,
              formatDateTime(candidate.created_at, locale),
              true,
            ],
            [copy.goal, candidate.goal_revision, true],
          ]}
        />
        <StateBadge tone={candidateTone[candidate.status]}>
          {words.candidate[candidate.status]}
        </StateBadge>
      </div>
      {isOutdated(candidate, task.current_goal_revision) && (
        <Hint>{copy.outdated(candidate.goal_revision)}</Hint>
      )}
      {replacement && (
        <Hint>
          {copy.replacedBy(formatDateTime(replacement.created_at, locale))}
        </Hint>
      )}
      <Disclosure
        summary={copy.answer}
        open={candidate.status === "pending_judgment" || undefined}
      >
        <MarkdownText source={candidate.answer_text} />
      </Disclosure>
      <ArtifactLinks refs={candidate.artifact_versions} />
      {judgments.length > 0 && (
        <div className="grid min-w-0 gap-3 border-t border-border pt-3">
          <h3 className="text-xs font-semibold">{copy.judgments}</h3>
          {judgments.map((judgment) => (
            <JudgmentRecord key={judgment.id} judgment={judgment} />
          ))}
        </div>
      )}
    </article>
  );
}

function JudgmentRecord({ judgment }: { judgment: Judgment }) {
  const copy = useCopy(text);
  const words = useCopy(taskWords);
  const { locale } = useI18n();
  const { verdict } = judgment;
  return (
    <div className="grid min-w-0 gap-2.5">
      <div className="flex flex-wrap items-center gap-2 text-xs">
        <span className="font-medium">{copy.judgment(judgment.number)}</span>
        <StateBadge tone={judgmentTone[judgment.state]}>
          {words.judgment[judgment.state]}
        </StateBadge>
        {verdict?.verdict === "defect_reported" && (
          <span className="text-destructive">
            {copy.defects(verdict.defects.length)}
          </span>
        )}
        <span className="font-mono text-[11px] text-faint">
          {formatDateTime(judgment.started_at, locale)} ·{" "}
          {copy.calls(judgment.dispatches)}
        </span>
      </div>
      {verdict?.verdict === "accepted" && (
        <MarkdownText source={verdict.reason} />
      )}
      {verdict?.verdict === "defect_reported" && (
        <ol className="grid gap-3">
          {verdict.defects.map((defect, index) => (
            <DefectReport key={index} defect={defect} />
          ))}
        </ol>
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
