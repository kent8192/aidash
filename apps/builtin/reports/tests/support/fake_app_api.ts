/**
 * An in-memory App API for the tests of Reports.
 *
 * It parses the queries Reports really sends and answers with the server's
 * rules: views, roles, the Node of a Run and its approved data flows, merge
 * patches, versions, provenance, expected versions, atomic batches and pages. A field or argument the fixture does not know fails
 * the request, so a test cannot pass on a query Aidash would refuse.
 *
 * Uses web standards only: the Deno tests and Playwright (Node.js) share it.
 */

type Json = unknown;
type Obj = Record<string, Json>;

// --- A small GraphQL reader ---

interface Selection {
  alias: string;
  name: string;
  args: Record<string, Argument>;
  fields: Selection[] | null;
}

type Argument =
  | { variable: string }
  | { value: Json }
  | { list: Argument[] }
  | { object: Record<string, Argument> };

const TOKEN =
  /\s*(?:([_A-Za-z]\w*)|(-?\d+(?:\.\d+)?)|("(?:[^"\\]|\\.)*")|([{}()[\]:$!,=]))/y;

class Parser {
  private tokens: string[] = [];
  private at = 0;

  constructor(source: string) {
    TOKEN.lastIndex = 0;
    const text = source.trimEnd();
    while (TOKEN.lastIndex < text.length) {
      const start = TOKEN.lastIndex;
      const match = TOKEN.exec(text);
      if (!match) throw new Error(`Cannot read the query at ${start}.`);
      const token = match[0].trim();
      if (token !== ",") this.tokens.push(token);
    }
  }

  private next(expected?: string): string {
    const token = this.tokens[this.at++];
    if (token === undefined || (expected && token !== expected)) {
      throw new Error(`Expected ${expected ?? "more"}, found ${token}.`);
    }
    return token;
  }

  private take(token: string): boolean {
    if (this.tokens[this.at] !== token) return false;
    this.at += 1;
    return true;
  }

  operation() {
    const kind = this.next();
    if (kind !== "query" && kind !== "mutation") {
      throw new Error(`Unknown operation ${kind}.`);
    }
    if (this.tokens[this.at] !== "(" && this.tokens[this.at] !== "{") {
      this.next();
    }
    const variables = new Map<string, string>();
    if (this.take("(")) {
      while (!this.take(")")) {
        this.next("$");
        const name = this.next();
        this.next(":");
        let type = "";
        while (this.tokens[this.at] !== "$" && this.tokens[this.at] !== ")") {
          type += this.next();
        }
        variables.set(name, type);
      }
    }
    const fields = this.selections();
    if (this.at !== this.tokens.length)
      throw new Error("Text after the query.");
    return { kind, variables, fields };
  }

  private selections(): Selection[] {
    this.next("{");
    const fields: Selection[] = [];
    while (!this.take("}")) {
      const first = this.next();
      const name = this.take(":") ? this.next() : first;
      const args: Record<string, Argument> = {};
      if (this.take("(")) {
        while (!this.take(")")) {
          const key = this.next();
          this.next(":");
          args[key] = this.argument();
        }
      }
      fields.push({
        alias: first,
        name,
        args,
        fields: this.tokens[this.at] === "{" ? this.selections() : null,
      });
    }
    return fields;
  }

  private argument(): Argument {
    if (this.take("$")) return { variable: this.next() };
    if (this.take("[")) {
      const list: Argument[] = [];
      while (!this.take("]")) list.push(this.argument());
      return { list };
    }
    if (this.take("{")) {
      const object: Record<string, Argument> = {};
      while (!this.take("}")) {
        const key = this.next();
        this.next(":");
        object[key] = this.argument();
      }
      return { object };
    }
    const token = this.next();
    if (token === "null") return { value: null };
    if (/^[A-Za-z_]/.test(token) && token !== "true" && token !== "false") {
      return { value: token };
    }
    return { value: JSON.parse(token) };
  }
}

// --- The data ---

export interface FakeMember {
  subject: string;
  displayName: string;
  nodeRoles: Record<string, string>;
  isTenantAdministrator?: boolean;
  timeZone?: string | null;
  locale?: string;
}

/** Whom a token acts for, and what Aidash records on its writes. */
export interface FakeCaller {
  subject: string;
  appVersionId?: string;
  scriptToolVersion?: string;
  dutyId?: string;
  runId?: string;
  /**
   * The Node of the Run a Script tool's token works in: it changes nothing
   * elsewhere, and reads elsewhere only what an approved flow names (ADR 0266).
   */
  runNode?: string;
  /** What the server recorded of this Run's reads. */
  seen?: RunReads;
  placement?: { placementId: string; node: string | null; settings: Obj };
}

/** One approved source of one data flow of a Script tool version. */
export interface FakeFlow {
  tool: string;
  /** The Node the tool runs in. */
  node: string;
  /** A Node, or `tenant` for data of no Node. */
  source: string;
  /** `bell`, `collection:<name>`, `topic:<topic>` or `topic:<prefix>.*`. */
  to: string;
  read: string[];
  coverage?: string;
}

