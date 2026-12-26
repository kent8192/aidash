// The Playbook document (#1497, contract §1): a reusable way of working kept
// in the Registry. A Playbook holds several Tasks in Task Plan form, each with
// its own team written as seats. This module is pure: it parses, checks, and
// turns seats into placeholders so the existing Topology checks can run.
import { checkDocument, validDuty } from "./edit-model.ts";
import type {
  DocumentDuty,
  LoadBalancing,
  Link,
  Topology,
  Member,
} from "./document.ts";

export const MAX_DOCUMENT_BYTES = 1024 * 1024;
export const DESCRIPTION_MAX = 4000;
export const GOAL_EXAMPLE_MAX = 4000;
export const INSTRUCTION_MAX = 2000;
export const TEXT_MAX = 500;
export const TASKS_MAX = 32;
export const INPUTS_MAX = 16;
export const INPUT_NAME_MAX = 64;

export type SeatKind = "agent" | "external_agent" | "any" | "person" | "node";
export type Harness = "claude_code" | "codex" | "antigravity";
export const SEAT_KINDS: SeatKind[] = [
  "agent",
  "external_agent",
  "any",
  "person",
  "node",
];
export const HARNESSES: Harness[] = ["claude_code", "codex", "antigravity"];

/** One seat of a Task's team. A seat without `ref` is an Open Seat. */
export type Seat = {
  id: string;
  kind: SeatKind;
  ref?: string;
  agent?: string;
  harness?: Harness;
  description?: string;
  why: string;
  model?: string;
  instruction?: string;
};
/** A Task's team: seats in place of Participants, the rest as a Topology. */
export type PlaybookTopology = {
  participants: Seat[];
  threads: Link[];
  entry_points: string[];
  exit_points: string[];
  why_entry_exit: string;
  load_balancing?: LoadBalancing[];
  duties?: DocumentDuty[];
};
export type Confirmation = "conductor" | { exit_point: string };
export type TaskDependency = {
  producer: string;
  result: string;
  confirmed_by: Confirmation;
};
export type PlaybookTask = {
  id: string;
  parent?: string | null;
  deliverable: string;
  completion_criteria: string;
  required_byproducts?: string[];
  dependencies?: TaskDependency[];
  topology?: PlaybookTopology | null;
};
export type PlaybookInput = { name: string; description: string };
export type Playbook = {
  description: string;
  inputs?: PlaybookInput[];
  goal_example?: string;
  tasks: PlaybookTask[];
};
/** One Registry entry as a Playbook file carries it (#1498). */
export type PlaybookFile = {
  id: string;
  version: string;
  name: Record<string, string>;
  description: Record<string, string>;
  config: Playbook;
};
/** A rule the document breaks, with the path the server uses. */
export type Violation = {
  rule?: string;
  /** The server's machine-readable code, e.g. `agent_missing`. */
  code?: string;
  path: string;
  message: string;
};

const record = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);
const text = (value: unknown, fallback = "") =>
  typeof value === "string" ? value : fallback;
const list = (value: unknown): unknown[] => (Array.isArray(value) ? value : []);
/** Rule lengths count characters, not bytes (contract §1). */
export const chars = (value: string) => [...value].length;
export const bytes = (value: string) => new TextEncoder().encode(value).length;

const isSeatKind = (value: unknown): value is SeatKind =>
  typeof value === "string" && SEAT_KINDS.includes(value as SeatKind);
const isHarness = (value: unknown): value is Harness =>
  typeof value === "string" && HARNESSES.includes(value as Harness);

function editableSeat(value: unknown): Seat | null {
  if (!record(value) || typeof value.id !== "string") return null;
  const seat: Seat = {
    id: value.id,
    kind: isSeatKind(value.kind) ? value.kind : "agent",
    why: text(value.why),
  };
  if (typeof value.ref === "string" && value.ref) seat.ref = value.ref;
  if (typeof value.agent === "string") seat.agent = value.agent;
  if (isHarness(value.harness)) seat.harness = value.harness;
  if (typeof value.description === "string")
    seat.description = value.description;
  if (typeof value.model === "string" && value.model) seat.model = value.model;
  if (typeof value.instruction === "string")
    seat.instruction = value.instruction;
  return seat;
}

