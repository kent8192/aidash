import { region } from "./layout.ts";
import {
  memberKind,
  roundsOf,
  type Member,
  type Topology,
  type Pair,
} from "./document.ts";
export const emptyDocument: Topology = {
  participants: [],
  threads: [],
  shape: { one: "", why: "" },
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
    path === "/participants" || path === "/threads"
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
function validQueuedShape(q: unknown): boolean {
  return (
    record(q) &&
    typeof q.queue === "string" &&
    validShape(q.body) &&
    Object.keys(q).every((k) => k === "queue" || k === "body")
  );
}
function walk(starts: string[], edges: Pair[]) {
  const seen = new Set(starts),
    queue = [...starts],
    out = new Map<string, string[]>();
  for (const [a, b] of edges) {
    const list = out.get(a) ?? [];
    list.push(b);
    out.set(a, list);
  }
  for (let i = 0; i < queue.length; i++)
    for (const next of out.get(queue[i]) ?? [])
      if (!seen.has(next)) {
        seen.add(next);
        queue.push(next);
      }
  return seen;
}
function validShape(shape: unknown): boolean {
  if (!record(shape) || typeof shape.why !== "string") return false;
  const ops = Object.keys(shape).filter((k) => k !== "why");
  if (ops.includes("queue") || ops.includes("body")) {
    return (
      ops.length === 2 &&
      ops.includes("queue") &&
      ops.includes("body") &&
      typeof shape.queue === "string" &&
      validShape(shape.body)
    );
  }
  if (ops.length !== 1) return false;
  const op = ops[0],
    args = shape[op];
  switch (op) {
    case "one":
      return typeof args === "string";
    case "chain":
      return strings(args) && args.length > 0;
    case "series":
    case "overlay":
      return (
        Array.isArray(args) &&
        args.length >= 2 &&
        (op !== "overlay" || args.length === 2) &&
        args.every(validShape)
      );
    case "parallel":
      return (
        (Array.isArray(args) && args.length >= 2 && args.every(validShape)) ||
        validQueuedShape(args)
      );
    case "star":
      return (
        record(args) &&
        typeof args.hub === "string" &&
        Array.isArray(args.spokes) &&
        args.spokes.every((s) => typeof s === "string" || validQueuedShape(s))
      );
    case "ring":
      return (
        record(args) && strings(args.order) && Number.isSafeInteger(args.rounds)
      );
    case "tree":
      return (
        record(args) &&
        typeof args.root === "string" &&
        record(args.children) &&
        Object.values(args.children).every(strings)
      );
    case "loop":
      return (
        record(args) &&
        validShape(args.body) &&
        Number.isSafeInteger(args.rounds)
      );
    case "substitute":
      return (
        record(args) &&
        validShape(args.in) &&
        validShape(args.with) &&
        typeof args.replace === "string"
      );
    case "board":
    case "mesh":
      return (
        record(args) &&
        strings(args.members) &&
        (args.entry_points === undefined || strings(args.entry_points)) &&
        (args.exit_points === undefined || strings(args.exit_points)) &&
        (op === "mesh"
          ? args.pairs == null || pairs(args.pairs)
          : validWake(args.wake))
      );
    default:
      return false;
  }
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
  const present = PARTICIPANT_KINDS.filter((k) => k in p);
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
    typeof lb.why === "string" &&
    typeof lb.completion_criteria === "string" &&
    (lb.scaling === undefined || record(lb.scaling)) &&
    (lb.source === undefined || record(lb.source))
  );
}
export function editableDocument(text: string): Topology | null {
  try {
    const d = JSON.parse(text);
    if (
      !record(d) ||
      !record(d.shape) ||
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
          (l.wake === undefined || validWake(l.wake)),
      )
    )
      return null;
    return d as Topology;
  } catch {
    return null;
  }
}
export function drawableDocument(text: string): Topology | null {
  const doc = editableDocument(text);
  return doc && validShape(doc.shape) ? doc : null;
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
    const d: Topology = JSON.parse(text);
    if (
      !record(d) ||
      !Array.isArray(d.participants) ||
      !Array.isArray(d.threads) ||
      !record(d.shape) ||
      !strings(d.entry_points) ||
      !strings(d.exit_points)
    )
      return [
        "Expected participants, threads, shape, entry_points and exit_points.",
      ];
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
    if (maxRounds !== undefined)
      for (const rounds of roundsOf(d.shape))
        if (rounds > maxRounds)
          errors.push(
            `A person sets the maximum rounds; lower rounds to ${maxRounds} or ask them to raise the cap.`,
          );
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
      boardEdges: Pair[] = [],
      notes: Pair[] = [];
    for (const l of d.threads) {
      if (
        !record(l) ||
        typeof l.id !== "string" ||
        !strings(l.participants) ||
        !strings(l.writers) ||
        !pairs(l.ask) ||
        !pairs(l.pass)
      )
        return [...errors, "Invalid Thread fields."];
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
      asks.push(...l.ask);
      passes.push(...l.pass);
      const notifications: Pair[] = [
        ...l.writers.map((id): Pair => [id, l.id]),
        ...Array.from(members, (id): Pair => [l.id, id]),
      ];
      notes.push(...notifications);
      if (members.size >= 3 || l.wake) boardEdges.push(...notifications);
    }
    if (!validShape(d.shape))
      return [...errors, "Invalid shape operator or arguments."];
    const root = region(d.shape);
    const shapeQueues = new Set<string>();
    function inspect(r: typeof root, inQueue = false) {
      reason(r.why, r.name);
      if (
        ![
          "one",
          "chain",
          "star",
          "tree",
          "mesh",
          "ring",
          "board",
          "series",
          "parallel",
          "substitute",
          "loop",
          "overlay",
          "queue",
        ].includes(r.name)
      )
        errors.push("Unknown shape.");
      if (
        r.rounds !== undefined &&
        (!Number.isSafeInteger(r.rounds) || r.rounds < 1)
      )
        errors.push(r.name + ": Invalid rounds.");
      if (r.queue !== undefined) {
        if (!VALID_QUEUE_NAME.test(r.queue))
          errors.push(
            r.queue +
              ": Invalid Work Queue identifier (use ^[a-z][a-z0-9_-]{0,63}$).",
          );
        if (inQueue)
          errors.push(
            r.queue + ": Work Queue cannot nest inside another Work Queue.",
          );
        if (shapeQueues.has(r.queue))
          errors.push(r.queue + ": Duplicate Work Queue name in shape.");
        shapeQueues.add(r.queue);
      }
      r.children.forEach((child) =>
        inspect(child, inQueue || r.queue !== undefined),
      );
    }
    inspect(root);
    const lbQueues = new Set<string>();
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
    for (const q of shapeQueues) {
      if (!lbQueues.has(q))
        errors.push(
          q +
            ": Add a matching load_balancing entry with a why and a completion_criteria.",
        );
    }
    for (const q of lbQueues) {
      if (!shapeQueues.has(q))
        errors.push(q + ": Queue is not declared anywhere in shape.");
    }
    const work = walk(d.entry_points, [...asks, ...passes, ...boardEdges]),
      notified = walk(
        [...work].filter((id) =>
          ["agent", "external_agent"].includes(kinds.get(id) ?? ""),
        ),
        notes,
      );
    for (const [id, k] of kinds)
      if (!(k === "person" ? notified : work).has(id))
        errors.push(id + ": Unreachable from Entry Points.");
    const simpleStar =
      "star" in d.shape &&
      d.shape.star.spokes.every((s) => typeof s === "string");
    if (root.name === "one" || root.name === "chain" || simpleStar) {
      const sorted = (values: string[]) => [...new Set(values)].sort();
      const fingerprint = (
        members: string[],
        writers: string[],
        ask: Pair[],
        pass: Pair[],
        wake: unknown = null,
      ) =>
        JSON.stringify([
          sorted(members),
          sorted(writers),
          sorted(ask.map((p) => JSON.stringify(p))),
          sorted(pass.map((p) => JSON.stringify(p))),
          wake,
        ]);
      const wires: string[] = [];
      const link = (a: string, b: string, ask: boolean) => {
        const traffic: Pair[] = kinds.get(b) === "person" ? [] : [[a, b]];
        wires.push(
          fingerprint([a, b], [a, b], ask ? traffic : [], ask ? [] : traffic),
        );
      };
      if ("star" in d.shape)
        for (const b of d.shape.star.spokes)
          if (typeof b === "string") link(d.shape.star.hub, b, true);
      if ("chain" in d.shape)
        for (let i = 1; i < d.shape.chain.length; i++)
          link(d.shape.chain[i - 1], d.shape.chain[i], false);
      const written = d.threads.map((t) =>
        fingerprint(t.participants, t.writers, t.ask, t.pass, t.wake),
      );
      if (
        !same(sorted(wires), sorted(written)) ||
        !root.ids.length ||
        root.ids.some((id) => !kinds.has(id)) ||
        !same(d.entry_points, [root.ids[0]]) ||
        !same(d.exit_points, [
          root.name === "chain" ? root.ids.at(-1) : root.ids[0],
        ])
      )
        errors.push(
          "Shape: Participants, work pairs or endpoints differ from the expansion.",
        );
    }
  } catch (e) {
    errors.push(e instanceof Error ? e.message : "Invalid Topology document.");
  }
  return errors;
}