interface RunReads {
  /** `<source> <effect>` of each read, own Node included. */
  sources: Set<string>;
  /** By list of all Tasks: how long it is, and the ranges that were read. */
  pages: Map<string, { total: number; ranges: Array<[number, number]> }>;
}

export interface FakeTask {
  /** Whose Thread it is when others may not read it. */
  hiddenFrom?: string[];
  id: string;
  threadId: string;
  node: string;
  threadTitle: string;
  cardNumber: number | null;
  parentId: string | null;
  title: string;
  status: string;
  kanbanColumn: string | null;
  startedByDuty: string | null;
  runsScript: boolean;
  goalJudgment: string | null;
  completedAt: string | null;
}

export interface FakeRun {
  id: string;
  taskId: string;
  node: string;
  endedAt: string | null;
  costNanocredits: number;
  unpricedCalls: number;
}

export interface FakeDuty {
  id: string;
  node: string;
  name: string;
  enabled: boolean;
  halt: string | null;
  requester: string;
  triggers: Array<{
    id: string | null;
    kind: string;
    topic: string | null;
    everySeconds: number | null;
  }>;
}

export interface FakeDecision {
  id: string;
  kind: string;
  node: string | null;
  cardThreadId: string | null;
  cardNumber: number | null;
  waitingSince: string;
  waitingSeconds: number;
  link: string | null;
  /** Only this person is asked; everyone in view when unset. */
  subject?: string;
}

export interface FakeBudget {
  id: string;
  scopeKind: string;
  scopeRef: string;
  period: string;
  softLimitNanocredits: number | null;
  hardLimitNanocredits: number | null;
  spentNanocredits: number;
  standing: string;
}

interface Version {
  version: number;
  changeKind: "INSERTED" | "UPDATED" | "DELETED" | "RESTORED";
  data: Obj;
  changedFields: string[];
  provenance: {
    changedBy: string;
    changedAt: string;
    runId: string | null;
    appVersionId: string | null;
    scriptToolVersion: string | null;
  };
}

interface StoredRecord {
  id: string;
  collectionId: string;
  createdAt: string;
  /** Oldest first. */
  versions: Version[];
}

export interface FakeCollection {
  id: string;
  node: string;
  name: string;
  retentionDays: number | null;
}

class Refusal extends Error {
  constructor(
    readonly code: string,
    message: string,
  ) {
    super(message);
  }
}

const MAX_PAGE = 1000;
const NOT_EVERYTHING =
  "not every Task of the Tenant can be read here, so nothing about all of them is given";

function mergePatch(target: Json, patch: Json): Json {
  if (typeof patch !== "object" || patch === null || Array.isArray(patch)) {
    return patch;
  }
  const base: Obj =
    typeof target === "object" && target !== null && !Array.isArray(target)
      ? { ...(target as Obj) }
      : {};
  for (const [key, value] of Object.entries(patch)) {
    if (value === null) delete base[key];
    else base[key] = mergePatch(base[key], value);
  }
  return base;
}

function matches(item: Obj, filter: Obj | null | undefined): boolean {
  if (!filter) return true;
  if (filter.and) return (filter.and as Obj[]).every((f) => matches(item, f));
  if (filter.or) return (filter.or as Obj[]).some((f) => matches(item, f));
  if (filter.not) return !matches(item, filter.not as Obj);
  const condition = filter.condition as {
    field: string;
    value_type?: string;
    op: string;
    value?: Json;
  };
  if (!condition) throw new Refusal("INVALID", "Unknown filter.");
  const found = item[condition.field] ?? null;
  if (condition.op === "isnull") return found === null;
  if (!condition.value_type || condition.value === undefined) {
    throw new Refusal("INVALID", `"${condition.op}" needs a type and a value.`);
  }
  if (found === null) return false;
  const read = (value: Json) =>
    condition.value_type === "datetime" ? Date.parse(String(value)) : value;
  const [a, b] = [read(found), read(condition.value)] as [number, number];
  switch (condition.op) {
    case "exact":
      return a === b;
    case "ne":
      return a !== b;
    case "gt":
      return a > b;
    case "gte":
      return a >= b;
    case "lt":
      return a < b;
    case "lte":
      return a <= b;
    default:
      throw new Refusal("INVALID", `Unknown lookup ${condition.op}.`);
  }
}