function editableDep(value: unknown): TaskDependency | null {
  if (!record(value) || typeof value.producer !== "string") return null;
  return {
    producer: value.producer,
    result: text(value.result),
    confirmed_by: editableConfirmation(value.confirmed_by),
  };
}

function editableConfirmation(value: unknown): Confirmation {
  if (record(value) && typeof value.exit_point === "string")
    return { exit_point: value.exit_point };
  return "conductor";
}

function editableTopology(value: unknown): PlaybookTopology | null {
  if (!record(value)) return null;
  const seats = list(value.participants)
    .map((seat) => editableSeat(seat))
    .filter((seat): seat is Seat => seat !== null);
  return {
    participants: seats,
    threads: list(value.threads) as Link[],
    entry_points: list(value.entry_points).filter(
      (id): id is string => typeof id === "string",
    ),
    exit_points: list(value.exit_points).filter(
      (id): id is string => typeof id === "string",
    ),
    why_entry_exit: text(value.why_entry_exit),
    ...(Array.isArray(value.load_balancing)
      ? { load_balancing: value.load_balancing as LoadBalancing[] }
      : {}),
    ...(Array.isArray(value.duties)
      ? { duties: value.duties.filter(validDuty) }
      : {}),
  };
}

/**
 * Read a document for editing. It keeps fields a person is still typing, so it
 * accepts an incomplete Playbook as long as the top level and Task ids exist.
 * It returns `null` only when the document is not a Playbook at all.
 */
export function editablePlaybook(value: unknown): Playbook | null {
  if (!record(value) || !Array.isArray(value.tasks)) return null;
  const tasks: PlaybookTask[] = [];
  for (const original of value.tasks) {
    if (!record(original) || typeof original.id !== "string") return null;
    const topology = editableTopology(original.topology);
    tasks.push({
      id: original.id,
      ...(typeof original.parent === "string" && original.parent
        ? { parent: original.parent }
        : {}),
      deliverable: text(original.deliverable),
      completion_criteria: text(original.completion_criteria),
      ...(Array.isArray(original.required_byproducts)
        ? {
            required_byproducts: original.required_byproducts.filter(
              (item): item is string => typeof item === "string",
            ),
          }
        : {}),
      dependencies: list(original.dependencies)
        .map(editableDep)
        .filter((dep): dep is TaskDependency => dep !== null),
      topology,
    });
  }
  return {
    description: text(value.description),
    inputs: list(value.inputs)
      .filter(record)
      .map((input) => ({
        name: text(input.name),
        description: text(input.description),
      })),
    ...(typeof value.goal_example === "string"
      ? { goal_example: value.goal_example }
      : {}),
    tasks,
  };
}

/** Parse a Playbook file, refusing anything over 1 MiB before parsing. */
export function decodePlaybook(source: string): Playbook | null {
  if (bytes(source) > MAX_DOCUMENT_BYTES) return null;
  try {
    return editablePlaybook(JSON.parse(source));
  } catch {
    return null;
  }
}

const add = (
  violations: Violation[],
  path: string,
  message: string,
  rule = "form",
) => violations.push({ rule, path, message });

