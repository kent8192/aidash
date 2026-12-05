import { region } from "./layout.ts";
import { memberKind, type Topology, type Pair } from "./document.ts";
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
const keyed = (list: unknown[]): list is { id: string }[] =>
  list.every((el) => record(el) && typeof el.id === "string");
export type Change = { path: string; before?: unknown; after?: unknown };
// Apply only fields the editor touched. Keyed collections follow Participant/Thread identity.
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
  if (
    Array.isArray(base) &&
    Array.isArray(edit) &&
    Array.isArray(latest) &&
    ["/participants", "/threads"].includes(path) &&
    keyed(base) &&
    keyed(edit) &&
    keyed(latest)
  ) {
    const ids = new Set([...latest, ...edit].map((el) => el.id));
    return Array.from(ids, (id) =>
      reapply(
        base.find((e) => e.id === id),
        edit.find((e) => e.id === id),
        latest.find((e) => e.id === id),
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
  if (ops.length !== 1) return false;
  const op = ops[0],
    args = shape[op];
  switch (op) {
    case "one":
      return typeof args === "string";
    case "chain":
      return strings(args) && args.length > 0;
    case "series":
    case "parallel":
    case "overlay":
      return (
        Array.isArray(args) &&
        args.length >= 2 &&
        (op !== "overlay" || args.length === 2) &&
        args.every(validShape)
      );
    case "star":
      return (
        record(args) && typeof args.hub === "string" && strings(args.spokes)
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
    if (
      !Array.isArray(d.participants) ||
      !d.participants.every(
        (p) =>
          record(p) &&
          typeof p.id === "string" &&
          typeof p.role === "string" &&
          typeof p.why === "string" &&
          (!p.tools || strings(p.tools)) &&
          (!p.model || typeof p.model === "string") &&
          (["agent", "person", "node"].some((k) => typeof p[k] === "string") ||
            (record(p.draft) &&
              typeof p.draft.instructions === "string" &&
              typeof p.draft.policy === "string")),
      )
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
export function checkDocument(text: string): string[] {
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
      if (
        !record(p) ||
        typeof p.id !== "string" ||
        typeof p.role !== "string" ||
        ["agent", "draft", "node", "person"].filter((k) => k in p).length !== 1
      )
        return ["Invalid Participant fields."];
      const source = p[memberKind(p) as keyof typeof p] as unknown;
      if (
        "draft" in p
          ? !record(source) ||
            typeof source.policy !== "string" ||
            typeof source.instructions !== "string"
          : typeof source !== "string"
      )
        return ["Invalid Participant reference."];
      if (p.model != null && typeof p.model !== "string")
        return ["Invalid model reference."];
      if (ids.has(p.id)) errors.push(p.id + ": Duplicate ID.");
      ids.add(p.id);
      kinds.set(p.id, memberKind(p));
      reason(p.why, p.id);
      if ([...p.role].length > 2000)
        errors.push(p.id + ": Role exceeds 2,000 characters.");
      if ((p.tools && !strings(p.tools)) || (p.secrets && !strings(p.secrets)))
        errors.push(p.id + ": Expected a list of names.");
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
    function inspect(r: typeof root) {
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
        ].includes(r.name)
      )
        errors.push("Unknown shape.");
      if (
        r.rounds !== undefined &&
        (!Number.isSafeInteger(r.rounds) || r.rounds < 1)
      )
        errors.push(r.name + ": Invalid rounds.");
      r.children.forEach(inspect);
    }
    inspect(root);
    const work = walk(d.entry_points, [...asks, ...passes, ...boardEdges]),
      notified = walk(
        [...work].filter((id) =>
          ["agent", "draft"].includes(kinds.get(id) ?? ""),
        ),
        notes,
      );
    for (const [id, k] of kinds)
      if (!(k === "person" ? notified : work).has(id))
        errors.push(id + ": Unreachable from Entry Points.");
    if (["one", "star", "chain"].includes(root.name)) {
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
        for (const b of d.shape.star.spokes) link(d.shape.star.hub, b, true);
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