export class FakeAppApi {
  now = new Date("2026-12-16T12:00:00Z");
  nodes: Array<{ name: string; isDefault: boolean }> = [];
  tenantTimeZone: string | null = "UTC";
  members: FakeMember[] = [];
  agents: Array<{ node: string; id: string; version: string; name: Json }> = [];
  callers = new Map<string, FakeCaller>();
  flows: FakeFlow[] = [];
  collections: FakeCollection[] = [];
  records: StoredRecord[] = [];
  tasks: FakeTask[] = [];
  runs: FakeRun[] = [];
  duties: FakeDuty[] = [];
  decisions: FakeDecision[] = [];
  budgets: FakeBudget[] = [];
  scriptTools: Array<{ pin: string; bundledApp: string | null }> = [];
  notices: Array<{
    subject: string;
    title: string;
    body: string;
    link: string | null;
  }> = [];
  /** The notice of each subject and idempotency key, by its ID. */
  private keyedNotices = new Map<string, string>();
  /** The delivery time each idempotency key was first sent with. */
  private keyedEvents = new Map<string, string | null>();
  events: Array<{
    node: string;
    topic: string;
    payload: Json;
    key: string | null;
    deliverAt: string | null;
  }> = [];
  /** Every request's operation name and root fields, in order. */
  requests: Array<{ name: string; fields: string[] }> = [];
  /** Runs before each request, to change data in the middle of a read. */
  beforeRequest:
    | ((name: string, variables: Obj) => void | Promise<void>)
    | null = null;
  /** Runs once a request is carried out; an error here is a lost answer. */
  afterRequest: ((name: string) => void) | null = null;
  private ids = 0;

  id(): string {
    this.ids += 1;
    return `00000000-0000-4000-8000-${String(this.ids).padStart(12, "0")}`;
  }

  // --- Seeding, without the rules a caller is held to ---

  addCollection(
    node: string,
    name: string,
    retentionDays: number | null = null,
  ): FakeCollection {
    const collection = { id: this.id(), node, name, retentionDays };
    this.collections.push(collection);
    return collection;
  }

  collection(node: string, name: string): FakeCollection {
    const found = this.collections.find(
      (c) => c.node === node && c.name === name,
    );
    if (!found) throw new Error(`No Collection ${name} in ${node}.`);
    return found;
  }

  insert(
    node: string,
    name: string,
    data: object,
    caller: FakeCaller,
    options: { id?: string; at?: string } = {},
  ): string {
    return this.append(
      this.collection(node, name).id,
      { ...data } as Obj,
      caller,
      options,
    ).id;
  }

  update(id: string, patch: object, caller: FakeCaller, at?: string): void {
    this.patch(this.record(id), patch as Obj, caller, at);
  }

  remove(id: string, caller: FakeCaller): void {
    const record = this.record(id);
    this.push(record, "DELETED", this.latest(record).data, [], caller);
  }

  restore(id: string, caller: FakeCaller): void {
    const record = this.record(id);
    this.push(record, "RESTORED", this.latest(record).data, [], caller);
  }

  record(id: string): StoredRecord {
    const found = this.records.find((r) => r.id === id);
    if (!found) throw new Error(`No Record ${id}.`);
    return found;
  }

  latest(record: StoredRecord): Version {
    return record.versions[record.versions.length - 1];
  }

  /** The current data of the live Records in a Collection. */
  live(node: string, name: string): Array<Obj & { id: string }> {
    const { id } = this.collection(node, name);
    return this.records
      .filter((r) => r.collectionId === id && !this.isDeleted(r))
      .map((r) => ({ ...this.latest(r).data, id: r.id }));
  }

  private isDeleted(record: StoredRecord): boolean {
    return this.latest(record).changeKind === "DELETED";
  }

  private append(
    collectionId: string,
    data: Obj,
    caller: FakeCaller,
    options: { id?: string; at?: string } = {},
  ): StoredRecord {
    const record: StoredRecord = {
      id: options.id ?? this.id(),
      collectionId,
      createdAt: options.at ?? this.now.toISOString(),
      versions: [],
    };
    this.push(record, "INSERTED", data, Object.keys(data), caller, options.at);
    this.records.push(record);
    return record;
  }

  private patch(
    record: StoredRecord,
    patch: Obj,
    caller: FakeCaller,
    at?: string,
  ) {
    const before = this.latest(record).data;
    const data = mergePatch(before, patch) as Obj;
    const changed = [
      ...new Set([...Object.keys(before), ...Object.keys(data)]),
    ].filter((k) => JSON.stringify(before[k]) !== JSON.stringify(data[k]));
    this.push(record, "UPDATED", data, changed, caller, at);
  }

  private push(
    record: StoredRecord,
    changeKind: Version["changeKind"],
    data: Obj,
    changedFields: string[],
    caller: FakeCaller,
    at = this.now.toISOString(),
  ) {
    record.versions.push({
      version: record.versions.length + 1,
      changeKind,
      data: structuredClone(data),
      changedFields,
      provenance: {
        changedBy: caller.subject,
        changedAt: at,
        runId: caller.runId ?? null,
        appVersionId: caller.appVersionId ?? null,
        scriptToolVersion: caller.scriptToolVersion ?? null,
      },
    });
  }

  // --- Requests ---