function seatViolations(
  violations: Violation[],
  taskPath: string,
  seat: Seat,
  index: number,
  seen: Set<string>,
) {
  const where = `${taskPath}/topology/participants/${seat.id || index}`;
  if (!seat.id.trim()) add(violations, `${where}/id`, "Give the seat an id.");
  else if (seen.has(seat.id))
    add(violations, `${where}/id`, "Each seat id must be unique in its Task.");
  else seen.add(seat.id);
  if (!isSeatKind(seat.kind))
    add(
      violations,
      `${where}/kind`,
      "Choose agent, external_agent, any, person or node.",
    );
  const ref = seat.ref?.trim() ?? "";
  if (seat.kind === "any" && ref)
    add(
      violations,
      `${where}/ref`,
      "An any seat is an Open Seat; leave the recommendation empty.",
    );
  if (
    seat.agent !== undefined &&
    (seat.kind !== "node" || !ref || !seat.agent.trim())
  )
    add(
      violations,
      `${where}/agent`,
      "Name a remote Agent only on a Node seat with a Node address.",
    );
  if (seat.harness && !["external_agent", "any"].includes(seat.kind))
    add(
      violations,
      `${where}/harness`,
      "Only an External Agent or any seat may name a harness.",
    );
  if (seat.model && seat.kind !== "agent")
    add(
      violations,
      `${where}/model`,
      "Only an Agent seat may name a fallback model.",
    );
  if (!ref && !seat.description?.trim())
    add(
      violations,
      `${where}/description`,
      "Describe the seat when it recommends no Agent, so someone can fill it.",
    );
  if (seat.description !== undefined && chars(seat.description) > TEXT_MAX)
    add(
      violations,
      `${where}/description`,
      `Keep the seat description to ${TEXT_MAX} characters.`,
    );
  if (!seat.why.trim())
    add(violations, `${where}/why`, "Give a reason of 1–500 characters.");
  else if (chars(seat.why) > TEXT_MAX)
    add(
      violations,
      `${where}/why`,
      `Keep the reason to ${TEXT_MAX} characters.`,
    );
  if (
    seat.instruction !== undefined &&
    chars(seat.instruction) > INSTRUCTION_MAX
  )
    add(
      violations,
      `${where}/instruction`,
      `Keep the instruction to ${INSTRUCTION_MAX} characters.`,
    );
}

/** The placeholder Participant the existing Topology checks see for a seat. */
export function placeholderMember(seat: Seat): Member {
  const ref = seat.ref ?? "";
  const why = seat.why;
  const kind = seat.kind === "any" ? "agent" : seat.kind;
  if (kind === "node" && seat.agent)
    return { id: seat.id, why, node: ref, agent: seat.agent };
  return { id: seat.id, why, [kind]: ref } as Member;
}
/** A Task's team as a Topology the Graph View can draw and check. */
export function playbookTopology(task: PlaybookTask): Topology {
  const team = task.topology;
  if (!team)
    return {
      participants: [],
      threads: [],
      entry_points: [],
      exit_points: [],
      why_entry_exit: "",
    };
  return {
    participants: team.participants.map(placeholderMember),
    threads: team.threads,
    entry_points: team.entry_points,
    exit_points: team.exit_points,
    why_entry_exit: team.why_entry_exit,
    ...(team.load_balancing ? { load_balancing: team.load_balancing } : {}),
    ...(team.duties ? { duties: team.duties } : {}),
  };
}

function teamViolations(
  violations: Violation[],
  task: PlaybookTask,
  taskPath: string,
) {
  if (!task.topology) {
    add(violations, `${taskPath}/topology`, "Give the Task a team.");
    return;
  }
  const seen = new Set<string>();
  task.topology.participants.forEach((seat, index) =>
    seatViolations(violations, taskPath, seat, index, seen),
  );
  const topology = playbookTopology(task);
  for (const message of checkDocument(JSON.stringify(topology))) {
    add(violations, `${taskPath}/topology`, message, "topology");
  }
  for (const [index, entry] of (task.topology.load_balancing ?? []).entries()) {
    const where = `${taskPath}/topology/load_balancing/${index}`;
    if (entry.source !== undefined)
      add(
        violations,
        `${where}/source`,
        "A Playbook names no Work Queue source; the items come from the request.",
      );
    const scaling = entry.scaling as Record<string, unknown> | undefined;
    if (scaling?.max_concurrency !== undefined)
      add(
        violations,
        `${where}/scaling/max_concurrency`,
        "A person sets concurrency through the queue limit control; omit it here.",
      );
    if (scaling?.why_limit !== undefined)
      add(
        violations,
        `${where}/scaling/why_limit`,
        "A person sets concurrency through the queue limit control; omit it here.",
      );
  }
}

