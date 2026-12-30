import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import {
  Bell,
  Cpu,
  FileText,
  ListTodo,
  Network,
  Wrench,
  type LucideIcon,
} from "lucide-react";
import type { ReactNode } from "react";
import { useEngineName } from "../../agents/engine-mark";
import { queries } from "../../api/queries";
import { CallFacts } from "../../approvals/call-facts";
import { Loaded } from "../../components/form";
import {
  Facts,
  Hint,
  InspectorSection,
  Pre,
  type Fact,
} from "../../components/patterns";
import { MarkdownText } from "../../file-preview/markdown-preview";
import { formatBytes, formatCredits, formatDuration } from "../../format";
import { prettyJson } from "../../json";
import { cn } from "../../lib/utils";
import { useCopy, useI18n } from "../../ui";
import { useWorkspace } from "../../workspaces/context";
import { refOf } from "../artifacts-model";
import { JudgmentRecords } from "../candidates";
import { nextInLine } from "../claims-model";
import { useTask } from "../context";
import { taskWords } from "../copy";
import { ArtifactLinks, MessageBody } from "../message";
import { TechnicalDetails } from "../runs";
import { useAttention } from "../use-attention";
import { alone } from "./cast";
import { graphCopy } from "./copy";
import { detailsCopy } from "./details-copy";
import { Some, type DetailsProps } from "./details-parts";
import { lookOf } from "./look";
import { claimAt, goalAt, isPending, presentAt } from "./moment";
import type {
  ArtifactNode,
  CandidateNode,
  ClaimNode,
  ConsentNode,
  QuestionNode,
  RunNode,
  StoryNode,
} from "./story";
import { addUsed, usedAt, type Step, type Turn, type Used } from "./turns";
import { workOf } from "./words";

/** What there is to know about one node of the graph. */
export function NodeDetails({
  node,
  ...props
}: DetailsProps & { node: StoryNode }) {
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
}

/** A node by its name, which leads to its own details. */
function NodeLink({
  id,
  pick,
  children,
}: {
  id: string;
  pick: DetailsProps["pick"];
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      onClick={() => pick({ id })}
      className="max-w-full truncate text-left underline decoration-border-strong underline-offset-4 transition-colors hover:text-brand"
    >
      {children}
    </button>
  );
}

/** What was used, as far as anyone counted it. */
function useUsedFacts(): (used: Used) => Fact[] {
  const copy = useCopy(detailsCopy);
  const { locale } = useI18n();
  const count = new Intl.NumberFormat(locale);
  return ({ calls, input, output, bytes, cost }) => [
    [copy.calls, count.format(calls), true],
    [copy.input, count.format(input), true],
    [copy.output, count.format(output), true],
    ...(bytes > 0
      ? [[copy.read, formatBytes(bytes, locale), true] as const]
      : []),
    ...(cost > 0
      ? [[copy.cost, formatCredits(cost, locale), true] as const]
      : []),
  ];
}

