import { bisectRight, group } from "d3";
import { isPending } from "./moment.ts";
import {
  TASK,
  type Layer,
  type Story,
  type StoryEvent,
  type StoryNode,
} from "./story.ts";

/** With more nodes than this, those that are alike are drawn as one cluster. */
export const CROWD = 120;
/**
 * Up to so many Runs each stand on their own, because how they work together
 * is what people come to see. They are squares: a dense pattern of circles is
 * hard to bear for many people.
 */
export const RUNS_APART = 64;
/** There is less room for claims, Artifacts and all the rest. */
const OTHERS_APART = 24;

/** What a cluster is made of. */
export type Crowd =
  | { of: "run"; agent: string }
  /** Without a `resource` there are too many kinds to tell them apart. */
  | { of: "claim"; resource: string | null }
  | {
      of:
        | "person"
        | "judge"
        | "artifact"
        | "candidate"
        | "question"
        | "consent";
    };
/** One thing in the picture: a single node, or a cluster of many. */
export type Figure = {
  id: string;
  born: number;
  members: [StoryNode, ...StoryNode[]];
  /** `null` for a single node. */
  crowd: Crowd | null;
};
/** Everything of one layer that passed from one figure to another. */
export type Link = {
  id: string;
  from: string;
  to: string;
  layer: Layer;
  /** Tells apart the links between the same two figures. */
  slot: number;
  /** Oldest first, with the time of each. */
  events: StoryEvent[];
  times: number[];
};
export type Cast = {
  figures: Figure[];
  /** The figure that a node is, or is part of. */
  figureOf: ReadonlyMap<string, Figure>;
  links: Link[];
};

/** Decides what is drawn on its own and what together. */
export const castOf = (story: Story): Cast => {
  const runs = story.nodes.filter(
    (node) => node.kind === "run" && node.run.role_kind === "participant",
  ).length;
  const crowded =
    story.nodes.length > CROWD ||
    runs > RUNS_APART ||
    story.nodes.length - runs > OTHERS_APART;
  const figures = crowded
    ? gather(story, runs > RUNS_APART)
    : story.nodes.map(alone);
  const figureOf = new Map(
    figures.flatMap((figure) =>
      figure.members.map(({ id }) => [id, figure] as const),
    ),
  );
  return { figures, figureOf, links: linksOf(story.events, figureOf) };
};

/** A node that is drawn by itself. */
export const alone = (node: StoryNode): Figure => {
  return { id: node.id, born: node.born, members: [node], crowd: null };
};
const together = (crowd: Crowd, id: string, nodes: StoryNode[]): Figure[] => {
  const [first, ...rest] = nodes;
  if (!first) return [];
  if (rest.length === 0) return [alone(first)];
  return [
    {
      id: `crowd:${id}`,
      born: Math.min(...nodes.map(({ born }) => born)),
      members: [first, ...rest],
      crowd,
    },
  ];
};

/** How many of each kind stay on their own beside the cluster of the others. */
const KEPT = 4;
/** How many clusters of claims there is room for. */
const CLAIM_KINDS = 2;

const gather = ({ nodes, task }: Story, byAgent: boolean): Figure[] => {
  const figures: Figure[] = [];
  const rest = (
    of: Exclude<Crowd["of"], "run" | "claim">,
    list: StoryNode[],
    /** Whether a node matters by itself. The newest ones do in any case. */
    matters: (node: StoryNode) => boolean = () => false,
  ) => {
    if (list.length <= KEPT + 1) {
      figures.push(...list.map(alone));
      return;
    }
    const kept = new Set(
      [...list]
        .sort(
          (left, right) =>
            Number(matters(right)) - Number(matters(left)) ||
            right.born - left.born,
        )
        .slice(0, KEPT),
    );
    figures.push(
      ...[...kept].map(alone),
      ...together(
        { of },
        of,
        list.filter((node) => !kept.has(node)),
      ),
    );
  };
  const parts = group(nodes, (node): string =>
    node.kind === "run" ? node.run.role_kind : node.kind,
  );
  const of = (part: string) => parts.get(part) ?? [];

  figures.push(...of("task").map(alone), ...of("dreaming").map(alone));
  if (byAgent)
    for (const [agent, runs] of group(of("participant"), (node) =>
      node.kind === "run" ? node.run.agent_id : "",
    ))
      figures.push(...together({ of: "run", agent }, `run:${agent}`, runs));
  else figures.push(...of("participant").map(alone));
  const kinds = group(of("claim"), (node) =>
    node.kind === "claim" ? node.claim.resource_kind : "",
  );
  if (kinds.size > CLAIM_KINDS)
    figures.push(
      ...together({ of: "claim", resource: null }, "claims", of("claim")),
    );
  else
    for (const [resource, claims] of kinds)
      figures.push(
        ...together({ of: "claim", resource }, `claim:${resource}`, claims),
      );
  rest("person", of("person"), ({ id }) => id === task.requester_identity_id);
  rest("judge", of("goal_judge"));
  // What belongs to the newest submissions is what people look for.
  const submitted = new Set(
    of("candidate")
      .slice(-2)
      .flatMap((node) =>
        node.kind === "candidate"
          ? node.candidate.artifact_versions.map(
              ({ artifact_id }) => artifact_id,
            )
          : [],
      ),
  );
  rest("artifact", of("artifact"), ({ id }) => submitted.has(id));
  rest("candidate", of("candidate"));
  const waits = (node: StoryNode) =>
    (node.kind === "question" || node.kind === "consent") &&
    isPending(node, Infinity);
  rest("question", of("question"), waits);
  rest("consent", of("consent"), waits);
  return figures.sort((left, right) => left.born - right.born);
};

const linksOf = (
  events: StoryEvent[],
  figureOf: ReadonlyMap<string, Figure>,
): Link[] => {
  const links = new Map<string, Link>();
  const between = new Map<string, number>();
  for (const event of events) {
    const from = figureOf.get(event.from)?.id ?? TASK;
    const to = figureOf.get(event.to)?.id ?? TASK;
    // What stays inside one figure has no way to go.
    if (from === to) continue;
    const id = `${from}|${to}|${event.layer}`;
    let link = links.get(id);
    if (!link) {
      const pair = [from, to].sort().join("|");
      const slot = between.get(pair) ?? 0;
      between.set(pair, slot + 1);
      link = {
        id,
        from,
        to,
        layer: event.layer,
        slot,
        events: [],
        times: [],
      };
      links.set(id, link);
    }
    link.events.push(event);
    link.times.push(event.at);
  }
  return [...links.values()];
};

/** The last thing that passed along a link by then. */
export const lastOn = (link: Link, at: number): StoryEvent | undefined => {
  return link.events[bisectRight(link.times, at) - 1];
};