/** Every rule the contract gives for a Playbook document. */
export function playbookViolations(
  playbook: Playbook,
  size = bytes(JSON.stringify(playbook)),
): Violation[] {
  const violations: Violation[] = [];
  if (size > MAX_DOCUMENT_BYTES)
    add(
      violations,
      "",
      "The Playbook is larger than 1 MiB as JSON.",
      "document_size",
    );
  if (!playbook.description.trim())
    add(violations, "/description", "Describe when the Playbook suits.");
  else if (chars(playbook.description) > DESCRIPTION_MAX)
    add(
      violations,
      "/description",
      `Keep the description to ${DESCRIPTION_MAX} characters.`,
    );
  const inputs = playbook.inputs ?? [];
  if (inputs.length > INPUTS_MAX)
    add(violations, "/inputs", `Use at most ${INPUTS_MAX} inputs.`);
  inputs.forEach((input, index) => {
    const where = `/inputs/${index}`;
    if (!input.name.trim() || chars(input.name) > INPUT_NAME_MAX)
      add(
        violations,
        `${where}/name`,
        `Name the input in 1–${INPUT_NAME_MAX} characters.`,
      );
    if (!input.description.trim() || chars(input.description) > TEXT_MAX)
      add(
        violations,
        `${where}/description`,
        `Describe the input in 1–${TEXT_MAX} characters.`,
      );
  });
  if (
    playbook.goal_example !== undefined &&
    chars(playbook.goal_example) > GOAL_EXAMPLE_MAX
  )
    add(
      violations,
      "/goal_example",
      `Keep the example Goal to ${GOAL_EXAMPLE_MAX} characters.`,
    );
  if (!playbook.tasks.length || playbook.tasks.length > TASKS_MAX) {
    add(violations, "/tasks", `Use 1 to ${TASKS_MAX} Tasks.`);
    return violations;
  }
  const ids = new Set<string>();
  for (const task of playbook.tasks) {
    const taskPath = `/tasks/${task.id}`;
    if (!task.id.trim())
      add(violations, `${taskPath}/id`, "Give the Task an id.");
    else if (ids.has(task.id))
      add(violations, `${taskPath}/id`, "Each Task id must be unique.");
    else ids.add(task.id);
    if (!task.deliverable.trim())
      add(violations, `${taskPath}/deliverable`, "Name the deliverable.");
    if (!task.completion_criteria.trim())
      add(
        violations,
        `${taskPath}/completion_criteria`,
        "Say when the Task is complete.",
      );
  }
  const byId = new Map(playbook.tasks.map((task) => [task.id, task]));
  for (const task of playbook.tasks) {
    const taskPath = `/tasks/${task.id}`;
    if (task.parent && !byId.has(task.parent))
      add(
        violations,
        `${taskPath}/parent`,
        "The parent must name a Task in this Playbook.",
      );
    const seen = new Set<string>();
    (task.dependencies ?? []).forEach((dependency, index) => {
      const where = `${taskPath}/dependencies/${index}`;
      if (!byId.has(dependency.producer))
        add(
          violations,
          `${where}/producer`,
          "The producer must name a Task in this Playbook.",
        );
      if (!dependency.result.trim())
        add(violations, `${where}/result`, "Name the required result.");
      else if (seen.has(`${dependency.producer}\u0000${dependency.result}`))
        add(
          violations,
          where,
          "Declare each result from the same producer once.",
        );
      else seen.add(`${dependency.producer}\u0000${dependency.result}`);
    });
    teamViolations(violations, task, taskPath);
  }
  for (const cycle of cycles(playbook.tasks))
    add(
      violations,
      `/tasks/${cycle[0]}`,
      "Tasks may not depend on themselves: " + cycle.join(" → "),
      "cycle",
    );
  return violations;
}

