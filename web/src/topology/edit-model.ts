import {
  effectiveControl,
  memberKind,
  pairKey,
  type BackPass,
  type DocumentDuty,
  type Link,
  type Member,
  type Topology,
  type Pair,
} from "./document.ts";
export const emptyDocument: Topology = {
  participants: [],
  threads: [],
  entry_points: [],
  exit_points: [],
  why_entry_exit: "",
};
const same = (a: unknown, b: unknown) =>
  JSON.stringify(a) === JSON.stringify(b);
const record = (v: unknown): v is Record<string, unknown> =>
  typeof v === "object" && v !== null && !Array.isArray(v);
const keyedBy = (
  list: unknown[],
  field: string,
): list is Record<string, unknown>[] =>
  list.every((el) => record(el) && typeof el[field] === "string");
export type Change = { path: string; before?: unknown; after?: unknown };
// Apply only fields the editor touched. Keyed collections follow Participant/Thread/Queue identity.
export function reapply(
  base: unknown,
  edit: unknown,
  latest: unknown,
  path = "",
  changes: Change[] = [],
): unknown {
  if (same(base, edit)) return latest;
  if (record(base) && record(edit) && record(latest)) {
    const result = { ...latest };
    for (const key of new Set([...Object.keys(base), ...Object.keys(edit)])) {
      const v = reapply(
        base[key],
        edit[key],
        latest[key],
        path + "/" + key,
        changes,
      );
      if (v === undefined) delete result[key];
      else result[key] = v;
    }
    return result;
  }
  const keyField =
    path === "/participants" || path === "/threads" || path === "/duties"
      ? "id"
      : path === "/load_balancing"
        ? "queue"
        : null;
  if (
    keyField &&
    Array.isArray(base) &&
    Array.isArray(edit) &&
    Array.isArray(latest) &&
    keyedBy(base, keyField) &&
    keyedBy(edit, keyField) &&
    keyedBy(latest, keyField)
  ) {
    const ids = new Set([
      ...latest.map((el) => el[keyField] as string),
      ...edit.map((el) => el[keyField] as string),
    ]);
    return Array.from(ids, (id) =>
      reapply(
        base.find((e) => e[keyField] === id),
        edit.find((e) => e[keyField] === id),
        latest.find((e) => e[keyField] === id),
        path + "/" + id,
        changes,
      ),
    ).filter((el) => el !== undefined);
  }
  changes.push({ path, before: base, after: edit });
  return edit;
}
export function changesTo(base: unknown, edit: unknown) {
  const changes: Change[] = [];
  reapply(base, edit, base, "", changes);
  return changes;
}
const strings = (v: unknown): v is string[] =>
  Array.isArray(v) && v.every((s) => typeof s === "string");
const pairs = (v: unknown): v is Pair[] =>
  Array.isArray(v) && v.every((p) => strings(p) && p.length === 2);
