import { group, max, min } from "d3";
import type {
  Approval,
  Artifact,
  CompletionCandidate,
  GoalRevision,
  Judgment,
  Message,
  PeerWaitRegistration,
  NoticeDeliveryState,
  RunActivityItem,
  RunPhase,
  RunWaitReason,
  TaskDetail,
  TaskRun,
  TaskTimeline,
  WorkClaim,
} from "../../api/types.ts";
import { decisionOf } from "../../approvals/model.ts";
import { groupArtifacts } from "../artifacts-model.ts";
import { replacementOf } from "../candidates-model.ts";
import { LEASE_MS } from "../claims-model.ts";
import { addressedRuns } from "../conversation-model.ts";
import { noticeAt, noticesOf, type NoticeRecord } from "../notices.ts";
import { isPeerWait } from "../peer-wait.ts";
import { endedAt, isWorking } from "../model.ts";
import {
  readActivity,
  tallyOf,
  type Step,
  type Tally,
  type Turn,
} from "./turns.ts";

/** Everything that is recorded of one Task. */
export type Records = TaskTimeline & { approvals: Approval[] };

/** What the parts of a story can be told apart by, and left out by. */
export const layers = [
  "board",
  "claims",
  "artifacts",
  "judgment",
  "people",
  "runs",
] as const;
export type Layer = (typeof layers)[number];

/** All times are in milliseconds since the epoch. */
type Base = {
  id: string;
  /** When it enters the story. */
  born: number;
};
/** The id of the Task's own node. */
export const TASK = "task";
type TaskNode = Base & { kind: "task" };
type PersonNode = Base & { kind: "person" };
export type RunNode = Base & {
  kind: "run";
  run: TaskRun;
  /** When it left the Task; `null` while it takes part. */
  ended: number | null;
  /** Oldest first. */
  turns: Turn[];
  steps: Step[];
  waits: Wait[];
  notices: NoticeRecord[];
  interruptions: number[];
  tally: Tally;
  /**
   * From when on what the server says about it holds: the last thing that is
   * known. `null` once it left.
   */
  now: number | null;
};
type Wait = {
  from: number;
  until: number | null;
  reason: RunWaitReason;
  peer?: PeerWaitRegistration;
};
export type ClaimNode = Base & {
  kind: "claim";
  claim: WorkClaim;
  /** Oldest first. One ends before the next one starts. */
  grants: Grant[];
};
export type Grant = {
  generation: number;
  holder: string;
  from: number;
  /** When it ends unless it is renewed. */
  until: number;
  released: boolean;
  /** Only the newest grant keeps its row; how an earlier one ended is lost. */
  estimated: boolean;
};
export type ArtifactNode = Base & {
  kind: "artifact";
  name: string;
  /** Oldest first. */
  versions: [Artifact, ...Artifact[]];
};
export type CandidateNode = Base & {
  kind: "candidate";
  candidate: CompletionCandidate;
  /** Which submission of the Task it is. */
  number: number;
  /** Oldest first. */
  judgments: Judgment[];
  /** When its own Agent put another one in its place. */
  replaced: number | null;
};
/** What a Run or the Goal judge asked the people. */
export type QuestionNode = Base & {
  kind: "question";
  asker: string;
  text: string;
  /** Why only a person can tell; only the judge says so. */
  reason: string | null;
  /** When it stopped waiting; `null` while it waits. */
  settled: number | null;
  /** `null` too when nobody needed the answer any more. */
  answer: Message | null;
};
/** A call to an outside service that needs, or needed, a person's decision. */
export type ConsentNode = Base & {
  kind: "consent";
  asker: string;
  /** Oldest first: the consent, and what became of the call. */
  approvals: [Approval, ...Approval[]];
  settled: number | null;
  allowed: boolean;
};
export type StoryNode =
  | TaskNode
  | PersonNode
  | RunNode
  | ClaimNode
  | ArtifactNode
  | CandidateNode
  | QuestionNode
  | ConsentNode;