function TaskDetails({ story, words, at, pick }: DetailsProps) {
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
              const figure = alone(node);
              return (
                <li
                  key={node.id}
                  className="flex min-w-0 items-baseline gap-2 py-1.5 text-xs"
                >
                  <span className="min-w-0 flex-1 truncate">
                    <NodeLink id={node.id} pick={pick}>
                      {words.name(figure)}
                    </NodeLink>
                  </span>
                  <span className="shrink-0 text-[11px] text-faint">
                    {words.state(figure, lookOf(figure, at, story), at)}
                  </span>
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
}

function RunDetails({
  node,
  story,
  words,
  at,
  pick,
}: DetailsProps & { node: RunNode }) {
  const copy = useCopy(detailsCopy);
  const task = useCopy(taskWords);
  const { locale } = useI18n();
  const engineName = useEngineName();
  const usedFacts = useUsedFacts();
  const { run, turns, steps, waits, tally } = node;
  const did = [...turns, ...steps]
    .filter(({ from }) => from <= at)
    .sort((left, right) => right.from - left.from);
  const held = story.nodes.filter(
    (other): other is ClaimNode =>
      other.kind === "claim" &&
      other.born <= at &&
      claimAt(other, at).state === "held" &&
      claimAt(other, at).grant.holder === run.id,
  );
  const published = story.events.flatMap((event) =>
    event.verb === "published" && event.from === run.id && event.at <= at
      ? [{ ...refOf(event.artifact), name: event.artifact.name }]
      : [],
  );
  const waited = waits.filter(({ from }) => from <= at);
  return (
    <>
      <InspectorSection title={copy.engine}>
        <Facts
          items={[
            [copy.engine, engineName(run.engine_kind)],
            ...usedFacts(usedAt(tally, at)),
          ]}
        />
      </InspectorSection>
      {held.length > 0 && (
        <InspectorSection title={copy.holds}>
          <ul className="grid gap-1 text-xs">
            {held.map((claim) => (
              <li key={claim.id} className="min-w-0">
                <NodeLink id={claim.id} pick={pick}>
                  {workOf(claim.claim)}
                </NodeLink>
              </li>
            ))}
          </ul>
        </InspectorSection>
      )}
      {waited.length > 0 && (
        <InspectorSection title={copy.waited}>
          <ul className="grid gap-1 text-xs">
            {waited.map(({ from, until, reason }) => (
              <li key={from} className="flex min-w-0 gap-2">
                <time className="shrink-0 font-mono text-[11px] leading-[18px] text-faint">
                  {words.clock(from)}
                </time>
                <span className="min-w-0 flex-1">{task.wait[reason]}</span>
                <span className="shrink-0 text-faint">
                  {formatDuration(Math.min(until ?? at, at) - from, locale)}
                </span>
              </li>
            ))}
          </ul>
        </InspectorSection>
      )}
      {published.length > 0 && (
        <InspectorSection title={copy.published}>
          <ArtifactLinks refs={published} />
        </InspectorSection>
      )}
      {run.role_kind === "dreaming" && <DreamingNotes story={story} />}
      <InspectorSection title={copy.did}>
        {did.length === 0 ? (
          <Hint>{copy.nothing}</Hint>
        ) : (
          <Some items={did}>
            {(entry) => (
              <Deed key={entry.id} entry={entry} words={words} at={at} />
            )}
          </Some>
        )}
      </InspectorSection>
      <div className="border-b border-border px-4 py-3">
        <TechnicalDetails run={run} />
      </div>
    </>
  );
}

const icons: Record<Turn["kind"] | Step["kind"], LucideIcon> = {
  call: Cpu,
  turn: Cpu,
  tool_call: Wrench,
  plan_update: ListTodo,
  coordination_call: Network,
  notice_delivered: Bell,
  source_read: FileText,
};
/** One thing that a Run did: when, what, and what it took. */
function Deed({
  entry,
  words,
  at,
}: {
  entry: Turn | Step;
  words: DetailsProps["words"];
  at: number;
}) {
  const { locale } = useI18n();
  const Icon = icons[entry.kind];
  const isTurn = entry.kind === "call" || entry.kind === "turn";
  const over = entry.until !== null && entry.until <= at;
  const refused = "refused" in entry && entry.refused && over;
  const took = isTurn
    ? words.turn(entry as Turn, at)
    : [
        entry.kind === "tool_call" &&
          formatDuration(Math.min(entry.until ?? at, at) - entry.from, locale),
        entry.bytes > 0 && formatBytes(entry.bytes, locale),
      ]
        .filter(Boolean)
        .join(", ");
  return (
    <li className="grid min-w-0 grid-cols-[auto_minmax(0,1fr)] gap-x-2 py-1.5 text-xs">
      <Icon
        aria-hidden
        className={cn(
          "mt-0.5 size-3.5",
          refused ? "text-destructive" : isTurn ? "text-brand" : "text-faint",
        )}
      />
      <div className="grid min-w-0">
        <span className="[overflow-wrap:anywhere]">{entry.label}</span>
        <span className="flex flex-wrap gap-x-2 text-[11px] text-faint">
          <time className="font-mono tabular">{words.clock(entry.from)}</time>
          <span>{took}</span>
          {over && (
            <span className={cn(refused && "text-destructive")}>
              {words.result(entry.status)}
            </span>
          )}
        </span>
      </div>
    </li>
  );
}

/** What Dreaming kept of this Task for the Workspace. */
function DreamingNotes({ story }: { story: DetailsProps["story"] }) {
  const copy = useCopy(detailsCopy);
  const { workspace } = useWorkspace();
  const notes = useQuery(queries.notes(workspace.id, ""));
  const own = new Set([
    story.task.id,
    ...story.nodes.map(({ id }) => id),
    ...story.events.flatMap((event) =>
      event.verb === "posted" ? [event.message.id] : [],
    ),
  ]);
  return (
    <InspectorSection title={copy.notes}>
      <Loaded query={notes}>
        {({ notes: all }) => {
          const kept = all.filter(({ source }) => source && own.has(source.id));
          return kept.length === 0 ? (
            <Hint>{copy.noNotes}</Hint>
          ) : (
            <ul className="grid gap-2.5">
              {kept.map((note) => (
                <li key={note.id} className="grid min-w-0 gap-0.5 text-xs">
                  <Link
                    to="/w/$ws/library"
                    params={{ ws: workspace.id }}
                    search={{ kind: "memory" }}
                    className="font-medium underline decoration-border-strong underline-offset-4 hover:text-brand [overflow-wrap:anywhere]"
                  >
                    {note.title}
                  </Link>
                  <p className="line-clamp-4 whitespace-pre-wrap text-muted-foreground [overflow-wrap:anywhere]">
                    {note.body}
                  </p>
                </li>
              ))}
            </ul>
          );
        }}
      </Loaded>
    </InspectorSection>
  );
}

function ClaimDetails({
  node,
  words,
  at,
  pick,
}: DetailsProps & { node: ClaimNode }) {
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
}

function ArtifactDetails({
  node,
  at,
  pick,
}: DetailsProps & { node: ArtifactNode }) {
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
}

function CandidateDetails({
  node,
  at,
  pick,
}: DetailsProps & { node: CandidateNode }) {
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
}

/** The way to the card where a person settles what still waits. */
function AnswerLink({ id }: { id: string }) {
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
}

function QuestionDetails({ node, at }: DetailsProps & { node: QuestionNode }) {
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
}

function ConsentDetails({ node, at }: DetailsProps & { node: ConsentNode }) {
  const graph = useCopy(graphCopy);
  const approval = node.approvals[node.approvals.length - 1];
  return (
    <InspectorSection title={graph.consent}>
      <CallFacts approval={approval} />
      <Pre>{prettyJson(approval.arguments)}</Pre>
      {isPending(node, at) && <AnswerLink id={approval.id} />}
    </InspectorSection>
  );
}
