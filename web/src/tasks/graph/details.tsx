import { X } from "lucide-react";
import type { ReactNode } from "react";
import { Facts, InspectorSection, StateBadge } from "../../components/patterns";
import { Button } from "../../components/ui/button";
import { MarkdownText } from "../../file-preview/markdown-preview";
import { formatBytes } from "../../format";
import { useCopy, useI18n } from "../../ui";
import { refOf } from "../artifacts-model";
import { JudgmentRecords } from "../candidates";
import { taskWords } from "../copy";
import { NoticeRow, PeerDependencies } from "../coordination";
import { useTask } from "../context";
import {
  AddressBadges,
  ArtifactLinks,
  MessageBody,
  OriginalMessage,
} from "../message";
import type { Picked } from "./canvas";
import { alone, type Cast } from "./cast";
import { graphCopy } from "./copy";
import { detailsCopy } from "./details-copy";
import { Some, type DetailsProps } from "./details-parts";
import { lookOf, toneOf } from "./look";
import { joinedBy, newestArtifacts } from "./moment";
import { NodeDetails } from "./node-details";
import { TASK, type Story, type StoryEvent, type StoryNode } from "./story";
import type { Words } from "./words";

/** Everything about what was picked in the graph, as it was at that moment. */
export const Details = ({
  picked,
  cast,
  close,
  ...props
}: DetailsProps & { picked: Picked; cast: Cast; close: () => void }) => {
  const { story, words, at } = props;
  if ("event" in picked)
    return (
      <>
        <Head
          title={words.title(picked.event)}
          about={`${words.clock(picked.event.at)}, ${words.elapsed(picked.event.at)}`}
          close={close}
        />
        <EventDetails event={picked.event} {...props} />
      </>
    );
  const node = story.node.get(picked.id);
  const figure = node
    ? alone(node)
    : cast.figures.find(({ id }) => id === picked.id);
  if (!figure) return null;
  const entered = figure.born <= at;
  const look = lookOf(figure, at, story);
  const state = entered ? words.state(figure, look, at) : words.later;
  return (
    <>
      <Head
        title={words.name(figure, entered ? look : undefined)}
        about={
          state &&
          // What a Run does stands with its thread, and what a stack holds in
          // the list below.
          !(
            entered &&
            (node?.kind === "run" || figure.crowd?.of === "artifact")
          ) && (
            <StateBadge tone={entered ? toneOf(look) : "neutral"}>
              {state}
            </StateBadge>
          )
        }
        close={close}
      />
      {!entered ? (
        <Entrance born={figure.born} words={words} />
      ) : figure.crowd ? (
        <Members
          nodes={figure.members}
          // The badge above tells how many claims are held; most are over.
          counted={figure.crowd.of !== "claim"}
          {...props}
        />
      ) : (
        <NodeDetails node={figure.members[0]} {...props} />
      )}
      {entered && (
        <History ids={new Set(figure.members.map(({ id }) => id))} {...props} />
      )}
    </>
  );
};

const Head = ({
  title,
  about,
  close,
}: {
  title: string;
  about: ReactNode;
  close: () => void;
}) => {
  const copy = useCopy(detailsCopy);
  return (
    <header className="sticky top-0 z-10 flex items-start gap-2 border-b border-border bg-surface px-4 py-3">
      <div className="grid min-w-0 flex-1 gap-1">
        <h2 className="text-[13px] font-semibold [overflow-wrap:anywhere]">
          {title}
        </h2>
        <div className="text-[11px] text-faint">{about}</div>
      </div>
      <Button
        type="button"
        variant="ghost"
        size="icon"
        className="-mr-2 -mt-1.5"
        aria-label={copy.close}
        title={copy.close}
        onClick={close}
      >
        <X aria-hidden />
      </Button>
    </header>
  );
};

const Entrance = ({ born, words }: { born: number; words: Words }) => {
  const copy = useCopy(detailsCopy);
  return (
    <div className="px-4 py-4">
      <Facts items={[[copy.entered, words.clock(born), true]]} />
    </div>
  );
};

const Members = ({
  nodes,
  counted,
  story,
  words,
  at,
  pick,
}: DetailsProps & { nodes: readonly StoryNode[]; counted: boolean }) => {
  const copy = useCopy(detailsCopy);
  const entered =
    nodes[0]?.kind === "artifact"
      ? newestArtifacts(nodes, at)
      : joinedBy(nodes, at);
  return (
    <InspectorSection
      title={copy.members}
      count={counted ? entered.length : undefined}
    >
      <Some items={entered}>
        {(node) => {
          const figure = alone(node);
          return (
            <li key={node.id}>
              <button
                type="button"
                onClick={() => pick({ id: node.id })}
                className="flex w-full min-w-0 items-baseline gap-2 py-1.5 text-left text-xs transition-colors hover:text-brand"
              >
                <span className="min-w-0 flex-1 truncate">
                  {words.name(figure)}
                </span>
                <span className="shrink-0 text-[11px] text-faint">
                  {words.state(figure, lookOf(figure, at, story), at)}
                </span>
              </button>
            </li>
          );
        }}
      </Some>
    </InspectorSection>
  );
};