/** What happened, in the order in which causes come before effects. */
const verbs = [
  "asked_for",
  "revised_goal",
  "joined",
  "read",
  "posted",
  "peer_wait",
  "noticed",
  "interrupted",
  "claimed",
  "published",
  "released",
  "lapsed",
  "submitted",
  "bundled",
  "judging",
  "judged",
  "asked",
  "answered",
  "needs_consent",
  "decided",
  "left",
] as const;
export type StoryEvent = {
  /** Stays the same while the story goes on. */
  id: string;
  at: number;
  layer: Layer;
  from: string;
  to: string;
} & (
  | { verb: "asked_for" | "revised_goal"; goal: GoalRevision }
  | { verb: "joined" }
  | { verb: "left"; phase: RunPhase }
  | { verb: "posted"; message: Message }
  | {
      verb: "peer_wait";
      registration: PeerWaitRegistration;
      until: number | null;
    }
  | { verb: "noticed"; notice: NoticeRecord; outcome: NoticeDeliveryState }
  | { verb: "interrupted"; notice: NoticeRecord }
  | { verb: "read"; step: Step }
  | { verb: "claimed" | "released" | "lapsed"; grant: Grant }
  | { verb: "published"; artifact: Artifact }
  | { verb: "submitted" | "bundled" }
  | { verb: "judging" | "judged"; judgment: Judgment }
  | { verb: "asked" | "answered" | "needs_consent" | "decided" }
);

/** A moment that people look for. */
export type Landmark = {
  kind: "goal" | "claim" | "artifact" | "candidate" | "verdict";
  /** Tells apart those of one kind, where there can be several. */
  number: number | null;
  event: StoryEvent;
};

export type Story = {
  task: TaskDetail;
  from: number;
  /** When the Task ended; `null` while it is open. */
  closed: number | null;
  /** The last thing that is known. */
  until: number;
  /** In the order in which they enter. */
  nodes: StoryNode[];
  node: ReadonlyMap<string, StoryNode>;
  runs: RunNode[];
  events: StoryEvent[];
  landmarks: Landmark[];
};

const time = (value: string) => Date.parse(value);
const earliest = (times: readonly (number | null)[]): number | null =>
  min(times.filter((at) => at !== null)) ?? null;
const inOrder = <T>(list: readonly T[], at: (entry: T) => string): T[] =>
  [...list].sort((left, right) => time(at(left)) - time(at(right)));

/**
 * Turns the records of a Task into who takes part in it and what happens
 * between them. It reads no clock: a story of the same records is the same.
 */