/** Each cycle through `parent` or a dependency, as the Task ids it visits. */
function cycles(tasks: PlaybookTask[]): string[][] {
  const edges = new Map<string, string[]>();
  for (const task of tasks) {
    const targets = [
      ...(task.parent ? [task.parent] : []),
      ...(task.dependencies ?? []).map((dependency) => dependency.producer),
    ];
    edges.set(task.id, targets);
  }
  const found: string[][] = [];
  const state = new Map<string, "open" | "done">();
  const stack: string[] = [];
  const visit = (id: string) => {
    if (state.get(id) === "done") return;
    if (state.get(id) === "open") {
      const at = stack.indexOf(id);
      found.push([...stack.slice(at), id]);
      return;
    }
    state.set(id, "open");
    stack.push(id);
    for (const next of edges.get(id) ?? []) visit(next);
    stack.pop();
    state.set(id, "done");
  };
  for (const task of tasks) visit(task.id);
  return found;
}

/** Every Open Seat of the Playbook, as (Task id, seat id). */
export function openSeats(playbook: Playbook): [string, string][] {
  return playbook.tasks.flatMap((task) =>
    (task.topology?.participants ?? [])
      .filter((seat) => !seat.ref?.trim())
      .map((seat): [string, string] => [task.id, seat.id]),
  );
}

/** The `task/duty` key the server reads (#1659), each id written as a JSON
 *  Pointer token so that no two pairs share a key. */
function dutyKey(task: string, duty: string): string {
  const token = (id: string) => id.replaceAll("~", "~0").replaceAll("/", "~1");
  return token(task) + "/" + token(duty);
}

/** The standing Duties a Playbook leaves for whoever uses it to choose. */
export function openDuties(
  playbook: Playbook,
): { key: string; duty: DocumentDuty & { kind: "standing" } }[] {
  return playbook.tasks.flatMap((task) =>
    (task.topology?.duties ?? []).flatMap((duty) =>
      duty.kind === "standing" && !duty.duty
        ? [{ key: dutyKey(task.id, duty.id), duty }]
        : [],
    ),
  );
}

/** Each seat's instruction for a Task, by seat id. */
export function seatInstructions(
  playbook: Playbook,
  taskId: string,
): Record<string, string> {
  const task = playbook.tasks.find((candidate) => candidate.id === taskId);
  return Object.fromEntries(
    (task?.topology?.participants ?? [])
      .filter((seat) => seat.instruction?.trim())
      .map((seat) => [seat.id, seat.instruction!.trim()]),
  );
}

const builtinAgents = new Map<string, string>([
  ["aidash.general-assistant", "1.0.0"],
  ["aidash.researcher", "1.0.0"],
  ["aidash.developer", "1.0.0"],
  ["aidash.code-reviewer", "1.0.0"],
  ["aidash.data-analyst", "1.0.0"],
  ["aidash.document-maker", "1.0.0"],
  ["aidash.writer-translator", "1.0.0"],
  ["aidash.secretary", "1.0.0"],
]);

/** A Built-in Agent is one of the release-owned Agents at its version. */
export function isBuiltinAgent(id: string, version?: string): boolean {
  const pinned = builtinAgents.get(id);
  return version ? pinned === version : pinned !== undefined;
}

/** An omitted version and `latest` mean the same, so neither names one. */
export function splitRef(ref: string): { id: string; version?: string } {
  const at = ref.lastIndexOf("@");
  if (at <= 0) return { id: ref };
  const id = ref.slice(0, at);
  const version = ref.slice(at + 1);
  return version === "latest" ? { id } : { id, version };
}