/** The events that a node was part of, the last one first. */
const History = ({
  ids,
  story,
  words,
  at,
  goTo,
}: DetailsProps & { ids: ReadonlySet<string> }) => {
  const copy = useCopy(detailsCopy);
  const events = story.events
    .filter(
      (event) =>
        event.at <= at &&
        (ids.has(event.from) || ids.has(event.to)) &&
        // The Task is part of almost everything.
        (!ids.has(TASK) || event.layer === "people"),
    )
    .reverse();
  if (events.length === 0) return null;
  return (
    <InspectorSection title={copy.history}>
      <Some items={events}>
        {(event) => (
          <li key={event.id}>
            <button
              type="button"
              onClick={() => goTo(event)}
              className="grid w-full min-w-0 grid-cols-[auto_minmax(0,1fr)] gap-x-2 py-1.5 text-left text-xs transition-colors hover:text-brand"
            >
              <time className="font-mono text-[11px] leading-[18px] text-faint tabular">
                {words.clock(event.at)}
              </time>
              <span className="[overflow-wrap:anywhere]">
                {words.title(event)}
              </span>
            </button>
          </li>
        )}
      </Some>
    </InspectorSection>
  );
};

const EventDetails = ({
  event,
  story,
  words,
  pick,
}: DetailsProps & { event: StoryEvent }) => {
  const copy = useCopy(detailsCopy);
  const task = useCopy(taskWords);
  const end = (id: string) => {
    const node = story.node.get(id);
    return (
      node && (
        <button
          type="button"
          onClick={() => pick({ id })}
          className="max-w-full truncate text-left underline decoration-border-strong underline-offset-4 transition-colors hover:text-brand"
        >
          {id === TASK ? task.aidash : words.name(alone(node))}
        </button>
      )
    );
  };
  return (
    <div className="grid min-w-0 grid-cols-[minmax(0,1fr)] gap-4 px-4 py-4">
      <Facts
        items={[
          [copy.from, end(event.from)],
          [copy.to, end(event.to)],
        ]}
      />
      <EventBody event={event} story={story} words={words} />
    </div>
  );
};

const EventBody = ({
  event,
  story,
  words,
}: {
  event: StoryEvent;
  story: Story;
  words: Words;
}) => {
  const copy = useCopy(detailsCopy);
  const graph = useCopy(graphCopy);
  const { locale } = useI18n();
  const { runName } = useTask();
  switch (event.verb) {
    case "asked_for":
    case "revised_goal":
      return (
        <p className="whitespace-pre-wrap text-[13px] leading-relaxed [overflow-wrap:anywhere]">
          {event.goal.text}
        </p>
      );
    case "posted":
      return (
        <>
          <AddressBadges message={event.message} runName={runName} />
          <MessageBody message={event.message} />
          <OriginalMessage id={event.message.id} />
          <ArtifactLinks refs={event.message.artifact_refs} />
        </>
      );
    case "published":
      return (
        <ArtifactLinks
          refs={[{ ...refOf(event.artifact), name: event.artifact.name }]}
        />
      );
    case "submitted":
    case "bundled": {
      const node = story.node.get(event.to);
      return (
        node?.kind === "candidate" && (
          <>
            <MarkdownText source={node.candidate.answer_text} />
            <ArtifactLinks refs={node.candidate.artifact_versions} />
          </>
        )
      );
    }
    case "judging":
    case "judged":
      return <JudgmentRecords judgments={[event.judgment]} />;
    case "claimed":
    case "released":
    case "lapsed":
      return (
        <Facts
          items={[
            [copy.grant, event.grant.generation, true],
            [
              graph.claim.held,
              copy.grantOf(
                words.clock(event.grant.from),
                words.clock(event.grant.until),
              ),
              true,
            ],
          ]}
        />
      );
    case "asked":
    case "answered": {
      const node = story.node.get(event.to);
      return (
        node?.kind === "question" && (
          <>
            <MarkdownText source={node.text} />
            {event.verb === "answered" && node.answer && (
              <div className="border-l-2 border-border-strong pl-3">
                <MessageBody message={node.answer} />
              </div>
            )}
          </>
        )
      );
    }
    case "needs_consent":
    case "decided": {
      const node = story.node.get(
        event.verb === "decided" ? event.from : event.to,
      );
      return (
        node?.kind === "consent" && (
          <Facts
            items={[
              [graph.consent, node.approvals[0].call.operation, true],
              [copy.to, node.approvals[0].call.target, true],
            ]}
          />
        )
      );
    }
    case "peer_wait":
      return <PeerDependencies wait={event.registration} />;
    case "noticed":
    case "interrupted":
      return <NoticeRow notice={event.notice} />;
    case "read":
      return (
        <Facts
          items={[
            [copy.label, event.step.label],
            ...(event.step.bytes > 0
              ? [
                  [
                    copy.read,
                    formatBytes(event.step.bytes, locale),
                    true,
                  ] as const,
                ]
              : []),
          ]}
        />
      );
    case "joined":
    case "left":
      return null;
  }
};