const PARTICIPANT_KINDS = [
  "agent",
  "external_agent",
  "person",
  "node",
] as const;
const VALID_QUEUE_NAME = /^[a-z][a-z0-9_-]{0,63}$/;
const VALID_ITEM_ID = /^[A-Za-z0-9._-]{1,128}$/;
function validItemId(id: string) {
  return id !== "." && id !== ".." && VALID_ITEM_ID.test(id);
}
function adjacency(edges: Pair[]) {
  const out = new Map<string, string[]>();
  for (const [a, b] of edges) {
    const list = out.get(a) ?? [];
    list.push(b);
    out.set(a, list);
  }
  return out;
}
function walk(starts: string[], out: Map<string, string[]>) {
  const seen = new Set(starts);
  const queue = [...seen];
  for (let i = 0; i < queue.length; i++) {
    for (const next of out.get(queue[i]) ?? []) {
      if (!seen.has(next)) {
        seen.add(next);
        queue.push(next);
      }
    }
  }
  return seen;
}
function hasCycle(edges: Pair[]) {
  const indegree = new Map<string, number>();
  const out = adjacency(edges);
  for (const [from, to] of edges) {
    if (!indegree.has(from)) indegree.set(from, 0);
    indegree.set(to, (indegree.get(to) ?? 0) + 1);
  }
  const ready = [...indegree.keys()].filter((id) => indegree.get(id) === 0);
  for (let i = 0; i < ready.length; i++) {
    for (const to of out.get(ready[i]) ?? []) {
      const next = indegree.get(to)! - 1;
      indegree.set(to, next);
      if (next === 0) ready.push(to);
    }
  }
  return ready.length !== indegree.size;
}
function validWake(w: unknown) {
  return (
    w === "all" ||
    w === "named" ||
    (record(w) && typeof w.moderator === "string")
  );
}
function validMember(p: unknown): p is Member {
  if (!record(p) || typeof p.id !== "string" || typeof p.why !== "string")
    return false;
  // On a Node, agent selects the remote Agent rather than a second seat.
  if ("node" in p && "agent" in p && typeof p.agent !== "string") return false;
  const present = PARTICIPANT_KINDS.filter(
    (k) => k in p && !(k === "agent" && "node" in p),
  );
  if (present.length !== 1 || typeof p[present[0]] !== "string") return false;
  // Only an Agent seat whose Agent names no model may choose one (ADR 0192).
  if ("model" in p && (present[0] !== "agent" || typeof p.model !== "string"))
    return false;
  return Object.keys(p).every(
    (k) =>
      k === "id" ||
      k === "why" ||
      k === "model" ||
      PARTICIPANT_KINDS.includes(k as (typeof PARTICIPANT_KINDS)[number]),
  );
}
function validLoadBalancingEntry(lb: unknown): boolean {
  return (
    record(lb) &&
    typeof lb.queue === "string" &&
    strings(lb.members) &&
    typeof lb.why === "string" &&
    typeof lb.completion_criteria === "string" &&
    (lb.fold_verification == null ||
      (record(lb.fold_verification) &&
        [
          lb.fold_verification.command,
          lb.fold_verification.integration_criteria,
        ].every((value) => value == null || typeof value === "string"))) &&
    (lb.scaling === undefined || record(lb.scaling)) &&
    (lb.source === undefined || record(lb.source))
  );
}
/** Enough of a Duty to draw it; the server checks the rest. */
export function validDuty(duty: unknown): duty is DocumentDuty {
  return (
    record(duty) &&
    typeof duty.id === "string" &&
    typeof duty.why === "string" &&
    (duty.wait == null ||
      (record(duty.wait) && typeof duty.wait.condition === "string")) &&
    (duty.kind === "seat"
      ? record(duty.duty) &&
        typeof duty.duty.title === "string" &&
        typeof duty.duty.mission === "string"
      : duty.kind === "standing" &&
        (duty.duty == null || typeof duty.duty === "string"))
  );
}
export function editableDocument(text: string): Topology | null {
  try {
    const d = JSON.parse(text);
    if (
      !record(d) ||
      "shape" in d ||
      !strings(d.entry_points) ||
      !strings(d.exit_points) ||
      typeof d.why_entry_exit !== "string"
    )
      return null;
    if (!Array.isArray(d.participants) || !d.participants.every(validMember))
      return null;
    if (
      d.load_balancing !== undefined &&
      (!Array.isArray(d.load_balancing) ||
        !d.load_balancing.every(validLoadBalancingEntry))
    )
      return null;
    if (
      d.duties !== undefined &&
      (!Array.isArray(d.duties) || !d.duties.every(validDuty))
    )
      return null;
    if (
      !Array.isArray(d.threads) ||
      !d.threads.every(
        (l) =>
          record(l) &&
          typeof l.id === "string" &&
          typeof l.why === "string" &&
          strings(l.participants) &&
          strings(l.writers) &&
          pairs(l.ask) &&
          pairs(l.pass) &&
          (l.wake == null || validWake(l.wake)) &&
          (l.back === undefined || validBack(l.back)),
      )
    )
      return null;
    return d as Topology;
  } catch {
    return null;
  }
}
function validBack(value: unknown): value is BackPass[] {
  return (
    Array.isArray(value) &&
    value.every(
      (back) =>
        record(back) &&
        pairs([back.pair]) &&
        (back.rounds == null || typeof back.rounds === "number") &&
        (back.control === undefined ||
          (back.rounds != null && back.control === "fixed") ||
          back.control === "break_continue") &&
        Object.keys(back).every((key) =>
          ["pair", "rounds", "control"].includes(key),
        ),
    )
  );
}