/** `latest` never selects a pre-release such as `1.0.0-rc.1`. */
const isStable = (version: string) => !version.split("+")[0].includes("-");

/** The recommended Agents this Playbook names. */
export function recommendedAgents(playbook: Playbook): string[] {
  const refs = new Set<string>();
  for (const task of playbook.tasks)
    for (const seat of task.topology?.participants ?? [])
      if (seat.kind === "agent" && seat.ref?.trim()) refs.add(seat.ref.trim());
  return [...refs].sort();
}

/** Agents a Playbook needs that this Registry neither has nor ships. */
export function missingAgents(
  playbook: Playbook,
  registry: readonly { id: string; version: string; kind: string }[],
): string[] {
  return recommendedAgents(playbook).filter((ref) => {
    const { id, version } = splitRef(ref);
    if (isBuiltinAgent(id, version)) return false;
    return !registry.some(
      (entry) =>
        entry.kind === "agent" &&
        entry.id === id &&
        (version === undefined
          ? isStable(entry.version)
          : entry.version === version),
    );
  });
}

/** A damaged file or a Playbook the rules refuse. */
export type PlaybookFileProblem =
  | { kind: "invalid"; message: string }
  | { kind: "missing_agents"; agents: string[] };
export type PlaybookFileReading =
  | { ok: true; file: PlaybookFile; violations: Violation[] }
  | { ok: false; problem: PlaybookFileProblem };

/** A file the browser can read; missing Agents are left to the server. */
export type PlaybookUpload =
  | { ok: true; file: PlaybookFile; violations: Violation[] }
  | { ok: false; message: string };

// The editor supplies defaults for incomplete input. Reject malformed fields
// before building that projection and send the original config to the host.
function invalidList(
  value: unknown,
  path: string,
  valid: (entry: unknown) => boolean,
): string | undefined {
  if (!Array.isArray(value)) return path;
  const index = value.findIndex((item) => !valid(item));
  return index === -1 ? undefined : path + "/" + index;
}

function invalidUploadPath(
  config: Record<string, unknown>,
): string | undefined {
  const tasks = config.tasks;
  if (!Array.isArray(tasks)) return "/tasks";
  if (config.goal_example != null && typeof config.goal_example !== "string")
    return "/goal_example";
  if (config.inputs !== undefined) {
    const invalid = invalidList(
      config.inputs,
      "/inputs",
      (input) =>
        record(input) &&
        typeof input.name === "string" &&
        typeof input.description === "string",
    );
    if (invalid) return invalid;
  }
  const isString = (value: unknown) => typeof value === "string";
  for (const [index, task] of tasks.entries()) {
    if (!record(task) || typeof task.id !== "string")
      return `/tasks/${index}/id`;
    const path = `/tasks/${task.id}`;
    if (task.parent != null && !isString(task.parent)) return path + "/parent";
    if (task.required_byproducts !== undefined) {
      const invalid = invalidList(
        task.required_byproducts,
        path + "/required_byproducts",
        isString,
      );
      if (invalid) return invalid;
    }
    const team = task.topology;
    if (!record(team)) return path + "/topology";
    if ("shape" in team) return path + "/topology/shape";
    const invalid =
      invalidList(
        team.entry_points,
        path + "/topology/entry_points",
        isString,
      ) ??
      invalidList(team.exit_points, path + "/topology/exit_points", isString) ??
      invalidList(team.threads, path + "/topology/threads", record) ??
      (team.load_balancing === undefined
        ? undefined
        : invalidList(
            team.load_balancing,
            path + "/topology/load_balancing",
            record,
          )) ??
      (team.duties === undefined
        ? undefined
        : invalidList(team.duties, path + "/topology/duties", validDuty));
    if (invalid) return invalid;
    if (!Array.isArray(team.participants))
      return path + "/topology/participants";
    for (const [i, seat] of team.participants.entries()) {
      const seats = path + "/topology/participants/";
      if (!record(seat) || typeof seat.id !== "string")
        return seats + i + "/id";
      const where = seats + seat.id;
      if (!isSeatKind(seat.kind)) return where + "/kind";
      if (seat.harness != null && !isHarness(seat.harness))
        return where + "/harness";
      for (const key of ["ref", "agent", "description", "instruction", "model"])
        if (seat[key] != null && typeof seat[key] !== "string")
          return where + "/" + key;
      if (typeof seat.why !== "string") return where + "/why";
    }
    if (task.dependencies === undefined) continue;
    if (!Array.isArray(task.dependencies)) return path + "/dependencies";
    for (const [i, dep] of task.dependencies.entries()) {
      const where = path + "/dependencies/" + i;
      if (!record(dep) || typeof dep.producer !== "string")
        return where + "/producer";
      if (typeof dep.result !== "string") return where + "/result";
      const by = dep.confirmed_by;
      if (
        by !== "conductor" &&
        !(
          record(by) &&
          typeof by.exit_point === "string" &&
          Object.keys(by).length === 1
        )
      )
        return where + "/confirmed_by";
    }
  }
}

