import { Link } from "@tanstack/react-router";
import { CallFacts } from "../../approvals/call-facts";
import { Facts, Hint, InspectorSection, Pre } from "../../components/patterns";
import { MarkdownText } from "../../file-preview/markdown-preview";
import { formatBytes } from "../../format";
import { prettyJson } from "../../json";
import { useCopy, useI18n } from "../../ui";
import { useWorkspace } from "../../workspaces/context";
import { refOf } from "../artifacts-model";
import { JudgmentRecords } from "../candidates";
import { nextInLine } from "../claims-model";
import { useTask } from "../context";
import { PeerDependencies } from "../coordination";
import { ArtifactLinks, MessageBody } from "../message";
import { useAttention } from "../use-attention";
import { alone } from "./cast";
import { graphCopy } from "./copy";
import { detailsCopy } from "./details-copy";
import {
  NodeLink,
  Some,
  useUsedFacts,
  type DetailsProps,
} from "./details-parts";
import { lookOf } from "./look";
import { claimAt, goalAt, isPending, presentAt } from "./moment";
import { RunDetails } from "./run-details";
import type {
  ArtifactNode,
  CandidateNode,
  ClaimNode,
  ConsentNode,
  QuestionNode,
  StoryNode,
} from "./story";
import { addUsed, usedAt } from "./turns";

/** What there is to know about one node of the graph. */
export const NodeDetails = ({
  node,
  ...props
}: DetailsProps & { node: StoryNode }) => {
  switch (node.kind) {
    case "task":
      return <TaskDetails {...props} />;
    case "person":
      return null;
    case "run":
      return <RunDetails node={node} {...props} />;
    case "claim":
      return <ClaimDetails node={node} {...props} />;
    case "artifact":
      return <ArtifactDetails node={node} {...props} />;
    case "candidate":
      return <CandidateDetails node={node} {...props} />;
    case "question":
      return <QuestionDetails node={node} {...props} />;
    case "consent":
      return <ConsentDetails node={node} {...props} />;
  }
};

const TaskDetails = ({ story, words, at, pick }: DetailsProps) => {
  const copy = useCopy(detailsCopy);
  const graph = useCopy(graphCopy);
  const usedFacts = useUsedFacts();
  const goal = goalAt(story, at);
  const { present } = presentAt(story, at);
  const working = story.runs.filter(
    ({ born, ended }) => born <= at && (ended === null || at < ended),
  );
  return (
    <>
      {goal && (
        <InspectorSection title={copy.goal(goal.revision)}>
          <p className="max-h-72 overflow-y-auto whitespace-pre-wrap text-[13px] leading-relaxed [overflow-wrap:anywhere]">
            {goal.text}
          </p>
        </InspectorSection>
      )}
      <InspectorSection
        title={copy.present}
        action={
          <span className="text-[11px] text-faint">
            {graph.presentOf(present, story.task.max_concurrency)}
          </span>
        }
      >
        {working.length > 0 && (
          <Some items={working}>
            {(node) => {
              const peer = node.waits.find(
                (wait) =>
                  wait.peer &&
                  wait.from <= at &&
                  (wait.until === null || at < wait.until),
              )?.peer;
              const figure = alone(node);
              return (
                <li
                  key={node.id}
                  className="flex min-w-0 flex-wrap items-baseline gap-2 py-1.5 text-xs"
                >
                  <span className="min-w-0 flex-1 truncate">
                    <NodeLink id={node.id} pick={pick}>
                      {words.name(figure)}
                    </NodeLink>
                  </span>
                  <span className="shrink-0 text-[11px] text-faint">
                    {words.state(figure, lookOf(figure, at, story), at)}
                  </span>
                  {peer && (
                    <div className="w-full">
                      <PeerDependencies wait={peer} />
                    </div>
                  )}
                </li>
              );
            }}
          </Some>
        )}
      </InspectorSection>
      <InspectorSection title={copy.used}>
        <Facts
          items={usedFacts(
            addUsed(story.runs.map(({ tally }) => usedAt(tally, at))),
          )}
        />
      </InspectorSection>
    </>
  );
};