  /** The `fetch` to hand to the code under test. */
  readonly fetch = async (
    input: RequestInfo | URL,
    init?: RequestInit,
  ): Promise<Response> => {
    const request = new Request(input, init);
    if (new URL(request.url).pathname !== "/api/app") {
      return new Response("Not found", { status: 404 });
    }
    const token = (request.headers.get("authorization") ?? "").replace(
      /^Bearer /,
      "",
    );
    const caller = this.callers.get(token);
    if (!caller) return new Response("Unauthorized", { status: 401 });
    const { query, variables } = (await request.json()) as {
      query: string;
      variables?: Obj;
    };
    const name = /^\s*(?:query|mutation)\s+(\w+)/.exec(query)?.[1] ?? "";
    try {
      await this.beforeRequest?.(name, variables ?? {});
      const data = this.execute(name, query, variables ?? {}, caller);
      this.afterRequest?.(name);
      return Response.json({ data });
    } catch (err) {
      const refused = err instanceof Refusal;
      return Response.json({
        data: null,
        errors: [
          {
            message: err instanceof Error ? err.message : String(err),
            extensions: { code: refused ? err.code : "GRAPHQL_VALIDATION" },
          },
        ],
      });
    }
  };

  private execute(
    name: string,
    query: string,
    variables: Obj,
    caller: FakeCaller,
  ): Obj {
    const operation = new Parser(query).operation();
    this.requests.push({ name, fields: operation.fields.map((f) => f.name) });
    for (const [variable, type] of operation.variables) {
      if (type.endsWith("!") && (variables[variable] ?? null) === null) {
        throw new Error(`$${variable} is required.`);
      }
    }
    for (const key of Object.keys(variables)) {
      if (!operation.variables.has(key)) throw new Error(`Unknown $${key}.`);
    }
    const resolve = (argument: Argument): Json => {
      if ("variable" in argument) {
        if (!operation.variables.has(argument.variable)) {
          throw new Error(`$${argument.variable} is not declared.`);
        }
        return variables[argument.variable] ?? null;
      }
      if ("list" in argument) return argument.list.map(resolve);
      if ("object" in argument) {
        return Object.fromEntries(
          Object.entries(argument.object).map(([k, v]) => [k, resolve(v)]),
        );
      }
      return argument.value;
    };
    const data: Obj = {};
    for (const field of operation.fields) {
      const args: Obj = {};
      for (const [key, value] of Object.entries(field.args)) {
        args[key] = resolve(value);
      }
      data[field.alias] = this.project(
        this.root(operation.kind, field.name, args, caller),
        field,
      );
    }
    return data;
  }

  private project(value: Json, selection: Selection): Json {
    if (value === null || value === undefined) return null;
    if (Array.isArray(value))
      return value.map((v) => this.project(v, selection));
    if (!selection.fields) return structuredClone(value);
    return Object.fromEntries(
      selection.fields.map((field) => {
        const object = value as Obj;
        if (!(field.name in object)) {
          throw new Error(`Unknown field ${field.name} on ${selection.name}.`);
        }
        return [field.alias, this.project(object[field.name], field)];
      }),
    );
  }

  private member(subject: string): FakeMember | undefined {
    return this.members.find((m) => m.subject === subject);
  }

  private approved(caller: FakeCaller): FakeFlow[] {
    return this.flows.filter(
      (f) => f.tool === caller.scriptToolVersion && f.node === caller.runNode,
    );
  }

  /** Whether the Run behind the token, if one is, may read `effect` there. */
  private runReads(caller: FakeCaller, source: string, effect: string) {
    return (
      caller.runNode === undefined ||
      caller.runNode === source ||
      this.approved(caller).some(
        (f) => f.source === source && f.read.includes(effect),
      )
    );
  }

  private memberReads(subject: string, node: string): boolean {
    const member = this.member(subject);
    return Boolean(member?.isTenantAdministrator || member?.nodeRoles[node]);
  }

  private canRead(caller: FakeCaller, node: string, effect: string): boolean {
    return (
      this.runReads(caller, node, effect) &&
      this.memberReads(caller.subject, node)
    );
  }

  /** Records a read of every Node of `effect` the caller reaches. */
  private readNodes(caller: FakeCaller, effect: string, only?: Json): string[] {
    const nodes = this.nodes
      .map((n) => n.name)
      .filter((n) => (!only || n === only) && this.canRead(caller, n, effect));
    for (const node of nodes) this.saw(caller, node, effect);
    return nodes;
  }

  private saw(caller: FakeCaller, source: string, effect: string) {
    if (caller.runNode === undefined) return;
    caller.seen ??= { sources: new Set(), pages: new Map() };
    caller.seen.sources.add(`${source} ${effect}`);
  }

  private canSee(caller: FakeCaller, task: FakeTask): boolean {
    return !task.hiddenFrom?.includes(caller.subject);
  }