/** The browser's pre-check before `POST /api/registry/playbooks/import`. */
export function readPlaybookUpload(source: string): PlaybookUpload {
  let parsed: unknown;
  try {
    parsed = JSON.parse(source);
  } catch {
    return { ok: false, message: "This file is not JSON." };
  }
  if (
    !record(parsed) ||
    typeof parsed.id !== "string" ||
    typeof parsed.version !== "string" ||
    !record(parsed.name) ||
    !record(parsed.description)
  )
    return {
      ok: false,
      message:
        "A Playbook file holds an id, a version, a name, a description and a config.",
    };
  const config = parsed.config;
  if (!record(config) || !Array.isArray(config.tasks))
    return {
      ok: false,
      message: "The file's config is not a Playbook document.",
    };
  const size = bytes(JSON.stringify(config));
  if (size > MAX_DOCUMENT_BYTES)
    return { ok: false, message: "The Playbook is larger than 1 MiB." };
  const invalid = invalidUploadPath(config);
  if (invalid)
    return { ok: false, message: "Invalid Playbook field at " + invalid };
  const playbook = editablePlaybook(config);
  if (!playbook)
    return {
      ok: false,
      message: "The file's config is not a Playbook document.",
    };
  return {
    ok: true,
    file: playbookFile(parsed, config as Playbook),
    violations: playbookViolations(playbook, size),
  };
}

/** A review can authorize only the complete document the host supplied. */
export function reviewDocument(value: unknown): Playbook | null {
  if (!record(value) || !Array.isArray(value.tasks) || invalidUploadPath(value))
    return null;
  const doc = editablePlaybook(value);
  if (!doc || playbookViolations(doc, bytes(JSON.stringify(value))).length)
    return null;
  return value as Playbook;
}

/** Read one Playbook file, including the Agents the Registry lacks. */
export function readPlaybookFile(
  source: string,
  registry: readonly { id: string; version: string; kind: string }[],
): PlaybookFileReading {
  const upload = readPlaybookUpload(source);
  if (!upload.ok)
    return { ok: false, problem: { kind: "invalid", message: upload.message } };
  if (upload.violations.length)
    return { ok: true, file: upload.file, violations: upload.violations };
  const missing = missingAgents(upload.file.config, registry);
  if (missing.length)
    return {
      ok: false,
      problem: { kind: "missing_agents", agents: missing },
    };
  return { ok: true, file: upload.file, violations: [] };
}

function playbookFile(
  parsed: Record<string, unknown>,
  config: Playbook,
): PlaybookFile {
  const names = (value: unknown): Record<string, string> =>
    record(value)
      ? Object.fromEntries(
          Object.entries(value).filter(
            (entry): entry is [string, string] => typeof entry[1] === "string",
          ),
        )
      : {};
  return {
    id: typeof parsed.id === "string" ? parsed.id : "",
    version: typeof parsed.version === "string" ? parsed.version : "",
    name: names(parsed.name),
    description: names(parsed.description),
    config,
  };
}