const ClaimDetails = ({
  node,
  words,
  at,
  pick,
}: DetailsProps & { node: ClaimNode }) => {
  const copy = useCopy(detailsCopy);
  const graph = useCopy(graphCopy);
  const { runName } = useTask();
  const { claim, grants } = node;
  const { state, grant } = claimAt(node, at);
  const next = nextInLine(claim);
  const newest = grant.generation === claim.claim_generation;
  const run = (id: string) => (
    <NodeLink id={id} pick={pick}>
      {runName(id)}
    </NodeLink>
  );
  const known = grants.filter(({ from }) => from <= at).reverse();
  return (
    <>
      <InspectorSection title={graph.claims}>
        <Facts
          items={[
            [copy.holder, run(grant.holder)],
            [copy.grant, grant.generation, true],
            ...(state === "held" && newest
              ? [
                  [
                    copy.lease,
                    words.clock(Date.parse(claim.expires_at)),
                    true,
                  ] as const,
                  [
                    copy.cap,
                    words.clock(Date.parse(claim.hard_cap_at)),
                    true,
                  ] as const,
                ]
              : []),
            ...(next && newest ? [[copy.next, run(next)] as const] : []),
          ]}
        />
      </InspectorSection>
      {known.length > 1 && (
        <InspectorSection title={copy.grants}>
          <Some items={known}>
            {({ generation, holder, from, until }) => (
              <li
                key={generation}
                className="flex min-w-0 items-baseline gap-2 py-1.5 text-xs"
              >
                <span className="min-w-0 flex-1 truncate">{run(holder)}</span>
                <span className="shrink-0 font-mono text-[11px] text-faint">
                  {copy.grantOf(words.clock(from), words.clock(until))}
                </span>
              </li>
            )}
          </Some>
          {known.some(({ estimated }) => estimated) && (
            <Hint>{copy.estimated}</Hint>
          )}
        </InspectorSection>
      )}
    </>
  );
};

const ArtifactDetails = ({
  node,
  at,
  pick,
}: DetailsProps & { node: ArtifactNode }) => {
  const copy = useCopy(detailsCopy);
  const { locale } = useI18n();
  const { runName } = useTask();
  const known = node.versions
    .filter(({ created_at }) => Date.parse(created_at) <= at)
    .reverse();
  const [newest] = known;
  if (!newest) return null;
  return (
    <InspectorSection title={copy.versions}>
      <Facts
        items={[
          [
            copy.author,
            <NodeLink key="author" id={newest.author_run_id} pick={pick}>
              {runName(newest.author_run_id)}
            </NodeLink>,
          ],
          [copy.size, formatBytes(newest.size_bytes, locale), true],
        ]}
      />
      <ArtifactLinks
        refs={known.map((artifact) => ({
          ...refOf(artifact),
          name: artifact.name,
        }))}
      />
    </InspectorSection>
  );
};

const CandidateDetails = ({
  node,
  at,
  pick,
}: DetailsProps & { node: CandidateNode }) => {
  const copy = useCopy(detailsCopy);
  const { runName } = useTask();
  const { candidate, judgments } = node;
  const started = judgments
    .filter(({ started_at }) => Date.parse(started_at) <= at)
    .map((judgment) =>
      judgment.settled_at && Date.parse(judgment.settled_at) <= at
        ? judgment
        : // Nobody knew its verdict yet.
          {
            ...judgment,
            state: "investigating" as const,
            verdict: null,
            settled_at: null,
          },
    )
    .reverse();
  return (
    <InspectorSection title={copy.answer}>
      <Facts
        items={[
          [
            copy.submitter,
            <NodeLink
              key="submitter"
              id={candidate.submitter_run_id}
              pick={pick}
            >
              {runName(candidate.submitter_run_id)}
            </NodeLink>,
          ],
        ]}
      />
      <MarkdownText source={candidate.answer_text} />
      <ArtifactLinks refs={candidate.artifact_versions} />
      <JudgmentRecords judgments={started} />
    </InspectorSection>
  );
};

/** The way to the card where a person settles what still waits. */
const AnswerLink = ({ id }: { id: string }) => {
  const copy = useCopy(detailsCopy);
  const { workspace } = useWorkspace();
  const { task } = useTask();
  const { cards } = useAttention();
  if (!cards.some(({ ids }) => ids.includes(id))) return null;
  return (
    <Link
      to="/w/$ws/tasks/$task"
      params={{ ws: workspace.id, task: task.id }}
      search={{ card: id }}
      className="inline-flex h-7 items-center justify-self-start rounded-md bg-primary px-2.5 text-xs font-medium text-primary-foreground transition-colors hover:bg-primary-hover"
    >
      {copy.goAnswer}
    </Link>
  );
};

const QuestionDetails = ({
  node,
  at,
}: DetailsProps & { node: QuestionNode }) => {
  const copy = useCopy(detailsCopy);
  const { id, text, reason, answer } = node;
  const pending = isPending(node, at);
  return (
    <>
      <InspectorSection title={copy.question}>
        <MarkdownText source={text} />
        {pending && <AnswerLink id={id.replace(/^question:/, "")} />}
      </InspectorSection>
      {reason && (
        <InspectorSection title={copy.reason}>
          <p className="whitespace-pre-wrap text-xs text-muted-foreground [overflow-wrap:anywhere]">
            {reason}
          </p>
        </InspectorSection>
      )}
      {answer && !pending && (
        <InspectorSection title={copy.reply}>
          <MessageBody message={answer} />
        </InspectorSection>
      )}
    </>
  );
};

const ConsentDetails = ({ node, at }: DetailsProps & { node: ConsentNode }) => {
  const graph = useCopy(graphCopy);
  const approval = node.approvals[node.approvals.length - 1];
  return (
    <InspectorSection title={graph.consent}>
      <CallFacts approval={approval} />
      <Pre>{prettyJson(approval.arguments)}</Pre>
      {isPending(node, at) && <AnswerLink id={approval.id} />}
    </InspectorSection>
  );
};