  /** Whether the person reads every Task of the Tenant, as things are now. */
  private seesEverything(caller: FakeCaller): boolean {
    return (
      this.nodes.every((n) => this.canRead(caller, n.name, "aidash:tasks")) &&
      this.tasks.every((t) => this.canSee(caller, t))
    );
  }

  /** Refuses what a Run writes with data no approved flow lets go to `to`. */
  private requireOutput(caller: FakeCaller, to: string) {
    const { runNode: own, seen } = caller;
    if (own === undefined || !seen) return;
    const flows = this.approved(caller).filter(
      (f) =>
        f.to === to ||
        (f.to.endsWith(".*") && to.startsWith(f.to.slice(0, -1))),
    );
    const refuse = (why: string) => {
      throw new Refusal("INVALID", why);
    };
    let crossed = false;
    for (const read of seen.sources) {
      const [source, effect] = read.split(" ");
      if (source === own) continue;
      crossed = true;
      if (!flows.some((f) => f.source === source && f.read.includes(effect))) {
        refuse(`no approved data flow lets ${read} go to ${to}`);
      }
      if (source !== "tenant" && !this.memberReads(caller.subject, source)) {
        throw new Refusal("FORBIDDEN", "What was read is no longer in view.");
      }
    }
    const whole = seen.pages.size > 0;
    if (!whole && !(crossed && flows.some((f) => f.coverage === "complete"))) {
      return;
    }
    const readAll = [...seen.pages.values()].some(({ total, ranges }) => {
      let end = 0;
      for (const [from, till] of ranges.sort((a, b) => a[0] - b[0])) {
        if (from <= end) end = Math.max(end, till);
      }
      return end >= total;
    });
    if (!readAll) refuse("this output needs all of the data it is about");
    if (!this.seesEverything(caller)) {
      throw new Refusal("UNPROCESSABLE", NOT_EVERYTHING);
    }
  }

  /** `tasks(coverage: COMPLETE)`: every Task of the Tenant, or a refusal. */
  private everyTask(caller: FakeCaller, args: Obj) {
    if (args.node || args.filter || args.sort) {
      throw new Refusal("INVALID", "COMPLETE takes no node, filter or sort.");
    }
    if (!this.seesEverything(caller)) {
      throw new Refusal("UNPROCESSABLE", NOT_EVERYTHING);
    }
    const page = this.page(this.tasks, args);
    if (caller.runNode !== undefined) {
      this.readNodes(caller, "aidash:tasks");
      const list = JSON.stringify(this.tasks.map((t) => t.id));
      const pages = caller.seen!.pages;
      const read = pages.get(list) ?? { total: page.total, ranges: [] };
      const from = (args.offset as number) ?? 0;
      read.ranges.push([from, from + page.items.length]);
      pages.set(list, read);
    }
    return page;
  }

  private require(
    caller: FakeCaller,
    node: string,
    need: "read" | "use" | "administer",
    effect = "records:read",
  ) {
    if (
      need === "read"
        ? !this.runReads(caller, node, effect)
        : caller.runNode !== undefined && caller.runNode !== node
    ) {
      throw new Refusal("FORBIDDEN", `This Run does not ${need} ${node}.`);
    }
    const member = this.member(caller.subject);
    const role = member?.isTenantAdministrator
      ? "admin"
      : member?.nodeRoles[node];
    const allowed =
      need === "read"
        ? Boolean(role)
        : need === "use"
          ? role === "admin" || role === "member"
          : role === "admin";
    if (!allowed) throw new Refusal("FORBIDDEN", `No ${need} on ${node}.`);
    if (need === "read") this.saw(caller, node, effect);
  }

  private find(args: Obj): FakeCollection {
    const id = args.collectionId ?? args.id;
    const found = this.collections.find(
      (c) =>
        c.node === args.node &&
        (id ? c.id === id : c.name === (args.collectionName ?? args.name)),
    );
    if (!found) throw new Refusal("NOT_FOUND", "Collection not found.");
    return found;
  }

  private page(items: object[], args: Obj): { items: Obj[]; total: number } {
    const kept = (items as Obj[]).filter((i) => matches(i, args.filter as Obj));
    const sort = args.sort as Array<{ field: string }> | null | undefined;
    if (sort?.length) {
      const [{ field }] = sort;
      kept.sort((a, b) => String(a[field]).localeCompare(String(b[field])));
    }
    const offset = (args.offset as number) ?? 0;
    const limit = Math.min((args.limit as number) ?? 100, MAX_PAGE);
    return { items: kept.slice(offset, offset + limit), total: kept.length };
  }

  private view(record: StoredRecord): Obj {
    const latest = this.latest(record);
    const [first] = record.versions;
    const deleted = latest.changeKind === "DELETED";
    return {
      id: record.id,
      collectionId: record.collectionId,
      version: latest.version,
      data: latest.data,
      createdBy: first.provenance.changedBy,
      createdAt: record.createdAt,
      updatedBy: latest.provenance.changedBy,
      updatedAt: latest.provenance.changedAt,
      deletedAt: deleted ? latest.provenance.changedAt : null,
      deletedBy: deleted ? latest.provenance.changedBy : null,
      purgeAfter: null,
    };
  }