export const tell = (records: Records): Story => {
  const { task, artifacts } = records;
  const messages = [...records.messages].sort(
    (a, b) =>
      time(a.created_at) - time(b.created_at) ||
      (a.task_seq ?? 0) - (b.task_seq ?? 0),
  );
  const candidates = inOrder(records.candidates, (entry) => entry.created_at);
  const judgments = [...records.judgments].sort((a, b) => a.number - b.number);
  const goals = [...task.goals].sort((a, b) => a.revision - b.revision);
  const from = time(task.created_at);
  const ended = endedAt(task, judgments);
  const closed = ended === null ? null : time(ended);
  const events: StoryEvent[] = [];
  /** Messages about something that has its own place in the story. */
  const told = new Set<string>();

  const questions = questionsOf(task, messages, candidates, judgments, closed);
  for (const { id, answer } of questions) {
    told.add(id);
    if (answer) told.add(answer.id);
  }
  const announced = group(
    messages.filter(({ board_kind }) => board_kind === "claim"),
    ({ claim_id }) => claim_id,
  );
  const claims = records.claims.map((claim) =>
    claimNode(claim, announced.get(claim.id) ?? [], closed),
  );
  const claimed = new Set(claims.map(({ id }) => id));
  for (const { id, board_kind, claim_id } of messages)
    if (
      (board_kind === "claim" && claim_id && claimed.has(claim_id)) ||
      (board_kind === "candidate_submitted" && candidates.length > 0) ||
      (board_kind === "judge_defect" &&
        judgments.some(
          ({ verdict }) => verdict?.verdict === "defect_reported",
        )) ||
      (board_kind === "goal_revised" && goals.length > 1)
    )
      told.add(id);

  const notices = noticesOf(records);
  const runs = runNodes(
    records,
    messages,
    claims,
    questions,
    notices,
    from,
    closed,
  );
  const runOf = new Map(runs.map((node) => [node.id, node]));
  const consents = consentsOf(records.approvals, task, runOf, closed);
  for (const { id, asker, born, settled } of consents) {
    runOf
      .get(asker)
      ?.waits.push({ from: born, until: settled, reason: "consent" });
    events.push({
      id: `needs_consent:${id}`,
      at: born,
      layer: "people",
      verb: "needs_consent",
      from: asker,
      to: id,
    });
    if (settled !== null)
      events.push({
        id: `decided:${id}`,
        at: settled,
        layer: "people",
        verb: "decided",
        from: id,
        to: asker,
      });
  }
  for (const node of runs) currentWait(node);

  const artifactNodes = groupArtifacts(artifacts).map(
    ({ id, versions }): ArtifactNode => {
      const [first, ...rest] = [...versions].reverse();
      return {
        kind: "artifact",
        id,
        name: versions[0].name,
        born: time(first.created_at),
        versions: [first, ...rest],
      };
    },
  );
  const candidateNodes = candidates.map((candidate, index): CandidateNode => {
    const next = replacementOf(candidate, candidates);
    return {
      kind: "candidate",
      id: candidate.id,
      born: time(candidate.created_at),
      candidate,
      number: index + 1,
      judgments: judgments.filter(
        ({ candidate_id }) => candidate_id === candidate.id,
      ),
      replaced: next && time(next.created_at),
    };
  });

  const people = new Map<string, PersonNode>();
  const person = (id: string, at: number): string => {
    const known = people.get(id);
    if (!known || at < known.born)
      people.set(id, { kind: "person", id, born: at });
    return id;
  };
  /** Who wrote it. Aidash speaks for the Task itself. */
  const authorOf = (message: Message | undefined, at: number): string => {
    if (message?.author_kind === "person") return person(message.author_id, at);
    return message?.author_kind === "run" && runOf.has(message.author_id)
      ? message.author_id
      : TASK;
  };

  for (const goal of goals) {
    const at = goal === goals[0] ? from : time(goal.created_at);
    events.push({
      id: `goal:${goal.revision}`,
      at,
      layer: "people",
      verb: goal === goals[0] ? "asked_for" : "revised_goal",
      from: person(task.requester_identity_id, from),
      to: TASK,
      goal,
    });
  }
  const written = new Map(messages.map((message) => [message.id, message]));
  for (const message of messages) {
    const at = time(message.created_at);
    const reply = message.reply_to_id
      ? written.get(message.reply_to_id)
      : undefined;
    const recipients = addressedRuns(message, reply);
    for (const id of recipients) if (!runOf.has(id)) recipients.delete(id);
    if (told.has(message.id) && !recipients.size) continue;
    const author = authorOf(message, at);
    if (reply?.author_kind === "person")
      recipients.add(person(reply.author_id, at));
    recipients.delete(author);
    if (!recipients.size) recipients.add(TASK);
    for (const to of recipients)
      events.push({
        id: to === TASK ? `posted:${message.id}` : `posted:${message.id}:${to}`,
        at,
        layer: "board",
        verb: "posted",
        from: author,
        to,
        message,
      });
  }
  for (const notice of notices) {
    if (!runOf.has(notice.run_id)) continue;
    const base = { from: TASK, to: notice.run_id, layer: "board" as const };
    const record = (outcome: NoticeDeliveryState, at: number) =>
      events.push({
        ...base,
        verb: "noticed",
        id: `notice:${notice.id}:${outcome}`,
        at,
        outcome,
        notice: noticeAt(notice, at),
      });
    const created = time(notice.created_at);
    const presented = notice.presented_at ? time(notice.presented_at) : null;
    if (notice.delivery_state === "downgraded") record("downgraded", created);
    else if (presented !== created)
      record(presented === null ? notice.delivery_state : "pending", created);
    if (notice.interrupted_at) {
      const at = time(notice.interrupted_at);
      events.push({
        ...base,
        verb: "interrupted",
        id: `interrupted:${notice.id}`,
        at,
        notice: noticeAt(notice, at),
      });
    }
    if (presented !== null) record("presented", presented);
  }
  for (const { id, asker, born, answer, settled } of questions) {
    events.push({
      id: `asked:${id}`,
      at: born,
      layer: "people",
      verb: "asked",
      from: asker,
      to: id,
    });
    if (answer && settled !== null)
      events.push({
        id: `answered:${id}`,
        at: settled,
        layer: "people",
        verb: "answered",
        from: authorOf(answer, settled),
        to: id,
      });
  }
  for (const { id, versions } of artifactNodes)
    for (const artifact of versions)
      events.push({
        id: `published:${id}@${artifact.version}`,
        at: time(artifact.created_at),
        layer: "artifacts",
        verb: "published",
        from: runOf.has(artifact.author_run_id) ? artifact.author_run_id : TASK,
        to: id,
        artifact,
      });
  const published = new Set(artifactNodes.map(({ id }) => id));
  for (const { id, born, candidate, judgments: judged } of candidateNodes) {
    events.push({
      id: `submitted:${id}`,
      at: born,
      layer: "judgment",
      verb: "submitted",
      from: runOf.has(candidate.submitter_run_id)
        ? candidate.submitter_run_id
        : TASK,
      to: id,
    });
    for (const { artifact_id } of candidate.artifact_versions)
      if (published.has(artifact_id))
        events.push({
          id: `bundled:${id}:${artifact_id}`,
          at: born,
          layer: "artifacts",
          verb: "bundled",
          from: artifact_id,
          to: id,
        });
    for (const judgment of judged) {
      const judge = runOf.has(judgment.judge_run_id)
        ? judgment.judge_run_id
        : TASK;
      events.push({
        id: `judging:${judgment.id}`,
        at: time(judgment.started_at),
        layer: "judgment",
        verb: "judging",
        from: id,
        to: judge,
        judgment,
      });
      if (judgment.settled_at)
        events.push({
          id: `judged:${judgment.id}`,
          at: time(judgment.settled_at),
          layer: "judgment",
          verb: "judged",
          from: judge,
          to: id,
          judgment,
        });
    }
  }
  for (const { id, born, ended, run, steps, waits } of runs) {
    for (const { from, until, peer } of waits) {
      if (!peer) continue;
      const targets = new Set<string>();
      for (const condition of peer.any_of) {
        if (condition.kind === "message_from" && runOf.has(condition.run_id))
          targets.add(condition.run_id);
        if (
          condition.kind === "artifact" &&
          published.has(condition.artifact_id)
        )
          targets.add(condition.artifact_id);
        if (
          condition.kind === "claim_released" &&
          claimed.has(condition.claim_id)
        )
          targets.add(condition.claim_id);
      }
      if (!targets.size) targets.add(TASK);
      for (const to of targets)
        events.push({
          id: `peer_wait:${id}:${from}:${to}`,
          at: from,
          from: id,
          to,
          layer: "runs",
          verb: "peer_wait",
          registration: peer,
          until,
        });
    }
    events.push({
      id: `joined:${id}`,
      at: born,
      layer: "runs",
      verb: "joined",
      from: TASK,
      to: id,
    });
    if (ended !== null)
      events.push({
        id: `left:${id}`,
        at: ended,
        layer: "runs",
        verb: "left",
        from: id,
        to: TASK,
        phase: run.phase,
      });
    for (const step of steps) {
      const source = step.payload.artifact_id;
      if (
        step.kind === "source_read" &&
        typeof source === "string" &&
        published.has(source)
      )
        events.push({
          id: `read:${step.id}`,
          at: step.from,
          layer: "artifacts",
          verb: "read",
          from: source,
          to: id,
          step,
        });
    }
  }
  const granted = claims.flatMap((node) =>
    node.grants.map((grant) => ({ id: node.id, grant })),
  );
  for (const { id, grant } of granted)
    events.push({
      id: `claimed:${id}:${grant.generation}`,
      at: grant.from,
      layer: "claims",
      verb: "claimed",
      from: runOf.has(grant.holder) ? grant.holder : TASK,
      to: id,
      grant,
    });

  const known = [
    ...events.map(({ at }) => at),
    ...runs.flatMap(({ turns, steps, waits }) =>
      [...turns, ...steps, ...waits].map((span) => span.until ?? span.from),
    ),
  ];
  const until = Math.max(from, closed ?? from, max(known) ?? from);
  if (closed === null)
    for (const node of runs) if (node.ended === null) node.now = until;
  // A lease that ends later may still be renewed.
  for (const { id, grant } of granted)
    if (grant.until <= until)
      events.push({
        id: `ended:${id}:${grant.generation}`,
        at: grant.until,
        layer: "claims",
        verb: grant.released ? "released" : "lapsed",
        from: runOf.has(grant.holder) ? grant.holder : TASK,
        to: id,
        grant,
      });
  events.sort(
    (left, right) =>
      left.at - right.at ||
      verbs.indexOf(left.verb) - verbs.indexOf(right.verb),
  );

  const nodes: StoryNode[] = [
    { kind: "task" as const, id: TASK, born: from },
    ...people.values(),
    ...runs,
    ...claims,
    ...artifactNodes,
    ...candidateNodes,
    ...questions,
    ...consents,
  ].sort((left, right) => left.born - right.born);
  return {
    task,
    from,
    closed,
    until,
    nodes,
    node: new Map(nodes.map((node) => [node.id, node])),
    runs,
    events,
    landmarks: landmarksOf(events),
  };
};

