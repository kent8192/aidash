import { useQuery } from "@tanstack/react-query";
import { useMemo } from "react";
import { queries } from "../../api/queries";
import type { ArtifactRef, RunPhase } from "../../api/types";
import {
  formatBytes,
  formatCountdown,
  formatDuration,
  shortId,
} from "../../format";
import { useCopy, useI18n, type Locale } from "../../ui";
import { useWorkspace } from "../../workspaces/context";
import { useTask } from "../context";
import { taskWords, type TaskWords } from "../copy";
import type { Figure } from "./cast";
import { graphCopy, type GraphCopy } from "./copy";
import type { Look } from "./look";
import { newestArtifacts, type RunMoment } from "./moment";
import { sentenceOf, type Names, type Sentence } from "./sentences";
import { factsOf } from "./step-facts";
import { TASK, type Story, type StoryEvent } from "./story";
import { wentWell, type Step, type Turn } from "./turns";

/** What the picture says, in the person's language. */
export type Words = {
  /** What a figure is called; a stack also says how many `look` sees in it. */
  name: (figure: Figure, look?: Look) => string;
  /** What it does at a moment. */
  state: (figure: Figure, look: Look, at: number) => string;
  /** What stands below its name: what holds it up, or what it used so far. */
  note: (figure: Figure, look: Look, at: number) => string;
  /** What happened, as a sentence. */
  title: (event: StoryEvent) => string;
  /** The same in a word or two. */
  verb: (event: StoryEvent) => string;
  /** "posted ×3" */
  times: (what: string, count: number) => string;
  /** What is not there yet. */
  later: string;
  interrupted: string;
  tokens: (count: number) => string;
  /** The time of day, to the second. */
  clock: (at: number) => string;
  /** How long after the start of the Task it was. */
  elapsed: (at: number) => string;
  /** How long a call took and what it used, as far as `at` knows. */
  turn: (turn: Turn, at: number) => string;
  /** What a step did, to what, and how it went. */
  step: (step: Step, how?: { active?: boolean; times?: number }) => Sentence;
  /** How something ended, unless it simply went well. */
  result: (status: string | null) => string;
  /** Which revision of the Goal is in force; nothing while there is only one. */
  goal: (revision: number) => string;
  agentOf: (agent: string) => string;
};

export const useWords = (story: Story): Words => {
  const copy = useCopy(graphCopy);
  const task = useCopy(taskWords);
  const { locale } = useI18n();
  const { runName, personName, agentName } = useTask();
  const { workspace } = useWorkspace();
  const files = useQuery({
    ...queries.files(workspace.id),
    // Most Tasks tell of every file by its path.
    enabled: story.runs.some(({ steps }) =>
      steps.some((step) => {
        const { file, path } = factsOf(step);
        return file !== null && path === null;
      }),
    ),
  }).data;
  return useMemo(
    () =>
      wordsOf(story, {
        copy,
        task,
        locale,
        names: { runName, personName, agentName },
        fileName: (id) => files?.find((file) => file.id === id)?.path ?? null,
      }),
    [story, copy, task, locale, runName, personName, agentName, files],
  );
};