export function connectThread(
  doc: Topology,
  member: string,
  target: { kind: "participant" | "thread"; id: string },
): { doc: Topology; id: string } | undefined {
  if (!doc.participants.some(({ id }) => id === member)) return;
  if (target.kind === "thread") {
    const thread = doc.threads.find(({ id }) => id === target.id);
    if (!thread || thread.participants.includes(member)) return;
    return {
      id: thread.id,
      doc: {
        ...doc,
        threads: doc.threads.map((entry) =>
          entry === thread
            ? {
                ...thread,
                participants: [...thread.participants, member],
                ...(thread.participants.length >= 2 && !thread.wake
                  ? { wake: "named" }
                  : {}),
              }
            : entry,
        ),
      },
    };
  }
  if (
    member === target.id ||
    !doc.participants.some(({ id }) => id === target.id)
  )
    return;
  const used = new Set(
    [...doc.participants, ...doc.threads, ...(doc.duties ?? [])].map(
      ({ id }) => id,
    ),
  );
  let n = 1;
  while (used.has("thread-" + n)) n++;
  const link: Link = {
    id: "thread-" + n,
    participants: [member, target.id],
    writers: [member, target.id],
    ask: [],
    pass: [],
    why: "",
  };
  return { id: link.id, doc: { ...doc, threads: [...doc.threads, link] } };
}
/**
 * The server's checks, in the editor. `maxRounds` is the Tenant's person-owned
 * ceiling (ADR 0193); omit it when the caller cannot read the setting.
 */