const questionsOf = (
  task: TaskDetail,
  messages: Message[],
  candidates: CompletionCandidate[],
  judgments: Judgment[],
  closed: number | null,
): QuestionNode[] => {
  const waiting = new Set(
    task.runs
      .filter(({ wait_reason }) => wait_reason === "human_question")
      .map(({ id }) => id),
  );
  const runPosts = new Set(
    messages.filter((m) => m.author_kind === "run").map((m) => m.id),
  );
  const questions: QuestionNode[] = [];
  for (const message of [...messages].reverse()) {
    if (
      message.board_kind !== "question" ||
      message.author_kind !== "run" ||
      message.recipient_run_ids?.length ||
      (message.reply_to_id && runPosts.has(message.reply_to_id))
    )
      continue;
    // A Run waits for one answer at a time: the one to its last question.
    const open = waiting.delete(message.author_id);
    const answer = open
      ? undefined
      : messages.find(
          (reply) =>
            reply.reply_to_id === message.id && reply.author_kind === "person",
        );
    // What no person answered was for the Run's peers.
    if (!answer && !open) continue;
    questions.push({
      kind: "question",
      id: message.id,
      born: time(message.created_at),
      asker: message.author_id,
      text: message.body,
      reason: null,
      settled: answer ? time(answer.created_at) : closed,
      answer: answer ?? null,
    });
  }
  for (const judgment of judgments) {
    const { verdict } = judgment;
    if (
      judgment.state !== "adopted" ||
      verdict?.verdict !== "needs_human_decision"
    )
      continue;
    const born = time(judgment.settled_at ?? judgment.started_at);
    const next = judgments.find(
      ({ candidate_id, number }) =>
        candidate_id === judgment.candidate_id && number > judgment.number,
    );
    const open =
      !next &&
      candidates.find(({ id }) => id === judgment.candidate_id)?.status ===
        "needs_human_decision";
    const resumed = next
      ? time(next.started_at)
      : (closed ?? (open ? null : time(task.updated_at)));
    const answer = open
      ? undefined
      : messages.find(
          (message) =>
            message.author_kind === "person" &&
            time(message.created_at) >= born &&
            (resumed === null || time(message.created_at) <= resumed),
        );
    questions.push({
      kind: "question",
      id: `question:${judgment.id}`,
      born,
      asker: judgment.judge_run_id,
      text: verdict.question,
      reason: verdict.reason,
      settled: answer ? time(answer.created_at) : resumed,
      answer: answer ?? null,
    });
  }
  return questions;
};