  /** One key per person, and only for a built-in app acting for them. */
  private appKey({ appVersionId, scriptToolVersion, subject }: FakeCaller) {
    if (!appVersionId && !scriptToolVersion?.startsWith("aidash.")) return null;
    const key = new Uint8Array(32);
    key.set(new TextEncoder().encode(subject));
    return btoa(String.fromCharCode(...key))
      .replaceAll("+", "-")
      .replaceAll("/", "_")
      .replaceAll("=", "");
  }

  /** A page's own Placement; a Script Run names one of the same app. */
  private placementSettings(caller: FakeCaller, id?: string | null): Json {
    if (caller.placement) {
      return !id || id === caller.placement.placementId
        ? caller.placement
        : null;
    }
    if (!id || !caller.scriptToolVersion?.startsWith("aidash.")) return null;
    const placed = [...this.callers.values()].find(
      (c) => c.placement?.placementId === id,
    );
    return placed?.placement ?? null;
  }

  private visible<T extends { node: string }>(
    items: T[],
    caller: FakeCaller,
    effect: string,
    node: Json,
  ): T[] {
    const nodes = this.readNodes(caller, effect, node);
    return items.filter((i) => nodes.includes(i.node));
  }

  /** The Nodes whose items a read of all Nodes gives, and `tenant` with them. */
  private sources(caller: FakeCaller, effect: string): string[] {
    const nodes = this.readNodes(caller, effect);
    if (!this.runReads(caller, "tenant", effect)) return nodes;
    this.saw(caller, "tenant", effect);
    return [...nodes, "tenant"];
  }

  private root(
    kind: string,
    name: string,
    args: Obj,
    caller: FakeCaller,
  ): Json {
    if (kind === "mutation") return this.mutate(name, args, caller);
    const node = args.node as string;
    switch (name) {
      case "me":
        return {
          tenant: "acme",
          subject: caller.subject,
          appKey: this.appKey(caller),
        };
      case "placementSettings":
        return this.placementSettings(caller, args.id as string | null);
      case "settings": {
        const member = this.member(caller.subject);
        return {
          viewer: {
            subject: caller.subject,
            displayName: member?.displayName ?? null,
            timeZone: member?.timeZone ?? null,
            locale: member?.locale ?? "en",
          },
          tenant: {
            name: "acme",
            label: "Acme",
            defaultTimeZone: this.tenantTimeZone,
          },
          nodes: this.visible(
            this.nodes.map((n) => ({ ...n, node: n.name })),
            caller,
            "aidash:settings",
            null,
          ),
        };
      }
      case "people": {
        const readable = this.readNodes(caller, "aidash:people");
        const members = this.members.flatMap((m) => {
          const nodeRoles = Object.fromEntries(
            Object.entries(m.nodeRoles).filter(([n]) => readable.includes(n)),
          );
          return Object.keys(nodeRoles).length > 0
            ? [
                {
                  subject: m.subject,
                  displayName: m.displayName,
                  nodeRoles,
                  isTenantAdministrator: m.isTenantAdministrator ?? false,
                },
              ]
            : [];
        });
        return {
          members: this.page(members, args).items,
          agents: this.page(
            this.agents.filter((a) => readable.includes(a.node)),
            args,
          ).items,
        };
      }
      case "tasks":
        if (args.coverage === "COMPLETE") return this.everyTask(caller, args);
        return this.page(
          this.visible(this.tasks, caller, "aidash:tasks", node).filter((t) =>
            this.canSee(caller, t),
          ),
          args,
        );
      case "runs":
        return this.page(
          this.visible(this.runs, caller, "aidash:runs", node),
          args,
        );
      case "duties":
        return this.page(
          this.visible(this.duties, caller, "aidash:duties", node),
          args,
        );
      case "decisions": {
        const nodes = this.readNodes(caller, "aidash:decisions");
        return this.page(
          this.decisions.filter(
            (d) =>
              (d.node === null || nodes.includes(d.node)) &&
              (d.subject === undefined || d.subject === caller.subject),
          ),
          args,
        );
      }
      case "spend": {
        const sources = this.sources(caller, "aidash:spend");
        return this.page(
          this.budgets.filter((b) =>
            sources.includes(b.scopeKind === "node" ? b.scopeRef : "tenant"),
          ),
          args,
        );
      }
      case "scriptTool": {
        this.require(caller, node, "read", "aidash:settings");
        const found = this.scriptTools.find(
          (t) => t.pin === `${args.id}@${args.version}`,
        );
        if (!found) throw new Refusal("NOT_FOUND", "Script tool not found.");
        return {
          id: args.id,
          version: args.version,
          bundledApp: found.bundledApp,
        };
      }
      case "collections":
        this.require(caller, node, "read");
        return this.collections.filter((c) => c.node === node);
      case "records": {
        this.require(caller, node, "read");
        const collection = this.find(args);
        const live = this.records
          .filter(
            (r) =>
              r.collectionId === collection.id &&
              (args.includeDeleted === true || !this.isDeleted(r)),
          )
          .sort(
            (a, b) =>
              a.createdAt.localeCompare(b.createdAt) ||
              a.id.localeCompare(b.id),
          )
          .filter((r) => matches(this.latest(r).data, args.filter as Obj))
          .map((r) => this.view(r));
        const { items, total } = this.page(live, { ...args, filter: null });
        return {
          records: items,
          total,
          limit: args.limit ?? 100,
          offset: args.offset ?? 0,
          references: null,
        };
      }
      case "record": {
        this.require(caller, node, "read");
        const collection = this.find({ ...args, id: undefined });
        const found = this.records.find(
          (r) =>
            r.id === args.id &&
            r.collectionId === collection.id &&
            !this.isDeleted(r),
        );
        return found ? this.view(found) : null;
      }
      case "recordVersions": {
        this.require(caller, node, "read");
        const collection = this.find(args);
        const record = this.records.find(
          (r) => r.id === args.recordId && r.collectionId === collection.id,
        );
        if (!record) return [];
        const offset = (args.offset as number) ?? 0;
        return [...record.versions]
          .reverse()
          .slice(offset, offset + ((args.limit as number) ?? 100))
          .map((v) => ({
            ...v,
            id: `${record.id}-${v.version}`,
            recordId: record.id,
            collectionId: collection.id,
            provenance: { ...v.provenance, causeEventId: null },
            evidence: null,
          }));
      }
      default:
        throw new Error(`Unknown query ${name}.`);
    }
  }