const wordsOf = (
  story: Story,
  {
    copy,
    task,
    locale,
    names: { runName, personName, agentName },
    fileName,
  }: {
    copy: GraphCopy;
    task: TaskWords;
    locale: Locale;
    names: Record<
      "runName" | "personName" | "agentName",
      (id: string) => string
    >;
    fileName: Names["file"];
  },
): Words => {
  // Counts such as 12.4K, which fit beside a node.
  const compact = new Intl.NumberFormat(locale, {
    notation: "compact",
    maximumFractionDigits: 1,
  });
  const list = new Intl.ListFormat(locale, { type: "unit", style: "short" });
  const { from, until } = story;
  const sameDay =
    new Date(from).toDateString() === new Date(until).toDateString();
  const clock = new Intl.DateTimeFormat(locale, {
    ...(!sameDay && { month: "numeric", day: "numeric" }),
    hour: "numeric",
    minute: "2-digit",
    second: "2-digit",
  });

  const nameOf = (id: string): string => {
    if (id === TASK) return task.aidash;
    const node = story.node.get(id);
    switch (node?.kind) {
      case "run":
        return runName(id);
      case "person":
        return personName(id);
      case "claim":
        return workOf(node.claim);
      case "artifact":
        return node.name;
      case "candidate":
        return copy.candidate(node.number);
      case "question":
        return copy.question;
      case "consent":
        return copy.consent;
      default:
        return id;
    }
  };
  const artifactName = ({ artifact_id }: Pick<ArtifactRef, "artifact_id">) =>
    nameOf(artifact_id);

  const known: Names = {
    artifact: (id) => {
      const node = story.node.get(id);
      return node?.kind === "artifact" ? node.name : null;
    },
    run: (id) => (story.node.get(id)?.kind === "run" ? runName(id) : null),
    // An Agent that nobody knows any more has only a piece of its id.
    agent: (id) => {
      const name = agentName(id);
      return name === shortId(id) ? null : name;
    },
    file: fileName,
  };
  const step: Words["step"] = (entry, how) =>
    sentenceOf(entry, { locale, names: known, ...how });

  const stateOf: Words["state"] = ({ members, crowd }, look, at) => {
    const [node] = members;
    switch (look.kind) {
      case "task":
        return copy.task[look.moment];
      case "person":
        return "";
      case "run":
        return momentOf(look.moment);
      case "claim": {
        const { state, grant } = look.moment;
        return state === "held"
          ? copy.claimLeft(formatCountdown(grant.until - at))
          : copy.claim[state];
      }
      case "artifact": {
        const shown =
          node.kind === "artifact"
            ? node.versions.find(({ version }) => version === look.version)
            : undefined;
        return shown
          ? `v${look.version}, ${formatBytes(shown.size_bytes, locale)}`
          : `v${look.version}`;
      }
      case "candidate":
        return task.candidate[look.status];
      case "question":
        if (look.pending) return copy.answerWanted;
        return look.answered ? copy.answered : copy.dropped;
      case "consent":
        if (look.pending) return copy.consentWanted;
        return look.allowed ? copy.allowed : copy.refused;
      case "crowd":
        if (crowd?.of === "run") return copy.busy(look.busy, look.entered);
        if (crowd?.of === "claim") return copy.held(look.busy);
        if (crowd?.of === "artifact") {
          const names = newestArtifacts(members, at)
            .slice(0, PREVIEWED)
            .map(({ name }) => fileOf(name));
          return copy.artifactPreview(
            names.join(", "),
            look.entered - names.length,
          );
        }
        return "";
    }
  };
  const momentOf = (moment: RunMoment): string => {
    switch (moment.state) {
      case "thinking":
        return moment.kind === "turn" ? copy.agent : task.wait.model_reply;
      case "acting":
        return step(moment.step, { active: true }).text;
      case "waiting":
        return task.wait[moment.reason];
      case "stalled":
        return copy.stalled;
      case "between":
        return copy.between;
      case "ended":
        return task.phase[moment.phase];
    }
  };
  const tokens = (count: number) => copy.tokens(compact.format(count));

  return {
    later: copy.later,
    interrupted: task.interrupted,
    step,
    times: copy.times,
    tokens,
    clock: (at) => clock.format(at),
    elapsed: (at) => copy.elapsed(formatDuration(at - from, locale)),
    turn: ({ from: start, until: end, input, output, bytes }, at) => {
      const parts = [
        formatDuration(
          Math.min(end ?? at, Math.max(at, start)) - start,
          locale,
        ),
      ];
      if (end !== null && end <= at) {
        if (input !== null || output !== null)
          parts.push(tokens((input ?? 0) + (output ?? 0)));
        if (bytes > 0) parts.push(copy.read(formatBytes(bytes, locale)));
      }
      return list.format(parts);
    },
    result: (status) =>
      !status || wentWell(status)
        ? ""
        : (copy.results[status.toLowerCase()] ?? status),
    goal: (revision) => (revision > 1 ? copy.revision(revision) : ""),
    agentOf: agentName,
    name: ({ crowd, members }, look) => {
      const [node] = members;
      if (!crowd)
        return node.kind === "task" ? story.task.title : nameOf(node.id);
      if (crowd.of === "run") return agentName(crowd.agent);
      if (crowd.of === "claim") return crowd.resource ?? copy.layers.claims;
      if (crowd.of === "artifact")
        return copy.artifactCrowd(
          crowd.group,
          look?.kind === "crowd" ? look.entered : members.length,
        );
      return copy.crowd(crowd.of);
    },
    state: stateOf,
    note: (figure, look, at) => {
      if (look.kind === "claim" || look.kind === "task") return "";
      if (look.kind !== "run") return stateOf(figure, look, at);
      const { moment, used } = look;
      if (
        moment.state === "acting" ||
        moment.state === "waiting" ||
        moment.state === "stalled"
      )
        return momentOf(moment);
      return used.input + used.output > 0
        ? tokens(used.input + used.output)
        : "";
    },
    title: (event) => {
      const from = nameOf(event.from);
      const to = nameOf(event.to);
      switch (event.verb) {
        case "asked_for":
          return copy.askedFor(from);
        case "revised_goal":
          return copy.revisedGoal(from, event.goal.revision);
        case "joined":
          return copy.joined(to);
        case "left":
          return copy.left[endOf(event.phase)](from);
        case "posted":
          if (event.message.recipient_run_ids?.includes(event.to))
            return copy.directed(from, to);
          return event.message.reply_to_id && event.to !== TASK
            ? copy.repliedTo(from, to)
            : copy.posted[event.message.board_kind ?? "plain"](from);
        case "peer_wait":
          return copy.peerWait(from, event.to === TASK ? "" : to);
        case "noticed":
          return `${to} · ${task.notices} · ${task.delivery[event.outcome]}`;
        case "interrupted":
          return `${to} · ${task.interrupted}`;
        case "read":
          return copy.readSource(to, from);
        case "claimed":
          return copy.claimed(from, to);
        case "released":
          return copy.released(from, to);
        case "lapsed":
          return copy.lapsed(from, to);
        case "published":
          return copy.published(
            from,
            artifactName({ artifact_id: event.to }),
            event.artifact.version,
          );
        case "submitted":
          return copy.submitted(from, numberOf(story, event.to));
        case "bundled":
          return copy.bundled(from, numberOf(story, event.to));
        case "judging":
          return copy.judging(event.judgment.number);
        case "judged": {
          const { number, verdict, state } = event.judgment;
          if (state === "inconclusive" || state === "discarded" || !verdict)
            return copy.withoutVerdict(number);
          switch (verdict.verdict) {
            case "accepted":
              return copy.accepted(number);
            case "defect_reported":
              return copy.defects(number, verdict.defects.length);
            case "needs_human_decision":
              return copy.undecided(number);
          }
          return "";
        }
        case "asked":
          return copy.asked(from);
        case "answered":
          return copy.answeredBy(from);
        case "needs_consent":
          return copy.needsConsent(from, operationOf(story, event.to));
        case "decided":
          return `${operationOf(story, event.from)}: ${
            isAllowed(story, event.from) ? copy.allowed : copy.refused
          }`;
      }
    },
    verb: (event) => {
      switch (event.verb) {
        case "peer_wait":
          return task.wait.peer;
        case "noticed":
          return task.delivery[event.outcome];
        case "interrupted":
          return task.interrupted;
        case "posted":
          return event.message.reply_to_id
            ? copy.verbs.replied
            : event.message.board_kind
              ? task.board[event.message.board_kind]
              : copy.verbs.posted;
        case "judged": {
          const { verdict, state } = event.judgment;
          if (state === "inconclusive" || state === "discarded" || !verdict)
            return copy.verbs.discarded;
          if (verdict.verdict === "accepted") return copy.verbs.accepted;
          return verdict.verdict === "defect_reported"
            ? copy.verbs.defects
            : copy.verbs.undecided;
        }
        case "decided":
          return isAllowed(story, event.from)
            ? copy.verbs.allowed
            : copy.verbs.refused;
        default:
          return copy.verbs[event.verb];
      }
    },
  };
};

/** How many names a stack of Artifacts shows. */
const PREVIEWED = 2;
/** The name of a file without the folders around it. */
const fileOf = (path: string): string =>
  path.split("/").filter(Boolean).at(-1) ?? path;

export const workOf = (claim: {
  resource_kind: string;
  resource_key: string;
}): string => {
  return `${claim.resource_kind} ${claim.resource_key}`;
};
const endOf = (
  phase: RunPhase,
): "retired" | "completed" | "stopped" | "failed" => {
  return phase === "completed" || phase === "stopped" || phase === "failed"
    ? phase
    : "retired";
};
const numberOf = ({ node }: Story, id: string): number => {
  const candidate = node.get(id);
  return candidate?.kind === "candidate" ? candidate.number : 0;
};
const operationOf = ({ node }: Story, id: string): string => {
  const consent = node.get(id);
  return consent?.kind === "consent" ? consent.approvals[0].call.operation : "";
};
const isAllowed = ({ node }: Story, id: string): boolean => {
  const consent = node.get(id);
  return consent?.kind === "consent" && consent.allowed;
};