const claimNode = (
  claim: WorkClaim,
  /** The Board's entries about it, one for each grant. */
  announced: Message[],
  closed: number | null,
): ClaimNode => {
  const from = time(claim.initial_granted_at);
  // The row tells about its newest grant only.
  const earlier = announced.filter(
    ({ created_at }) => time(created_at) < from - 1000,
  );
  const grants: Grant[] = earlier.map((message, index) => {
    const start = time(message.created_at);
    const next = earlier[index + 1];
    return {
      generation: Math.max(1, claim.claim_generation - earlier.length + index),
      holder: message.author_kind === "run" ? message.author_id : "",
      from: start,
      until: Math.min(start + LEASE_MS, next ? time(next.created_at) : from),
      released: false,
      estimated: true,
    };
  });
  grants.push({
    generation: claim.claim_generation,
    holder: claim.holder_run_id,
    from,
    until: Math.max(
      from,
      earliest([
        claim.released_at ? time(claim.released_at) : null,
        time(claim.expires_at),
        time(claim.hard_cap_at),
        closed,
      ]) ?? from,
    ),
    released: claim.released_at !== null,
    estimated: false,
  });
  return { kind: "claim", id: claim.id, born: grants[0].from, claim, grants };
};

const runNodes = (
  { task, artifacts, candidates, judgments, activities }: Records,
  messages: Message[],
  claims: ClaimNode[],
  questions: QuestionNode[],
  notices: NoticeRecord[],
  from: number,
  closed: number | null,
): RunNode[] => {
  // No row says when a Run started, but everything that it did does.
  const traces = new Map<string, number[]>();
  const trace = (run: string, at: number) => {
    const known = traces.get(run);
    if (known) known.push(at);
    else traces.set(run, [at]);
  };
  for (const message of messages) {
    if (message.author_kind === "run")
      trace(message.author_id, time(message.created_at));
    for (const id of message.recipient_run_ids ?? [])
      trace(id, time(message.created_at));
  }
  const byRun = group(notices, (n) => n.run_id);
  for (const notice of notices) {
    trace(notice.run_id, time(notice.created_at));
    if (notice.presented_at) trace(notice.run_id, time(notice.presented_at));
    if (notice.interrupted_at)
      trace(notice.run_id, time(notice.interrupted_at));
  }
  for (const run of task.runs)
    if (run.peer_wait) trace(run.id, time(run.peer_wait.registered_at));
  for (const { grants } of claims)
    for (const { holder, from: start } of grants) trace(holder, start);
  for (const { author_run_id, created_at } of artifacts)
    trace(author_run_id, time(created_at));
  for (const { submitter_run_id, created_at } of candidates)
    trace(submitter_run_id, time(created_at));
  for (const { judge_run_id, started_at, settled_at } of judgments) {
    trace(judge_run_id, time(started_at));
    if (settled_at) trace(judge_run_id, time(settled_at));
  }
  const rows = new Map<string, RunActivityItem[]>();
  for (const row of activities) {
    trace(row.run_id, time(row.started_at));
    if (row.finished_at) trace(row.run_id, time(row.finished_at));
    const known = rows.get(row.run_id);
    if (known) known.push(row);
    else rows.set(row.run_id, [row]);
  }

  return task.runs.map((run): RunNode => {
    const seen = [...(traces.get(run.id) ?? []), time(run.last_progress_at)];
    const born = Math.max(from, min(seen) ?? from);
    const last = Math.max(born, max(seen) ?? born);
    const ended = isWorking(run)
      ? null
      : // A Run that was stopped with its Task was there until then.
        run.phase === "stopped"
        ? Math.max(last, closed ?? last)
        : last;
    const { turns, steps } = readActivity(rows.get(run.id) ?? [], ended);
    return {
      kind: "run",
      id: run.id,
      born,
      run,
      ended,
      turns,
      steps,
      notices: byRun.get(run.id) ?? [],
      interruptions: (byRun.get(run.id) ?? [])
        .flatMap((n) => (n.interrupted_at ? [time(n.interrupted_at)] : []))
        .sort((a, b) => a - b),
      waits: questions
        .filter(
          ({ asker }) => asker === run.id && run.role_kind !== "goal_judge",
        )
        .map(({ born: asked, settled }) => ({
          from: asked,
          until: settled,
          reason: "human_question",
        })),
      tally: tallyOf(turns, steps),
      now: null,
    };
  });
};