  private change(
    collection: FakeCollection,
    operation: Obj,
    caller: FakeCaller,
  ): { changeKind: string; record: StoredRecord } {
    if (operation.op === "insert") {
      const id = operation.id as string | undefined;
      // A deleted Record keeps its ID.
      if (id && this.records.some((r) => r.id === id)) {
        throw new Refusal("DUPLICATE_KEY", `record ${id} already exists`);
      }
      return {
        changeKind: "INSERTED",
        record: this.append(collection.id, operation.data as Obj, caller, {
          id,
        }),
      };
    }
    const record = this.records.find(
      (r) =>
        r.id === operation.id &&
        r.collectionId === collection.id &&
        !this.isDeleted(r),
    );
    if (!record) throw new Refusal("NOT_FOUND", "Record not found.");
    if (this.latest(record).version !== operation.expected_version) {
      throw new Refusal("VERSION_CONFLICT", "The Record has changed.");
    }
    if (operation.op === "update") {
      this.patch(record, operation.patch as Obj, caller);
      return { changeKind: "UPDATED", record };
    }
    if (operation.op !== "delete") {
      throw new Error(`Unknown operation ${operation.op}.`);
    }
    this.push(record, "DELETED", this.latest(record).data, [], caller);
    return { changeKind: "DELETED", record };
  }

  private requireWrite(caller: FakeCaller, node: string, args: Obj) {
    this.require(caller, node, "use");
    this.requireOutput(caller, `collection:${this.find(args).name}`);
  }