/** The Registry entry as the one JSON file export writes. */
export function playbookExport(entry: {
  id: string;
  version: string;
  name: Record<string, string>;
  description: Record<string, string>;
  config: unknown;
}): PlaybookFile {
  return {
    id: entry.id,
    version: entry.version,
    name: entry.name,
    description: entry.description,
    config: entry.config as Playbook,
  };
}

/** What one violation says, whether it carries a message, a code or a rule. */
export function violationText(violation: Violation): string {
  return violation.message || violation.code || violation.rule || "";
}

/** The missing recommended Agents, each with the seat that recommends it. */
export type MissingAgentRow = {
  seat: string;
  agent: string;
  path: string;
  message: string;
};
export function agentMissingRows(
  playbook: Playbook,
  violations: readonly Violation[],
): MissingAgentRow[] {
  return violations.flatMap((violation) => {
    if (violation.code !== "agent_missing") return [];
    const match = violation.path.match(
      /\/tasks\/([^/]+)\/topology\/participants\/([^/]+)/,
    );
    if (!match) return [];
    const byId = playbook.tasks.find((candidate) => candidate.id === match[1]);
    const byIndex = playbook.tasks[Number(match[1])];
    const task = byId ?? byIndex;
    const seats = task?.topology?.participants ?? [];
    const seat =
      seats.find((candidate) => candidate.id === match[2]) ??
      seats[Number(match[2])];
    return [
      {
        seat: `${task?.id ?? match[1]}/${seat?.id ?? match[2]}`,
        agent: seat?.ref ?? "",
        path: violation.path,
        message: violationText(violation),
      },
    ];
  });
}

/** Server violations from an error envelope, when it carries them. */
export function violationsFromError(error: unknown): Violation[] {
  const detail = (error as { detail?: unknown })?.detail;
  if (!record(detail) || !Array.isArray(detail.violations)) return [];
  return detail.violations.flatMap((item) => {
    if (!record(item) || typeof item.path !== "string") return [];
    return [
      {
        path: item.path,
        message:
          typeof item.message === "string"
            ? item.message
            : typeof item.code === "string"
              ? item.code
              : typeof item.rule === "string"
                ? item.rule
                : "The server refused this field.",
        ...(typeof item.rule === "string" ? { rule: item.rule } : {}),
        ...(typeof item.code === "string" ? { code: item.code } : {}),
      },
    ];
  });
}

export function emptyPlaybook(): Playbook {
  return {
    description: "",
    inputs: [],
    goal_example: "",
    tasks: [emptyTask("main")],
  };
}

export function emptyTask(id: string): PlaybookTask {
  return {
    id,
    deliverable: "",
    completion_criteria: "",
    dependencies: [],
    topology: {
      participants: [{ id: "worker", kind: "any", why: "" }],
      threads: [],
      entry_points: ["worker"],
      exit_points: ["worker"],
      why_entry_exit: "",
    },
  };
}

/** The violations that belong to a Task or a seat, by the server's paths. */
export function violationsAt(
  violations: readonly Violation[],
  path: string,
): Violation[] {
  return violations.filter(
    (violation) =>
      violation.path === path ||
      violation.path.startsWith(path + "/") ||
      violation.path === path.replace(/\/+$/, ""),
  );
}

/** A Task's violations, whether the server path names the id or the index. */
export function taskViolations(
  violations: readonly Violation[],
  task: PlaybookTask,
  index: number,
): Violation[] {
  const byId = violationsAt(violations, `/tasks/${task.id}`);
  return index === 0 || byId.length
    ? byId
    : violationsAt(violations, `/tasks/${index}`);
}