export function checkDocument(text: string, maxRounds?: number): string[] {
  const errors: string[] = [];
  const reason = (s: unknown, path: string) => {
    if (typeof s !== "string" || !s.trim() || [...s].length > 500)
      errors.push(path + ": Give a reason of 1–500 characters.");
  };
  try {
    if (new TextEncoder().encode(text).length > 256 * 1024)
      return ["Document exceeds 256 KiB."];
    const raw: unknown = JSON.parse(text);
    if (record(raw) && "shape" in raw)
      return [
        "/shape: Remove shape. Write the structure as threads, declare Back Passes in back, and bind Work Queues with load_balancing[].members.",
      ];
    const d = raw as Topology;
    if (
      !record(d) ||
      !Array.isArray(d.participants) ||
      !Array.isArray(d.threads) ||
      !strings(d.entry_points) ||
      !strings(d.exit_points)
    )
      return ["Expected participants, threads, entry_points and exit_points."];
    const ids = new Set<string>(),
      kinds = new Map<string, string>();
    for (const p of d.participants) {
      if (!validMember(p)) return ["Invalid Participant fields."];
      if (ids.has(p.id)) errors.push(p.id + ": Duplicate ID.");
      ids.add(p.id);
      kinds.set(p.id, memberKind(p));
      reason(p.why, p.id);
    }
    reason(d.why_entry_exit, "why_entry_exit");
    for (const [key, values] of [
      ["entry_points", d.entry_points],
      ["exit_points", d.exit_points],
    ] as const) {
      if (!values.length)
        errors.push(key + ": Choose at least one work Participant.");
      for (const id of values)
        if (!ids.has(id) || kinds.get(id) === "person")
          errors.push(key + ": Invalid work Participant " + id);
    }
    const asks: Pair[] = [],
      passes: Pair[] = [],
      ordinaryPasses: Pair[] = [],
      boardEdges: Pair[] = [],
      notes: Pair[] = [];
    const backs = new Map<string, BackPass>();
    const fixed = new Set<string>();
    const controlled: Array<{ holder: string; path: string }> = [];
    for (const [i, l] of d.threads.entries()) {
      if (
        !record(l) ||
        typeof l.id !== "string" ||
        !strings(l.participants) ||
        !strings(l.writers) ||
        !pairs(l.ask) ||
        !pairs(l.pass)
      )
        return [...errors, "Invalid Thread fields."];
      for (const [from] of [...l.ask, ...l.pass])
        if (!l.writers.includes(from))
          errors.push(`${l.id}: Only a writer may ask or pass from ${from}.`);
      if (l.wake != null && !validWake(l.wake))
        errors.push(l.id + ": Invalid wake mode.");
      if (ids.has(l.id)) errors.push(l.id + ": Duplicate ID.");
      ids.add(l.id);
      reason(l.why, l.id);
      const members = new Set(l.participants);
      if (
        members.size < 2 &&
        !(
          members.size === 1 &&
          !l.ask.length &&
          l.pass.length &&
          l.pass.every(([a, b]) => a === b && members.has(a))
        )
      )
        errors.push(l.id + ": Choose two distinct Participants.");
      if (l.participants.some((p) => !kinds.has(p)))
        errors.push(l.id + ": Unknown Participant.");
      if (
        [...l.writers, ...l.ask.flat(), ...l.pass.flat()].some(
          (id) => !members.has(id),
        )
      )
        errors.push(l.id + ": Writers and pairs must belong to the Thread.");
      if (
        (members.size >= 3 || l.wake) &&
        (members.size < 3 ||
          !l.writers.length ||
          !l.wake ||
          (l.wake === "all" && members.size > 8) ||
          (typeof l.wake === "object" && !l.writers.includes(l.wake.moderator)))
      )
        errors.push(l.id + ": Check board size, writers and wake mode.");
      if (Array.isArray(l.back)) {
        for (const [j, back] of l.back.entries()) {
          if (
            record(back) &&
            back.rounds == null &&
            "control" in back &&
            back.control !== "break_continue"
          )
            return [
              ...errors,
              `/threads/${i}/back/${j}/control: An unbounded Back Pass requires break/continue.`,
            ];
        }
      }
      if (l.back !== undefined && !validBack(l.back))
        return [...errors, l.id + ": Invalid Back Pass fields."];
      const threadPasses = new Set(l.pass.map(pairKey));
      for (const [j, back] of (l.back ?? []).entries()) {
        const key = pairKey(back.pair);
        const path = l.id + "/back " + back.pair.join(" → ");
        if (!threadPasses.has(key))
          errors.push(
            path + ": A Back Pass must also be a pass in this Thread.",
          );
        else if (effectiveControl(back) === "break_continue")
          controlled.push({
            holder: back.pair[0],
            path: `/threads/${i}/back/${j}`,
          });
        else fixed.add(back.pair[0]);
        if (backs.has(key)) errors.push(path + ": Duplicate Back Pass.");
        backs.set(key, back);
        if (
          back.rounds != null &&
          (!Number.isSafeInteger(back.rounds) || back.rounds < 1)
        )
          errors.push(path + ": Rounds must be a positive integer.");
        if (
          back.rounds != null &&
          maxRounds !== undefined &&
          back.rounds > maxRounds
        )
          errors.push(
            path +
              `: A person sets the maximum rounds; lower rounds to ${maxRounds} or ask them to raise the cap.`,
          );
      }
      asks.push(...l.ask);
      passes.push(...l.pass);
      const backPairs = new Set(l.back?.map(({ pair }) => pairKey(pair)));
      ordinaryPasses.push(
        ...l.pass.filter((pair) => !backPairs.has(pairKey(pair))),
      );
      const notifications: Pair[] = [
        ...l.writers.map((id): Pair => [id, l.id]),
        ...Array.from(members, (id): Pair => [l.id, id]),
      ];
      notes.push(...notifications);
      if (members.size >= 3 || l.wake) boardEdges.push(...notifications);
    }
    const forwardHolders = new Set(ordinaryPasses.map(([from]) => from));
    const exits = new Set(d.exit_points);
    for (const { holder, path } of controlled) {
      if (fixed.has(holder))
        errors.push(
          `${path}: Use the same control for every Back Pass from ${holder}.`,
        );
      if (!forwardHolders.has(holder) && !exits.has(holder))
        errors.push(
          `${path}: ${holder} closes a break/continue loop but has nowhere to go on break. Give it a pass pair that is not a Back Pass, or make it an Exit Point.`,
        );
    }
    if (hasCycle(ordinaryPasses))
      errors.push("Declare a Back Pass for every pass cycle.");
    const unbounded = [...backs.values()].filter(
      ({ rounds }) => rounds == null,
    );
    if (unbounded.length) {
      const out = adjacency(passes);
      const incoming = adjacency(passes.map(([a, b]) => [b, a]));
      const canExit = walk(d.exit_points, incoming);
      const checked = new Set<string>();
      for (const {
        pair: [from, to],
      } of unbounded) {
        if (checked.has(from)) continue;
        const forward = walk([from], out);
        const reverse = walk([from], incoming);
        const component = new Set([...forward].filter((v) => reverse.has(v)));
        if (!component.has(to)) continue;
        for (const member of component) checked.add(member);
        if (
          ![...component].some((member) =>
            out
              .get(member)
              ?.some((next) => !component.has(next) && canExit.has(next)),
          )
        )
          errors.push(
            from +
              ": An unbounded cycle needs a pass out towards an Exit Point.",
          );
      }
    }
    const lbQueues = new Set<string>();
    const queuedMembers = new Set<string>();
    if (d.load_balancing !== undefined) {
      if (!Array.isArray(d.load_balancing))
        return [...errors, "load_balancing must be an array."];
      d.load_balancing.forEach((lb, i) => {
        const path = `/load_balancing/${i}`;
        if (!record(lb) || typeof lb.queue !== "string") {
          errors.push(path + ": Invalid load_balancing entry.");
          return;
        }
        if (!VALID_QUEUE_NAME.test(lb.queue))
          errors.push(
            path +
              ": Invalid Work Queue identifier (use ^[a-z][a-z0-9_-]{0,63}$).",
          );
        if (lbQueues.has(lb.queue))
          errors.push(
            path + ": Duplicate load_balancing entry for " + lb.queue,
          );
        lbQueues.add(lb.queue);
        if (!strings(lb.members) || !lb.members.length) {
          errors.push(path + "/members: Choose at least one Participant.");
        } else {
          const members = new Set(lb.members);
          for (const member of members) {
            if (!kinds.has(member))
              errors.push(path + "/members: Unknown Participant " + member);
            if (queuedMembers.has(member))
              errors.push(
                path + "/members: Work Queues cannot overlap at " + member,
              );
            queuedMembers.add(member);
          }
          const entries = new Set(
            passes
              .filter(([a, b]) => !members.has(a) && members.has(b))
              .map(([, b]) => b),
          );
          const exits = new Set(
            passes
              .filter(([a, b]) => members.has(a) && !members.has(b))
              .map(([a]) => a),
          );
          if (!entries.size || !exits.size)
            errors.push(
              path + ": A Work Queue needs incoming and outgoing passes.",
            );
          for (const entry of d.entry_points) {
            if (members.has(entry) && !entries.has(entry))
              errors.push(
                `${path}: Entry Point ${entry} must be an entry of Work Queue ${lb.queue}.`,
              );
          }
          if (
            lb.source != null &&
            !d.entry_points.some((entry) => entries.has(entry))
          )
            errors.push(
              `${path}/source: Choose a queue entry as a Topology Entry Point for ${lb.queue}.`,
            );
          for (const [a, b] of asks) {
            if (!members.has(a) && members.has(b)) {
              errors.push(
                `${path}: Outside ask ${a} → ${b} cannot enter Work Queue ${lb.queue} (pairs must cross the Work Queue boundary by Pass or exit Ask); use a Pass or queue_enqueue to submit new work.`,
              );
            } else if (members.has(a) && !members.has(b) && !exits.has(a)) {
              errors.push(
                `${path}: Ask ${a} → ${b} must cross the Work Queue boundary through its exits.`,
              );
            }
          }
          for (const thread of d.threads) {
            if (
              (thread.participants.length >= 3 || thread.wake) &&
              thread.participants.some((id) => members.has(id)) &&
              thread.participants.some((id) => !members.has(id))
            )
              errors.push(
                path +
                  ": Board " +
                  thread.id +
                  " cannot cross a Work Queue boundary.",
              );
          }
        }
        reason(lb.why, path);
        if (
          typeof lb.completion_criteria !== "string" ||
          !lb.completion_criteria.trim()
        )
          errors.push(
            path +
              "/completion_criteria: Provide a non-blank completion condition shared by every item.",
          );
        const scaling = lb.scaling as Record<string, unknown> | undefined;
        if (scaling !== undefined) {
          if (!record(scaling)) {
            errors.push(path + "/scaling: Invalid scaling configuration.");
          } else {
            if (scaling.mode !== undefined && scaling.mode !== "dynamic")
              errors.push(path + "/scaling/mode: Expected dynamic.");
            // The protective ceiling is a person's control, never a document
            // field: the Conductor must not introduce or change it (ADR 0193).
            if (
              scaling.max_concurrency !== undefined ||
              scaling.why_limit !== undefined
            )
              errors.push(
                path +
                  "/scaling: A person sets max_concurrency through the queue limit control; omit it from the Topology document.",
              );
          }
        }
        if (lb.source !== undefined) {
          if (!record(lb.source)) {
            errors.push(path + "/source: Invalid queue source.");
          } else if ("items" in lb.source) {
            if (!Array.isArray(lb.source.items) || !lb.source.items.length) {
              errors.push(path + "/source/items: Provide at least one item.");
            } else {
              const seenIds = new Set<string>();
              lb.source.items.forEach((item, j) => {
                if (typeof item === "string") {
                  if (!item.trim())
                    errors.push(
                      path + `/source/items/${j}: Item must not be blank.`,
                    );
                } else if (record(item)) {
                  if (
                    typeof item.item_id !== "string" ||
                    !validItemId(item.item_id)
                  )
                    errors.push(
                      path + `/source/items/${j}/item_id: Invalid item_id.`,
                    );
                  else if (seenIds.has(item.item_id))
                    errors.push(
                      path + `/source/items/${j}/item_id: Duplicate item_id.`,
                    );
                  else seenIds.add(item.item_id);
                  if (
                    typeof item.instruction !== "string" ||
                    !item.instruction.trim()
                  )
                    errors.push(
                      path +
                        `/source/items/${j}/instruction: Provide non-blank Task instructions.`,
                    );
                } else {
                  errors.push(path + `/source/items/${j}: Invalid item.`);
                }
              });
            }
          } else if ("manifest_path" in lb.source) {
            if (
              typeof lb.source.manifest_path !== "string" ||
              !lb.source.manifest_path.trim()
            )
              errors.push(
                path + "/source/manifest_path: Provide a non-blank path.",
              );
          } else if ("glob" in lb.source) {
            if (typeof lb.source.glob !== "string" || !lb.source.glob.trim())
              errors.push(path + "/source/glob: Provide a non-blank glob.");
          } else {
            errors.push(
              path + "/source: Expected items, manifest_path, or glob.",
            );
          }
        }
      });
    }
    const work = walk(
        d.entry_points,
        adjacency([...asks, ...passes, ...boardEdges]),
      ),
      notified = walk(
        [...work].filter((id) =>
          ["agent", "external_agent"].includes(kinds.get(id) ?? ""),
        ),
        adjacency(notes),
      );
    for (const [id, k] of kinds)
      if (!(k === "person" ? notified : work).has(id))
        errors.push(id + ": Unreachable from Entry Points.");
  } catch (e) {
    errors.push(e instanceof Error ? e.message : "Invalid Topology document.");
  }
  return errors;
}