  private mutate(name: string, args: Obj, caller: FakeCaller): Json {
    const node = args.node as string;
    const outcome = ({ record }: { record: StoredRecord }) => ({
      record: this.view(record),
      version: this.latest(record).version,
      changedFields: this.latest(record).changedFields,
    });
    switch (name) {
      case "notify": {
        const key = args.idempotencyKey as string | null | undefined;
        this.requireOutput(caller, "bell");
        const sender = caller.dutyId ? `duty:${caller.dutyId}` : "person";
        const kept = key ? `${caller.subject}\n${sender}\n${key}` : null;
        const first = kept && this.keyedNotices.get(kept);
        if (first) return { id: first };
        const id = this.id();
        if (kept) this.keyedNotices.set(kept, id);
        this.notices.push({
          subject: caller.subject,
          title: args.title as string,
          body: args.body as string,
          link: (args.link as string) ?? null,
        });
        return { id };
      }
      case "emitEvent": {
        this.require(caller, node, "use");
        this.requireOutput(caller, `topic:${args.topic}`);
        const event = {
          node,
          topic: args.topic as string,
          payload: args.payload,
          key: (args.key as string) ?? null,
          deliverAt: (args.deliverAt as string) ?? null,
        };
        const once = args.idempotencyKey as string | null | undefined;
        if (once && this.keyedEvents.has(once)) {
          const deliverAt = this.keyedEvents.get(once) ?? null;
          return {
            eventId: once,
            delayed: deliverAt !== null,
            deliverAt,
            receivers: 0,
          };
        }
        if (once) this.keyedEvents.set(once, event.deliverAt);
        if (event.key) {
          this.events = this.events.filter((e) => e.key !== event.key);
        }
        this.events.push(event);
        return {
          eventId: this.id(),
          delayed: event.deliverAt !== null,
          deliverAt: event.deliverAt,
          receivers: 1,
        };
      }
      case "createCollection":
        this.require(caller, node, "administer");
        if (
          this.collections.some((c) => c.node === node && c.name === args.name)
        ) {
          throw new Refusal("CONFLICT", "That name is taken.");
        }
        return this.addCollection(
          node,
          args.name as string,
          (args.retentionDays as number) ?? null,
        );
      case "updateCollectionRetention": {
        this.require(caller, node, "administer");
        const found = this.find(args);
        found.retentionDays = args.retentionDays as number;
        return found;
      }
      case "insertRecord":
        this.requireWrite(caller, node, args);
        return outcome(
          this.change(
            this.find(args),
            { op: "insert", data: args.data },
            caller,
          ),
        );
      case "updateRecord":
        this.requireWrite(caller, node, { ...args, id: undefined });
        return outcome(
          this.change(
            this.find({ ...args, id: undefined }),
            {
              op: "update",
              id: args.id,
              expected_version: args.expectedVersion,
              patch: args.patch,
            },
            caller,
          ),
        );
      case "batchWriteRecords": {
        this.requireWrite(caller, node, args);
        const collection = this.find(args);
        const saved = structuredClone(this.records);
        try {
          return (args.operations as Obj[]).map((operation) => {
            const { changeKind, record } = this.change(
              collection,
              operation,
              caller,
            );
            return { changeKind, record: this.view(record) };
          });
        } catch (err) {
          this.records = saved;
          throw err;
        }
      }
      default:
        throw new Error(`Unknown mutation ${name}.`);
    }
  }
}

// --- The Tenant most tests start from ---

export const REPORTS_APP_VERSION_ID = "ea37ac93-5a79-47c3-8b5e-7e1791c13443";
export const MEASURE_TOOL = "aidash.reports.measure-throughput@1.0.0";
export const PLACEMENT_ID = "plc-reports";

/** A write by `subject` through the Reports app. */
export function viaReports(subject: string): FakeCaller {
  return { subject, appVersionId: REPORTS_APP_VERSION_ID };
}

/**
 * Two Nodes: `default`, which everyone but erin reads, and `eng`. alice
 * administers the Tenant, bob administers `eng`, carol is a member of `default`
 * only, dave of both, and erin of `eng` only.
 */
export function createFakeTenant(
  options: {
    setUp?: boolean;
    settings?: Obj;
    viewer?: Partial<FakeMember>;
  } = {},
): FakeAppApi {
  const api = new FakeAppApi();
  api.nodes = [
    { name: "default", isDefault: true },
    { name: "eng", isDefault: false },
  ];
  const person = (
    subject: string,
    nodeRoles: Record<string, string>,
  ): FakeMember => ({
    subject,
    displayName: subject[0].toUpperCase() + subject.slice(1),
    nodeRoles,
    timeZone: "Asia/Tokyo",
    locale: "en",
  });
  api.members = [
    {
      ...person("alice", { default: "admin", eng: "admin" }),
      isTenantAdministrator: true,
    },
    person("bob", { default: "member", eng: "admin" }),
    person("carol", { default: "member" }),
    person("dave", { default: "member", eng: "member" }),
    person("erin", { eng: "member" }),
  ];
  api.agents = [
    { node: "eng", id: "agent-1", version: "1", name: { en: "Worker" } },
  ];
  for (const { subject } of api.members) {
    api.callers.set(`viewer-${subject}`, {
      ...viaReports(subject),
      placement: {
        placementId: PLACEMENT_ID,
        node: null,
        settings: options.settings ?? {},
      },
    });
    api.callers.set(`router-${subject}`, {
      subject,
      scriptToolVersion: "aidash.reports.report-router@1.0.0",
      // Report Duties live in the Tenant's default Node (ADR 0268).
      runNode: "default",
    });
  }
  api.scriptTools = [
    { pin: MEASURE_TOOL, bundledApp: "aidash.reports@1.0.0" },
    { pin: "acme.sales@2.0.0", bundledApp: null },
    { pin: "acme.sales@2.1.0", bundledApp: null },
  ];
  if (options.setUp !== false) {
    for (const { name: node } of api.nodes) {
      for (const kind of [
        "kgi",
        "kpi",
        "measurement",
        "certification",
        "follow",
      ]) {
        const { id } = api.addCollection(
          node,
          kind,
          kind === "measurement" ? 395 : null,
        );
        api.insert(
          node,
          kind,
          {
            recordKind: "aidash.reports.collection",
            collectionKind: kind,
            collectionId: id,
          },
          viaReports("alice"),
          { at: "2026-11-01T00:00:00.000Z" },
        );
      }
    }
  }
  return api;
}