/** Adds what the Run waits for now, where nothing else in the story tells. */
const currentWait = ({ run, turns, steps, waits, born }: RunNode): void => {
  const peerWaits = new Map<number, Wait>();
  for (const step of steps) {
    if (step.kind !== "coordination_call") continue;
    const { peer_wait, resolved_at } = step.payload;
    if (!isPeerWait(peer_wait) || typeof resolved_at !== "string") continue;
    const from = time(peer_wait.registered_at);
    const until = time(resolved_at);
    if (until >= from)
      peerWaits.set(from, { from, until, reason: "peer", peer: peer_wait });
  }
  if (run.peer_wait && isWorking(run)) {
    const from = time(run.peer_wait.registered_at);
    peerWaits.set(from, {
      from,
      until: null,
      reason: "peer",
      peer: run.peer_wait,
    });
  }
  waits.push(...peerWaits.values());
  const reason =
    run.wait_reason ?? (run.wait_detail === "peer_wait" ? "peer" : null);
  if (reason && !waits.some((wait) => wait.until === null))
    waits.push({
      from: Math.max(born, turns.at(-1)?.until ?? time(run.last_progress_at)),
      until: null,
      reason,
    });
  waits.sort((left, right) => left.from - right.from);
};

const consentsOf = (
  approvals: Approval[],
  task: TaskDetail,
  runs: ReadonlyMap<string, RunNode>,
  closed: number | null,
): ConsentNode[] => {
  const calls = new Map<string, Approval[]>();
  for (const approval of inOrder(approvals, (entry) => entry.created_at))
    if (approval.task_id === task.id && runs.has(approval.run_id))
      calls.set(approval.operation_id, [
        ...(calls.get(approval.operation_id) ?? []),
        approval,
      ]);
  return [...calls].map(([operation, found]): ConsentNode => {
    const [first, ...rest] = found;
    const born = time(first.created_at);
    const open = found.some((approval) => decisionOf(approval) !== null);
    return {
      kind: "consent",
      id: `consent:${operation}`,
      born,
      asker: first.run_id,
      approvals: [first, ...rest],
      settled: open
        ? closed
        : Math.max(born, decidedAt(found, runs.get(first.run_id)) ?? born),
      allowed: found.every((approval) =>
        approval.kind === "consent"
          ? approval.status === "approved"
          : !["stopped", "definitely_not_sent"].includes(approval.state),
      ),
    };
  });
};
/**
 * No row says when a person decided. The call left right after a consent, and
 * after a refusal the Run went on without it.
 */
