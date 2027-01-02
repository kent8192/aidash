import { useQuery } from "@tanstack/react-query";
import { Link, useNavigate } from "@tanstack/react-router";
import {
  Bell,
  Box,
  Cpu,
  FileText,
  Layers,
  ListTodo,
  MessageSquare,
  Network,
  Wrench,
  type LucideIcon,
} from "lucide-react";
import { useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { useEngineName } from "../../agents/engine-mark";
import { queries } from "../../api/queries";
import { Loaded } from "../../components/form";
import {
  Facts,
  Hint,
  InspectorSection,
  StateBadge,
} from "../../components/patterns";
import { Button } from "../../components/ui/button";
import { MarkdownText } from "../../file-preview/markdown-preview";
import { formatBytes, formatDuration } from "../../format";
import { cn } from "../../lib/utils";
import { useCopy, useI18n } from "../../ui";
import { useWorkspace } from "../../workspaces/context";
import { refOf } from "../artifacts-model";
import { NoticeRows, PeerDependencies } from "../coordination";
import { noticeAt } from "../notices";
import { useTask } from "../context";
import { taskWords } from "../copy";
import {
  AddressBadges,
  ArtifactLinks,
  MessageBody,
  OriginalMessage,
} from "../message";
import { historyOf, isWorking, mayDecide } from "../model";
import { RunActions } from "../run-actions";
import { TechnicalDetails } from "../runs";
import { alone } from "./cast";
import { detailsCopy } from "./details-copy";
import { NodeLink, useUsedFacts, type DetailsProps } from "./details-parts";
import "./graph.css";
import { lookOf, toneOf } from "./look";
import { claimAt, heldAt, runAt } from "./moment";
import type { RunNode } from "./story";
import { StepSummary } from "./step-expansion";
import { threadOf, type ThreadEntry } from "./thread";
import { usedAt } from "./turns";
import { workOf } from "./words";

type RunProps = DetailsProps & { node: RunNode };

/** What a Run does right now, all that it did before, and what it holds. */
export const RunDetails = (props: RunProps) => {
  const { node, story, words, at, pick } = props;
  const copy = useCopy(detailsCopy);
  const task = useCopy(taskWords);
  const { locale } = useI18n();
  const engineName = useEngineName();
  const usedFacts = useUsedFacts();
  const { run, waits, tally } = node;
  const thread = threadOf(node, story, at);
  const held = heldAt(story.nodes, at).filter(
    (claim) => claimAt(claim, at).grant.holder === run.id,
  );
  const published = story.events.flatMap((event) =>
    event.verb === "published" && event.from === run.id && event.at <= at
      ? [{ ...refOf(event.artifact), name: event.artifact.name }]
      : [],
  );
  const notices = node.notices
    .filter((n) => Date.parse(n.created_at) <= at)
    .map((n) => noticeAt(n, at));
  const waited = waits.filter(({ from }) => from <= at);
  return (
    <>
      <NowBar {...props} />
      <RunControls {...props} />
      {!!notices.length && (
        <div className="border-b border-border px-4 py-3">
          <NoticeRows notices={notices} />
        </div>
      )}
      <InspectorSection title={copy.did} count={thread.length}>
        {thread.length === 0 ? (
          <Hint>{copy.nothing}</Hint>
        ) : (
          <Thread {...props} entries={thread} />
        )}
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
            {waited.map(({ from, until, reason, peer }) => (
              <li key={reason + from} className="flex min-w-0 flex-wrap gap-2">
                <time className="shrink-0 font-mono text-[11px] leading-[18px] text-faint">
                  {words.clock(from)}
                </time>
                <span className="min-w-0 flex-1">{task.wait[reason]}</span>
                <span className="shrink-0 text-faint">
                  {formatDuration(Math.min(until ?? at, at) - from, locale)}
                </span>
                {peer && (
                  <div className="w-full">
                    <PeerDependencies wait={peer} />
                  </div>
                )}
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
      <InspectorSection title={copy.engine}>
        <Facts
          items={[
            [copy.engine, engineName(run.engine_kind)],
            ...usedFacts(usedAt(tally, at)),
          ]}
        />
      </InspectorSection>
      <div className="border-b border-border px-4 py-3">
        <TechnicalDetails run={run} />
      </div>
    </>
  );
};

/** What a person may do about this one Run while it works. */
const RunControls = ({ node, story, words }: RunProps) => {
  const { run } = node;
  const navigate = useNavigate();
  const { workspace, identity } = useWorkspace();
  if (!mayDecide(story.task, workspace, identity) || !isWorking(run))
    return null;
  return (
    <div className="border-b border-border px-4 py-2.5">
      <RunActions
        run={{
          ws: workspace.id,
          task: story.task.id,
          id: run.id,
          role: run.role_kind,
          name: words.name(alone(node)),
          paused: run.paused_at !== null,
        }}
        // The address waits for the new Run, which nothing here knows yet.
        redone={(run_id) =>
          void navigate({
            ...historyOf(workspace.id, { task_id: story.task.id, run_id }),
            replace: true,
          })
        }
      />
    </div>
  );
};

const isGoingOn = ({ from, until }: ThreadEntry, at: number): boolean =>
  from <= at && (until === null || at < until);

/** A square that beats while something goes on. */
const Pulse = () => {
  return (
    <span
      aria-hidden
      className="size-2 shrink-0 rounded-[2px] bg-current motion-safe:animate-pulse"
    />
  );
};

/** What the Run does at this moment, for how long, and what it used so far. */
const NowBar = ({ node, story, words, at, live }: RunProps) => {
  const copy = useCopy(detailsCopy);
  const { locale } = useI18n();
  const engineName = useEngineName();
  const counts = new Intl.NumberFormat(locale, {
    notation: "compact",
    maximumFractionDigits: 1,
  });
  const figure = alone(node);
  const look = lookOf(figure, at, story);
  const moment = runAt(node, at);
  const state = words.state(figure, look, at);
  const { input, output, bytes } = usedAt(node.tally, at);
  const working = node.ended === null || at < node.ended;
  return (
    <div className="grid gap-1.5 border-b border-border px-4 py-3">
      <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 text-xs">
        <StateBadge
          tone={toneOf(look)}
          className="h-auto min-w-0 whitespace-normal py-0.5 [overflow-wrap:anywhere]"
        >
          {"since" in moment
            ? copy.lasting(
                state,
                formatDuration(Math.max(0, at - moment.since), locale),
              )
            : state}
        </StateBadge>
        {live && working && (
          <span className="ml-auto inline-flex items-center gap-1.5 text-[11px] text-brand">
            <Pulse />
            {copy.threadLive}
          </span>
        )}
      </div>
      <p className="flex flex-wrap gap-x-2.5 text-[11px] text-faint">
        <span>{engineName(node.run.engine_kind)}</span>
        {input + output > 0 && (
          <span>
            {copy.tokenPair(counts.format(input), counts.format(output))}
          </span>
        )}
        {bytes > 0 && <span>{formatBytes(bytes, locale)}</span>}
      </p>
    </div>
  );
};

const PAGE = 100;
/** Nearer to the end than this, someone reads along. */
const NEAR_END = 32;

/** Grows at its end, and stays there for whoever reads along. */
const Thread = ({
  entries,
  ...props
}: DetailsProps & { entries: ThreadEntry[] }) => {
  const copy = useCopy(detailsCopy);
  const [most, setMost] = useState(PAGE);
  const box = useRef<HTMLDivElement>(null);
  const follows = useRef(true);
  const hidden = Math.max(0, entries.length - most);
  const newest = entries[entries.length - 1];
  useLayoutEffect(() => {
    const element = box.current;
    if (element && follows.current) element.scrollTop = element.scrollHeight;
  }, [entries.length, newest.id, newest.until]);
  return (
    <div
      ref={box}
      onScroll={({
        currentTarget: { scrollHeight, scrollTop, clientHeight },
      }) => {
        follows.current = scrollHeight - scrollTop - clientHeight < NEAR_END;
      }}
      className="-mx-4 max-h-[62vh] min-w-0 overflow-y-auto overscroll-contain px-4"
    >
      {hidden > 0 && (
        <Button
          type="button"
          variant="ghost"
          size="sm"
          onClick={() => setMost(most + PAGE)}
        >
          {copy.more(Math.min(hidden, PAGE))}
        </Button>
      )}
      <ol className="grid min-w-0 grid-cols-[minmax(0,1fr)]">
        {entries.slice(hidden).map((entry) => (
          <Entry key={entry.id} entry={entry} {...props} />
        ))}
      </ol>
    </div>
  );
};

type Kind = {
  icon: LucideIcon;
  tint: string;
  name:
    | "kindInference"
    | "kindExternalTurn"
    | "kindTool"
    | "kindCoordination"
    | "kindRead"
    | "kindPlan"
    | "kindNotice"
    | "kindExecutionPod"
    | "kindEnvironment"
    | "kindMessage";
};
const message: Kind = {
  icon: MessageSquare,
  tint: "text-graph-board",
  name: "kindMessage",
};
const coordination: Kind = {
  icon: Network,
  tint: "text-graph-claim",
  name: "kindCoordination",
};
const kinds: Record<
  | Extract<ThreadEntry, { of: "turn" }>["turn"]["kind"]
  | Extract<ThreadEntry, { of: "step" }>["step"]["kind"],
  Kind
> = {
  call: { icon: Cpu, tint: "text-brand", name: "kindInference" },
  turn: { icon: Cpu, tint: "text-brand", name: "kindExternalTurn" },
  tool_call: { icon: Wrench, tint: "text-(--graph-tool)", name: "kindTool" },
  coordination_call: coordination,
  source_read: {
    icon: FileText,
    tint: "text-graph-artifact",
    name: "kindRead",
  },
  plan_update: {
    icon: ListTodo,
    tint: "text-muted-foreground",
    name: "kindPlan",
  },
  notice_delivered: { icon: Bell, tint: "text-warning", name: "kindNotice" },
  execution_pod: {
    icon: Box,
    tint: "text-muted-foreground",
    name: "kindExecutionPod",
  },
  environment: {
    icon: Layers,
    tint: "text-muted-foreground",
    name: "kindEnvironment",
  },
};
const kindOf = (entry: ThreadEntry): Kind => {
  switch (entry.of) {
    case "turn":
      return kinds[entry.turn.kind];
    case "step":
      return kinds[entry.step.kind];
    case "message":
      return message;
    case "event":
      return coordination;
  }
};

const Entry = ({ entry, ...props }: DetailsProps & { entry: ThreadEntry }) => {
  const { words, at } = props;
  const copy = useCopy(detailsCopy);
  const { icon: Icon, tint, name } = kindOf(entry);
  const active = isGoingOn(entry, at);
  return (
    <li
      aria-current={active ? "step" : undefined}
      className={cn(
        "grid min-w-0 grid-cols-[20px_minmax(0,1fr)] gap-x-2.5 border-t border-border py-2.5 text-xs first:border-t-0",
        active && "-mx-2 rounded-md border-transparent bg-raised px-2",
      )}
    >
      <span
        className={cn(
          "grid size-5 place-items-center rounded border border-current",
          tint,
        )}
      >
        <Icon aria-hidden className="size-3" />
      </span>
      <div className="grid min-w-0 grid-cols-[minmax(0,1fr)] gap-1">
        <div className="flex min-h-5 min-w-0 items-center gap-2">
          <span className="font-medium">{copy[name]}</span>
          {active && (
            <span className={tint}>
              <Pulse />
            </span>
          )}
          <time className="ml-auto shrink-0 font-mono text-[11px] text-faint tabular">
            {words.clock(entry.from)}
          </time>
        </div>
        <EntryBody entry={entry} active={active} {...props} />
      </div>
    </li>
  );
};

/** A few quiet facts below what happened. */
const Took = ({
  children,
  result = "",
  refused = false,
}: {
  children: (string | false)[];
  result?: string;
  refused?: boolean;
}) => {
  return (
    <p className="flex flex-wrap gap-x-2.5 text-[11px] text-faint empty:hidden">
      {children.filter(Boolean).map((part) => (
        <span key={String(part)}>{part}</span>
      ))}
      {result && (
        <span className={cn(refused && "text-destructive")}>{result}</span>
      )}
    </p>
  );
};

const EntryBody = ({
  entry,
  active,
  story,
  words,
  at,
}: DetailsProps & { entry: ThreadEntry; active: boolean }): ReactNode => {
  const copy = useCopy(detailsCopy);
  const { locale } = useI18n();
  const lasted = formatDuration(
    Math.min(entry.until ?? at, at) - entry.from,
    locale,
  );
  const { runName } = useTask();
  switch (entry.of) {
    case "turn": {
      const { label, input, output, bytes, status, refused } = entry.turn;
      const count = (value: number | null) =>
        value === null ? "–" : new Intl.NumberFormat(locale).format(value);
      return (
        <>
          <p className="text-muted-foreground [overflow-wrap:anywhere]">
            {active && `${copy.inFlightInference} · `}
            {label}
          </p>
          <Took
            result={active ? "" : words.result(status)}
            refused={refused && !active}
          >
            {[
              lasted,
              !active &&
                (input !== null || output !== null) &&
                copy.tokenPair(count(input), count(output)),
              bytes > 0 && `${copy.read}: ${formatBytes(bytes, locale)}`,
            ]}
          </Took>
        </>
      );
    }
    case "step": {
      const { step, times } = entry;
      return (
        <>
          <StepSummary
            step={step}
            task={story.task.id}
            sentence={words.step(step, { active, times })}
          />
          <Took>
            {[
              (active || entry.until !== entry.from) && lasted,
              step.bytes > 0 && formatBytes(step.bytes, locale),
            ]}
          </Took>
        </>
      );
    }
    case "message": {
      const { event } = entry;
      if (event.verb === "posted")
        return (
          <>
            <AddressBadges message={event.message} runName={runName} />
            <MessageBody message={event.message} />
            <OriginalMessage id={event.message.id} />
            <ArtifactLinks refs={event.message.artifact_refs} />
          </>
        );
      const question = story.node.get(event.to);
      return (
        question?.kind === "question" && <MarkdownText source={question.text} />
      );
    }
    case "event":
      return (
        <p className="[overflow-wrap:anywhere]">{words.title(entry.event)}</p>
      );
  }
};

/** What Dreaming kept of this Task for the Workspace. */
const DreamingNotes = ({ story }: { story: DetailsProps["story"] }) => {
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
};