const decidedAt = (
  approvals: Approval[],
  run: RunNode | undefined,
): number | null => {
  const sent = approvals.flatMap((approval) =>
    approval.kind === "operation"
      ? [approval.dependent_work_stopped_at ?? approval.dispatched_at]
      : [],
  );
  const known = earliest(sent.map((at) => (at === null ? null : time(at))));
  if (known !== null) return known;
  const asked = time(approvals[0].created_at);
  return (
    run?.turns.find(({ from }) => from > asked)?.from ?? run?.ended ?? null
  );
};

const landmarksOf = (events: StoryEvent[]): Landmark[] => {
  const landmarks: Landmark[] = [];
  const first = (kind: Landmark["kind"], event: StoryEvent) => {
    if (!landmarks.some((landmark) => landmark.kind === kind))
      landmarks.push({ kind, number: null, event });
  };
  let candidates = 0;
  for (const event of events) {
    switch (event.verb) {
      case "asked_for":
      case "revised_goal":
        landmarks.push({ kind: "goal", number: event.goal.revision, event });
        break;
      case "claimed":
        first("claim", event);
        break;
      case "published":
        first("artifact", event);
        break;
      case "submitted":
        candidates += 1;
        landmarks.push({ kind: "candidate", number: candidates, event });
        break;
      case "judged":
        landmarks.push({
          kind: "verdict",
          number: event.judgment.number,
          event,
        });
        break;
      default:
    }
  }
  return landmarks;
};

/** Whether stepping through the story halts here; the rest only goes with it. */
export const isStop = ({ verb }: StoryEvent): boolean => {
  return verb !== "bundled" && verb !== "read";
};
/** The layer without which a node has no place in the picture. */
export const layerOf = (node: StoryNode): Layer | null => {
  switch (node.kind) {
    case "claim":
      return "claims";
    case "artifact":
      return "artifacts";
    case "candidate":
      return "judgment";
    case "question":
    case "consent":
      return "people";
    case "run":
      return node.run.role_kind === "goal_judge" ? "judgment" : null;
    case "task":
    case "person":
      return null;
  }
};
