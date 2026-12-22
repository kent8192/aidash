/**
 * Built-in Reports App Server (#1868).
 *
 * Implements the web-standard `export default { fetch(request) }` contract.
 * Placement settings are always read live from `POST /api/app`
 * (`placementSettings`), never from query parameters or browser bridge messages
 * (#1658 decision 37). All rendering is deterministic and model-free.
 *
 * Every KGI and Certification write below checks the viewer's authority first.
 * `logic.ts` relies on that: it takes a write through this app as proof that its
 * writer held the authority at that moment.
 */

import {
  type AppApiClient,
  AppApiError,
  type CollectionStatus,
  createAppApiClient,
  loadReport,
  type LoadedReport,
  managedCollection,
  MARKER_RECORD_KIND,
  OPENED_RECORD_KIND,
  readRecords,
} from "./app_data.ts";
import {
  FOLLOW_RECORD_KIND,
  type FollowData,
  initialRouterState,
  MAX_BATCH_MINUTES,
  MIN_BATCH_MINUTES,
  ownFollow,
} from "./follow.ts";
import {
  AGGREGATIONS,
  canAdministerKgi,
  COLLECTION_KINDS,
  type CollectionKind,
  countForLimit,
  DIRECTIONS,
  type EvaluatedKgi,
  type KgiData,
  type KpiData,
  type LimitScope,
  MEASUREMENT_METHODS,
  type MeasurementMethod,
  normalizeSettings,
  PERIODS,
  type RecordEntry,
  recordProblem,
  type ReportsPlacementSettings,
  retentionMonthsToDays,
  type ViewerContext,
} from "./logic.ts";
import {
  BUNDLED_MEASUREMENT_TOOL,
  effectiveTimeZone,
  neededCollections,
  type OwnFollow,
  renderAlertBanner,
  renderCollectionsBanner,
  renderFollowDrawer,
  renderFollowDutyButton,
  renderKgiCreateDrawer,
  renderKgiEditDrawer,
  renderKpiCreateDrawer,
  renderKpiEditDrawer,
  renderMeasurementDrawer,
  renderReportHtml,
  renderRetentionDriftBanner,
  servableKgis,
} from "./views.ts";

const DEFAULT_API_URL = "http://api.aidash.internal/";
const VIEWER_TOKEN_HEADER = "x-aidash-viewer-token";
const ADMISSION_ATTEMPTS = 3;
const DELETE_BATCH = 200;
const MAX_NAME_CHARS = 80;

export interface HandlerOptions {
  apiUrl?: string;
  fetch?: typeof globalThis.fetch;
  now?: () => Date;
}

function resolveDefaultApiUrl(): string {
  try {
    const env = Deno.env.get("AIDASH_API_URL")?.trim();
    if (env) return env;
  } catch {
    // Hardened App Pod launches Deno without --allow-env; fall back to fixed host.
  }
  return DEFAULT_API_URL;
}

function htmlResponse(body: string, status = 200): Response {
  return new Response(body, {
    status,
    headers: {
      "content-type": "text/html; charset=utf-8",
      "cache-control": "private, no-store",
      "x-content-type-options": "nosniff",
    },
  });
}

const invalid = (message: string) => new AppApiError(message, "INVALID", 422);
const forbidden = (message: string) =>
  new AppApiError(message, "FORBIDDEN", 403);
const notFound = (message: string) =>
  new AppApiError(message, "NOT_FOUND", 404);
const conflict = (message: string) =>
  new AppApiError(message, "VERSION_CONFLICT", 409);

interface Placement {
  placementId: string | null;
  node: string | null;
  settings: ReportsPlacementSettings;
}

async function readPlacement(client: AppApiClient): Promise<Placement> {
  const { placementSettings: raw } = await client.graphql<{
    placementSettings: {
      placementId: string | null;
      node: string | null;
      settings: unknown;
    } | null;
  }>(
    `query Reports_placement { placementSettings { placementId node settings } }`,
  );
  if (!raw) {
    throw new AppApiError(
      "Placement settings missing from App API.",
      "INVALID",
      502,
    );
  }
  let settings = raw.settings;
  if (typeof settings === "string") {
    try {
      settings = JSON.parse(settings);
    } catch {
      settings = null;
    }
  }
  return {
    placementId: raw.placementId,
    node: raw.node?.trim() || null,
    settings: normalizeSettings(
      typeof settings === "object" && settings !== null
        ? (settings as Partial<ReportsPlacementSettings>)
        : null,
    ),
  };
}

function text(form: FormData, name: string): string {
  const value = form.get(name);
  return typeof value === "string" ? value.trim() : "";
}

function texts(form: FormData, name: string): string[] {
  return [
    ...new Set(
      form
        .getAll(name)
        .filter((v): v is string => typeof v === "string" && v.trim() !== "")
        .map((v) => v.trim()),
    ),
  ];
}

function requiredText(form: FormData, name: string, label: string): string {
  const value = text(form, name);
  if (!value) throw invalid(`${label} is required.`);
  return value;
}

function requiredNumber(form: FormData, name: string, label: string): number {
  const value = Number(requiredText(form, name, label));
  if (!Number.isFinite(value)) {
    throw invalid(`${label} must be a valid number.`);
  }
  return value;
}

/** A field that must hold one of `allowed`; empty means `fallback`. */
function choice<T extends string>(
  form: FormData,
  name: string,
  label: string,
  allowed: readonly T[],
  fallback: T,
): T {
  const value = text(form, name) || fallback;
  if (!allowed.includes(value as T)) throw invalid(`${label} is not known.`);
  return value as T;
}

function paceThreshold(form: FormData, fallback: number): number {
  if (!text(form, "pace_threshold")) return fallback;
  const value = requiredNumber(form, "pace_threshold", "Pace threshold");
  if (value <= 0 || value > 1) {
    throw invalid("Pace threshold must be above 0 and at most 1.");
  }
  return value;
}

function timeZone(form: FormData, fallback: string): string {
  const value = text(form, "time_zone") || fallback;
  try {
    new Intl.DateTimeFormat("en", { timeZone: value });
    return value;
  } catch {
    throw invalid(`"${value}" is not a time zone.`);
  }
}

function deadline(form: FormData): string | null {
  const value = text(form, "deadline");
  if (!value) return null;
  const at = Date.parse(value);
  if (Number.isNaN(at)) throw invalid("Deadline must be an ISO-8601 time.");
  return new Date(at).toISOString();
}

function successor(form: FormData, state: LoadedReport): string | null {
  const id = text(form, "successor_id");
  if (!id) return null;
  if (!state.people.some((p) => p.id === id && p.kind === "member")) {
    throw invalid(`Successor "${id}" is not a member in your view.`);
  }
  return id;
}

/** The version the person saw. Acting on another one would act unseen (d9). */
function requireShownVersion(form: FormData, record: { version: number }) {
  if (Number(text(form, "expected_version")) !== record.version) {
    throw conflict(
      `This changed since you opened it (now v${record.version}). Look at it again.`,
    );
  }
}

async function readForm(request: Request): Promise<FormData> {
  if (!request.headers.get("content-type")) return new FormData();
  try {
    return await request.formData();
  } catch {
    throw invalid("The form could not be read.");
  }
}

function requireReadableNode(viewer: ViewerContext, node: string) {
  if (!viewer.readableNodes.includes(node)) {
    throw forbidden("Node is outside your readable view.");
  }
}

function administers(viewer: ViewerContext, node: string): boolean {
  return viewer.isTenantAdmin || viewer.administeredNodes.includes(node);
}

function requireCollection(
  state: LoadedReport,
  node: string,
  kind: CollectionKind,
): CollectionStatus & { id: string } {
  const collection = managedCollection(state.collections, node, kind);
  if (!collection) {
    throw invalid(
      `Reports is not set up in ${node}: it has no ${kind} Collection of its own there. An administrator of the Node can set it up.`,
    );
  }
  return collection;
}

async function insertRecord(
  client: AppApiClient,
  collection: { node: string; id: string },
  data: unknown,
): Promise<string> {
  const { insertRecord: outcome } = await client.graphql<{
    insertRecord: { record: { id: string } };
  }>(
    `mutation Reports_insert($node: String!, $collection: ID, $data: JSON!) {
      insertRecord(node: $node, collectionId: $collection, data: $data) { record { id } }
    }`,
    { node: collection.node, collection: collection.id, data },
  );
  return outcome.record.id;
}

async function updateRecord(
  client: AppApiClient,
  collection: { node: string; id: string },
  record: { id: string; version: number },
  patch: unknown,
): Promise<void> {
  await client.graphql(
    `mutation Reports_update($node: String!, $collection: ID, $id: ID!, $expected: Int!, $patch: JSON!) {
      updateRecord(node: $node, collectionId: $collection, id: $id, expectedVersion: $expected, patch: $patch) { version }
    }`,
    {
      node: collection.node,
      collection: collection.id,
      id: record.id,
      expected: record.version,
      patch,
    },
  );
}

async function batchWrite(
  client: AppApiClient,
  collection: { node: string; id: string },
  operations: unknown[],
): Promise<void> {
  await client.graphql(
    `mutation Reports_batch($node: String!, $collection: ID, $operations: JSON!) {
      batchWriteRecords(node: $node, collectionId: $collection, operations: $operations) { changeKind }
    }`,
    { node: collection.node, collection: collection.id, operations },
  );
}

interface MeasurementChoice {
  measurementMethod: MeasurementMethod;
  scriptToolVersion: string | null;
  marketplaceVersion: string | null;
}

/** Checks that `pin` names an exact Script tool version this Node can see. */
async function requireScriptTool(
  client: AppApiClient,
  node: string,
  pin: string,
): Promise<{ bundledApp: string | null }> {
  const at = pin.lastIndexOf("@");
  if (at <= 0 || at === pin.length - 1) {
    throw invalid(`"${pin}" must name a Script tool as id@version.`);
  }
  try {
    const { scriptTool } = await client.graphql<{
      scriptTool: { bundledApp: string | null };
    }>(
      `query Reports_scriptTool($node: String!, $id: String!, $version: String!) {
        scriptTool(node: $node, id: $id, version: $version) { bundledApp }
      }`,
      { node, id: pin.slice(0, at), version: pin.slice(at + 1) },
    );
    return scriptTool;
  } catch (err) {
    if (err instanceof AppApiError && err.code === "NOT_FOUND") {
      throw invalid(`Script tool "${pin}" was not found in ${node}.`);
    }
    throw err;
  }
}

/** How an indicator is measured, with the exact version that measures it. */
async function measurementChoice(
  client: AppApiClient,
  form: FormData,
  kind: "kgi" | "kpi",
  node: string,
  current: Partial<MeasurementChoice> | null,
): Promise<MeasurementChoice> {
  const measurementMethod = choice(
    form,
    "measurement_method",
    "Measurement method",
    MEASUREMENT_METHODS,
    current?.measurementMethod ?? "certified_script",
  );
  if (kind === "kgi" && measurementMethod === "self_reported") {
    throw invalid("A number a model wrote never counts for a KGI.");
  }
  let scriptToolVersion: string | null = null;
  let marketplaceVersion: string | null = null;
  if (measurementMethod === "aidash_records") {
    scriptToolVersion = BUNDLED_MEASUREMENT_TOOL;
  } else if (measurementMethod === "certified_script") {
    scriptToolVersion =
      text(form, "script_tool_version") ||
      current?.scriptToolVersion ||
      BUNDLED_MEASUREMENT_TOOL;
  } else if (measurementMethod === "marketplace_measurement") {
    marketplaceVersion =
      text(form, "marketplace_version") || current?.marketplaceVersion || null;
    if (!marketplaceVersion) {
      throw invalid("Name the Marketplace measurement as id@version.");
    }
  }
  if (
    scriptToolVersion &&
    scriptToolVersion !== (current?.scriptToolVersion ?? null)
  ) {
    await requireScriptTool(client, node, scriptToolVersion);
  }
  if (
    marketplaceVersion &&
    marketplaceVersion !== (current?.marketplaceVersion ?? null)
  ) {
    const tool = await requireScriptTool(client, node, marketplaceVersion);
    if (tool.bundledApp !== null) {
      throw invalid(
        `"${marketplaceVersion}" comes with an app; it is not a Marketplace measurement.`,
      );
    }
  }
  return { measurementMethod, scriptToolVersion, marketplaceVersion };
}

/**
 * Carry-over keeps a Certification across one Marketplace version change, on an
 * administrator's word. It is written with every version change, so an earlier
 * yes never covers a later version.
 */
function carryOver(
  form: FormData,
  next: MeasurementChoice,
  current: Partial<MeasurementChoice>,
  canCertify: boolean,
): { marketplaceCarryOver?: boolean } {
  if (next.marketplaceVersion === (current.marketplaceVersion ?? null)) {
    return {};
  }
  return {
    marketplaceCarryOver: canCertify && text(form, "carry_over") === "true",
  };
}

/** Only what differs, so an unchanged field keeps the writer it had. */
function changedOnly(
  next: Record<string, unknown>,
  current: Record<string, unknown>,
): Record<string, unknown> {
  return Object.fromEntries(
    Object.entries(next).filter(
      ([key, value]) => (current[key] ?? null) !== (value ?? null),
    ),
  );
}

/** One request: the viewer's authority, clock and Placement, and what it saw. */
class ReportsRequest {
  constructor(
    readonly client: AppApiClient,
    readonly placement: Placement,
    private readonly clock: () => Date,
    public now: Date,
    public state: LoadedReport,
  ) {}

  static async open(
    client: AppApiClient,
    clock: () => Date,
    opening: boolean,
  ): Promise<ReportsRequest> {
    const now = clock();
    const placement = await readPlacement(client);
    const state = await loadReport(client, {
      now,
      settings: placement.settings,
      opening,
    });
    return new ReportsRequest(client, placement, clock, now, state);
  }

  get settings(): ReportsPlacementSettings {
    return this.placement.settings;
  }

  get retentionDays(): number {
    return retentionMonthsToDays(this.settings.measurement_retention_months);
  }

  async reload(): Promise<void> {
    this.now = this.clock();
    this.state = await loadReport(this.client, {
      now: this.now,
      settings: this.settings,
    });
  }

  page(bannerHtml = "", status = 200): Response {
    const { state } = this;
    return htmlResponse(
      renderReportHtml(
        state,
        bannerHtml +
          renderCollectionsBanner(state.collections, state.viewer) +
          renderRetentionDriftBanner(
            this.driftedRetention(),
            this.retentionDays,
          ),
      ),
      status,
    );
  }

  async done(message: string, extraHtml = ""): Promise<Response> {
    await this.reload();
    return this.page(renderAlertBanner(message, "success") + extraHtml);
  }

  driftedRetention(): (CollectionStatus & { id: string })[] {
    const { collections, viewer } = this.state;
    return viewer.readableNodes.flatMap((node) => {
      const own = managedCollection(collections, node, "measurement");
      return own &&
        administers(viewer, node) &&
        own.retentionDays !== this.retentionDays
        ? [own]
        : [];
    });
  }

  /** Applies the Placement's retention to Reports' own Collections, by ID. */
  async syncRetention(nodes: readonly string[]): Promise<string[]> {
    const drifted = this.driftedRetention().filter((c) =>
      nodes.includes(c.node),
    );
    for (const collection of drifted) {
      await this.client.graphql(
        `mutation Reports_retention($node: String!, $id: ID, $days: Int) {
          updateCollectionRetention(node: $node, id: $id, retentionDays: $days) { id }
        }`,
        {
          node: collection.node,
          id: collection.id,
          days: this.retentionDays,
        },
      );
    }
    return drifted.map((c) => c.node);
  }

  /**
   * Soft-deletes Reports measurements past the retention period, from the
   * Collection Reports owns. Anything else in it stays, and an administrator
   * can restore what was deleted until Aidash purges it.
   */
  async expireMeasurements(node: string): Promise<number> {
    const collection = managedCollection(
      this.state.collections,
      node,
      "measurement",
    );
    if (!collection) return 0;
    const cutoff = this.now.getTime() - this.retentionDays * 86_400_000;
    const old = (await readRecords(this.client, node, collection.id)).filter(
      (r) =>
        r.data.recordKind !== MARKER_RECORD_KIND &&
        recordProblem("measurement", r.data) === null &&
        Date.parse(String(r.data.measuredAt)) < cutoff &&
        Date.parse(r.createdAt) < cutoff,
    );
    for (let at = 0; at < old.length; at += DELETE_BATCH) {
      await batchWrite(
        this.client,
        collection,
        old.slice(at, at + DELETE_BATCH).map((r) => ({
          op: "delete",
          id: r.id,
          expected_version: r.version,
        })),
      );
    }
    return old.length;
  }

  /**
   * Inserts an indicator unless its limit is reached. The insert also changes
   * the Collection's marker at the version read before the Records, so of two
   * people adding the last one at once, one starts over and sees the other's.
   */
  async admit(
    kind: "kgi" | "kpi",
    node: string,
    data: KgiData | KpiData,
    scope: LimitScope,
    targetId: string,
  ): Promise<void> {
    const limit = this.settings.limits[scope];
    for (let attempt = 1; ; attempt += 1) {
      const collection = requireCollection(this.state, node, kind);
      const count = countForLimit(
        scope,
        targetId,
        this.state.report.kgis,
        this.state.kpis,
      );
      if (count >= limit) {
        throw invalid(
          `The limit of ${limit} is reached (${count} active). End one first, or ask a Tenant Administrator to raise the limit.`,
        );
      }
      const marker = collection.marker as { id: string; version: number };
      try {
        await batchWrite(this.client, collection, [
          {
            op: "update",
            id: marker.id,
            expected_version: marker.version,
            patch: { lastAdmission: crypto.randomUUID() },
          },
          { op: "insert", data },
        ]);
        return;
      } catch (err) {
        const raced = err instanceof AppApiError && err.status === 409;
        if (!raced || attempt === ADMISSION_ATTEMPTS) throw err;
        await this.reload();
      }
    }
  }

  // --- Setup (F1) ---

  async setUpCollections(form: FormData): Promise<Response> {
    const { viewer, collections } = this.state;
    const node = requiredText(form, "node", "Node");
    requireReadableNode(viewer, node);
    if (!administers(viewer, node)) {
      throw forbidden(
        `Only administrators of ${node} may set Reports up there.`,
      );
    }
    const missing = neededCollections(collections, viewer.defaultNode).filter(
      (c) => c.node === node && c.state === "missing",
    );
    for (const { kind } of missing) {
      const { createCollection } = await this.client.graphql<{
        createCollection: { id: string };
      }>(
        `mutation Reports_createCollection($node: String!, $name: String!, $days: Int) {
          createCollection(node: $node, name: $name, retentionDays: $days) { id }
        }`,
        {
          node,
          name: kind,
          days: kind === "measurement" ? this.retentionDays : null,
        },
      );
      await this.claim(node, kind, createCollection.id);
    }
    return this.done(`Reports is set up in ${node}.`);
  }

  /** An administrator hands an existing Collection to Reports, by its ID. */
  async adoptCollection(form: FormData): Promise<Response> {
    const { viewer, collections } = this.state;
    const node = requiredText(form, "node", "Node");
    const kind = choice(form, "kind", "Kind", COLLECTION_KINDS, "kgi");
    const id = requiredText(form, "collection_id", "Collection");
    requireReadableNode(viewer, node);
    if (!administers(viewer, node)) {
      throw forbidden(
        `Only administrators of ${node} may give Reports a Collection there.`,
      );
    }
    const found = neededCollections(collections, viewer.defaultNode).find(
      (c) => c.node === node && c.kind === kind && c.state === "foreign",
    );
    if (found?.id !== id) {
      throw conflict("That Collection is no longer waiting to be adopted.");
    }
    await this.claim(node, kind, id);
    return this.done(`Reports now uses the ${kind} Collection of ${node}.`);
  }

  private claim(
    node: string,
    kind: CollectionKind,
    id: string,
  ): Promise<string> {
    return insertRecord(
      this.client,
      { node, id },
      {
        recordKind: MARKER_RECORD_KIND,
        collectionKind: kind,
        collectionId: id,
      },
    );
  }

  async applyRetention(): Promise<Response> {
    const { viewer } = this.state;
    const nodes = viewer.readableNodes.filter((n) => administers(viewer, n));
    if (nodes.length === 0) {
      throw forbidden(
        "Only Tenant Administrators or Node Administrators may update measurement retention.",
      );
    }
    const updated = await this.syncRetention(nodes);
    let expired = 0;
    for (const node of nodes) expired += await this.expireMeasurements(node);
    return this.done(
      `${
        updated.length > 0
          ? `Updated measurement retention to ${this.retentionDays} days on: ${updated.join(", ")}.`
          : `Measurement retention is already ${this.retentionDays} days on every Node you administer.`
      }${expired > 0 ? ` ${expired} older measurements expired.` : ""}`,
    );
  }

  // --- The previous Report (F13) ---

  /** Remembers this opening, so the next Report can say what changed since. */
  async recordOpening(): Promise<void> {
    const { state, client } = this;
    const collection = managedCollection(
      state.collections,
      state.viewer.defaultNode,
      "follow",
    );
    if (!collection) return;
    const openedAt = this.now.toISOString();
    try {
      if (state.opened) {
        await updateRecord(client, collection, state.opened, {
          openedAt,
          previousOpenedAt: state.opened.openedAt,
        });
      } else {
        await insertRecord(client, collection, {
          recordKind: OPENED_RECORD_KIND,
          subject: state.viewer.subject,
          openedAt,
          previousOpenedAt: null,
        });
      }
    } catch (err) {
      // A second tab was faster, or this person may only read the default Node.
      // The Report itself is unaffected.
      if (
        !(err instanceof AppApiError) ||
        (err.status !== 409 && err.status !== 403)
      ) {
        throw err;
      }
    }
  }

  // --- KGIs ---

  async createKgi(form: FormData): Promise<Response> {
    const { viewer } = this.state;
    const scope = choice(form, "scope", "Scope", ["node", "tenant"], "node");
    if (scope === "tenant") {
      if (!viewer.isTenantAdmin) {
        throw forbidden("Only Tenant Administrators may set Tenant KGIs.");
      }
      if (viewer.defaultNode === null) {
        throw forbidden(
          "Tenant KGIs live in the Tenant's default Node, which is outside this view.",
        );
      }
    }
    const node =
      scope === "tenant"
        ? (viewer.defaultNode as string)
        : requiredText(form, "node", "Node");
    requireReadableNode(viewer, node);
    if (!administers(viewer, node)) {
      throw forbidden(`Only administrators of ${node} may set its Node KGIs.`);
    }
    requireCollection(this.state, node, "kgi");
    const data: KgiData = {
      scope,
      name: requiredText(form, "name", "KGI name"),
      ...meaning(form),
      target: requiredNumber(form, "target", "Target"),
      deadline: deadline(form),
      timeZone: timeZone(form, effectiveTimeZone(viewer)),
      ...(await measurementChoice(this.client, form, "kgi", node, null)),
      successorId: successor(form, this.state),
      ownerId: viewer.subject,
      paceThreshold: paceThreshold(
        form,
        this.settings.default_follow_rules.default_pace_threshold_ratio,
      ),
      status: "active",
    };
    await this.admit(
      "kgi",
      node,
      data,
      scope === "tenant" ? "tenant_kgi" : "node_kgi",
      scope === "tenant" ? "tenant" : node,
    );
    await this.syncRetention([node]);
    return this.done(`Created KGI "${data.name}".`);
  }

  /** The KGI as the Report shows it, for a viewer who may decide about it. */
  private decidableKgi(
    id: string,
    action: string,
  ): { shown: EvaluatedKgi; record: RecordEntry<KgiData> } {
    const { report, kgis, viewer } = this.state;
    const shown = report.kgis.find((k) => k.id === id);
    const record = kgis.find((k) => k.id === id);
    if (!shown || !record) throw notFound("KGI not found.");
    if (!canAdministerKgi(shown, viewer)) {
      throw forbidden(`Not authorized to ${action} this KGI.`);
    }
    if (shown.lifecycle === "ended") {
      throw invalid("Ended KGIs cannot be edited or reopened.");
    }
    return { shown, record };
  }

  async editKgi(id: string, form: FormData): Promise<Response> {
    const { record } = this.decidableKgi(id, "edit");
    requireShownVersion(form, record);
    const measured = await measurementChoice(
      this.client,
      form,
      "kgi",
      record.node,
      record.data,
    );
    const patch = changedOnly(
      {
        ...(text(form, "target")
          ? { target: requiredNumber(form, "target", "Target") }
          : {}),
        ...(text(form, "pace_threshold")
          ? { paceThreshold: paceThreshold(form, 0) }
          : {}),
        ...(form.has("successor_id")
          ? { successorId: this.keptSuccessor(form, record) }
          : {}),
        ...measured,
        ...carryOver(form, measured, record.data, true),
      },
      record.data as unknown as Record<string, unknown>,
    );
    if (Object.keys(patch).length > 0) {
      await updateRecord(
        this.client,
        requireCollection(this.state, record.node, "kgi"),
        record,
        patch,
      );
    }
    return this.done(`Updated KGI "${record.data.name}".`);
  }

  /** An unchanged successor may have left; only a new one must be a member. */
  private keptSuccessor(
    form: FormData,
    record: RecordEntry<KgiData>,
  ): string | null {
    const id = text(form, "successor_id");
    return id && id === record.data.successorId
      ? id
      : successor(form, this.state);
  }

  async endKgi(id: string, form: FormData): Promise<Response> {
    const { record } = this.decidableKgi(id, "end");
    requireShownVersion(form, record);
    await updateRecord(
      this.client,
      requireCollection(this.state, record.node, "kgi"),
      record,
      {
        status: "ended",
        endedAt: this.now.toISOString(),
        endedBy: this.state.viewer.subject,
      },
    );
    return this.done(
      `Ended KGI "${record.data.name}". Linked KPIs now show "KGI ended".`,
    );
  }

  async takeOverKgi(id: string, form: FormData): Promise<Response> {
    const { shown, record } = this.decidableKgi(id, "take over");
    if (shown.lifecycle !== "awaiting_takeover") {
      throw invalid("This KGI is not waiting for anyone to take it over.");
    }
    requireShownVersion(form, record);
    await updateRecord(
      this.client,
      requireCollection(this.state, record.node, "kgi"),
      record,
      { ownerId: this.state.viewer.subject },
    );
    return this.done(`Took over KGI "${record.data.name}".`);
  }

  async certifyKgi(id: string, form: FormData): Promise<Response> {
    const { record } = this.decidableKgi(id, "certify");
    requireShownVersion(form, record);
    await insertRecord(
      this.client,
      requireCollection(this.state, record.node, "certification"),
      {
        targetKind: "kgi",
        kgiId: record.id,
        certifiedVersion: record.version,
        certifiedAt: this.now.toISOString(),
      },
    );
    return this.done(
      `Certified KGI "${record.data.name}" measurement at v${record.version}.`,
    );
  }

  // --- KPIs ---

  private requireServableKgi(id: string, node: string): void {
    if (!servableKgis(this.state.report.kgis, node).some((k) => k.id === id)) {
      throw invalid(
        `A KPI in ${node} serves an active KGI of that Node, or a Tenant KGI.`,
      );
    }
  }

  async createKpi(form: FormData): Promise<Response> {
    const dutyId = requiredText(form, "duty_id", "Duty");
    const kgiId = requiredText(form, "kgi_id", "Served KGI");
    const duty = this.state.duties.find((d) => d.id === dutyId);
    if (!duty) throw invalid("That Duty is outside your view.");
    this.requireServableKgi(kgiId, duty.node);
    requireCollection(this.state, duty.node, "kpi");
    const data: KpiData = {
      name: requiredText(form, "name", "KPI name"),
      ...meaning(form),
      target: requiredNumber(form, "target", "Target"),
      timeZone: timeZone(form, effectiveTimeZone(this.state.viewer)),
      ...(await measurementChoice(this.client, form, "kpi", duty.node, null)),
      kgiId,
      dutyId,
      status: "active",
    };
    await this.admit("kpi", duty.node, data, "duty_kpi", dutyId);
    return this.done(
      `Created KPI "${data.name}" (uncertified until reviewed).`,
    );
  }

  private shownKpi(id: string): RecordEntry<KpiData> {
    const { report, kpis } = this.state;
    const shown = [...report.certifiedKpis, ...report.uncertifiedKpis].some(
      (k) => k.id === id,
    );
    const record = kpis.find((k) => k.id === id);
    if (!shown || !record) throw notFound("KPI not found.");
    return record;
  }

  async editKpi(id: string, form: FormData): Promise<Response> {
    const record = this.shownKpi(id);
    requireShownVersion(form, record);
    const kgiId = text(form, "kgi_id") || record.data.kgiId;
    if (kgiId !== record.data.kgiId) {
      this.requireServableKgi(kgiId, record.node);
    }
    const measured = await measurementChoice(
      this.client,
      form,
      "kpi",
      record.node,
      record.data,
    );
    const patch = changedOnly(
      {
        ...(text(form, "target")
          ? { target: requiredNumber(form, "target", "Target") }
          : {}),
        ...meaning(form, record.data),
        kgiId,
        ...measured,
        ...carryOver(
          form,
          measured,
          record.data,
          administers(this.state.viewer, record.node),
        ),
      },
      record.data as unknown as Record<string, unknown>,
    );
    if (Object.keys(patch).length > 0) {
      await updateRecord(
        this.client,
        requireCollection(this.state, record.node, "kpi"),
        record,
        patch,
      );
    }
    return this.done(`Updated KPI "${record.data.name}".`);
  }

  async certifyKpi(id: string, form: FormData): Promise<Response> {
    const record = this.shownKpi(id);
    if (!administers(this.state.viewer, record.node)) {
      throw forbidden(
        "Only Tenant Administrators or the Duty's Node Administrators may certify KPIs.",
      );
    }
    requireShownVersion(form, record);
    await insertRecord(
      this.client,
      requireCollection(this.state, record.node, "certification"),
      {
        targetKind: "kpi",
        kpiId: record.id,
        certifiedVersion: record.version,
        certifiedAt: this.now.toISOString(),
      },
    );
    return this.done(
      `Certified KPI "${record.data.name}" at v${record.version}.`,
    );
  }

  // --- Measurements ---

  async recordMeasurement(form: FormData): Promise<Response> {
    const ref = text(form, "indicator_ref");
    const { report } = this.state;
    const indicator = [
      ...report.kgis.filter((k) => k.lifecycle !== "ended"),
      ...report.certifiedKpis,
      ...report.uncertifiedKpis,
    ].find((i) => `${i.node}|${i.id}` === ref);
    if (!indicator) {
      throw invalid("Select an indicator in your view that has not ended.");
    }
    const value = requiredNumber(form, "value", "Value");
    await insertRecord(
      this.client,
      requireCollection(this.state, indicator.node, "measurement"),
      {
        indicatorId: indicator.id,
        value,
        unit: indicator.unit,
        status: "ok",
        measuredAt: this.now.toISOString(),
        sourceKind: "manual",
      },
    );
    await this.syncRetention([indicator.node]);
    return this.done(
      `Recorded manual measurement (${value} ${indicator.unit}) for "${indicator.name}".`,
    );
  }

  // --- Follows (F10) ---

  ownFollows(): OwnFollow[] {
    const { follows, viewer } = this.state;
    return follows.flatMap((record) => {
      const data = ownFollow(record, viewer.subject);
      return data?.status === "active" ? [{ record, data }] : [];
    });
  }

  private requireOwnFollow(id: string): OwnFollow {
    const found = this.ownFollows().find((f) => f.record.id === id);
    if (!found) throw notFound("Follow not found.");
    return found;
  }

  /** Why this person cannot follow Reports, or null. */
  private followProblem(): string | null {
    const { viewer, collections } = this.state;
    if (viewer.defaultNode === null) {
      return "Report Duties live in the Tenant's default Node, which is outside this view.";
    }
    if (!managedCollection(collections, viewer.defaultNode, "follow")) {
      return `Reports is not set up in ${viewer.defaultNode} yet. An administrator of that Node can set it up.`;
    }
    return this.placement.placementId
      ? null
      : "This Placement has no page a notice could open.";
  }

  followDrawer(id: string | null): Response {
    const problem = this.followProblem();
    return htmlResponse(
      renderFollowDrawer(
        this.state,
        this.settings,
        problem ? [] : this.ownFollows(),
        problem || id === null ? null : this.requireOwnFollow(id),
        problem,
      ),
    );
  }

  private followFrom(form: FormData): FollowData {
    const { viewer, report, duties } = this.state;
    const mode = choice(
      form,
      "mode",
      "Scope",
      ["all_followed", "selected"],
      "all_followed",
    );
    const picked = (name: string, readable: readonly string[]) => {
      const ids = mode === "selected" ? texts(form, name) : [];
      if (ids.some((id) => !readable.includes(id))) {
        throw invalid("The selection names something outside your view.");
      }
      return ids;
    };
    const nodeIds = picked("node_ids", viewer.readableNodes);
    const dutyIds = picked(
      "duty_ids",
      duties.filter((d) => !d.reportFollowId).map((d) => d.id),
    );
    const kgiIds = picked(
      "kgi_ids",
      report.kgis.map((k) => k.id),
    );
    if (
      mode === "selected" &&
      nodeIds.length + dutyIds.length + kgiIds.length === 0
    ) {
      throw invalid("Select at least one Node, Duty or KGI to follow.");
    }
    let batchMinutes: number | null = null;
    if (text(form, "every_time") !== "true") {
      batchMinutes = text(form, "batch_minutes")
        ? requiredNumber(form, "batch_minutes", "Batch interval")
        : this.settings.default_follow_rules.default_batch_minutes;
      if (
        !Number.isInteger(batchMinutes) ||
        batchMinutes < MIN_BATCH_MINUTES ||
        batchMinutes > MAX_BATCH_MINUTES
      ) {
        throw invalid(
          `Batch interval must be ${MIN_BATCH_MINUTES} to ${MAX_BATCH_MINUTES} whole minutes.`,
        );
      }
    }
    const name = requiredText(form, "name", "Name");
    if ([...name].length > MAX_NAME_CHARS) {
      throw invalid(`Name must be at most ${MAX_NAME_CHARS} characters.`);
    }
    const { tenant_kgis, administered_node_kgis, requested_duties } =
      this.settings.default_follow_rules;
    // A Tenant-wide Placement has no Node; the dashboard shows it on any.
    const pageNode = this.placement.node ?? (viewer.defaultNode as string);
    return {
      recordKind: FOLLOW_RECORD_KIND,
      subject: viewer.subject,
      name,
      mode,
      kgiIds,
      nodeIds,
      dutyIds,
      rules: { tenant_kgis, administered_node_kgis, requested_duties },
      batchMinutes,
      timeZone: effectiveTimeZone(viewer),
      link: `/nodes/${encodeURIComponent(pageNode)}/apps/${encodeURIComponent(this.placement.placementId as string)}`,
      status: "active",
    };
  }

  private followCollection(): CollectionStatus & { id: string } {
    const problem = this.followProblem();
    if (problem) throw invalid(problem);
    return requireCollection(
      this.state,
      this.state.viewer.defaultNode as string,
      "follow",
    );
  }

  async createFollow(form: FormData): Promise<Response> {
    const collection = this.followCollection();
    const data = this.followFrom(form);
    // What is there now is not news, so the first firing compares with it.
    const router = await initialRouterState(data, this.state, this.now);
    const id = await insertRecord(this.client, collection, { ...data, router });
    await this.reload();
    const created = this.requireOwnFollow(id);
    return this.page(
      renderAlertBanner(
        `Added the follow "${data.name}". Confirm its Report Duty to be told of changes.`,
        "success",
      ) + renderFollowDutyButton(created, this.state),
    );
  }

  async editFollow(id: string, form: FormData): Promise<Response> {
    const collection = this.followCollection();
    const { record, data: before } = this.requireOwnFollow(id);
    requireShownVersion(form, record);
    const data = this.followFrom(form);
    const router = await initialRouterState(data, this.state, this.now);
    await updateRecord(this.client, collection, record, { ...data, router });
    await this.reload();
    // The Duty holds its triggers and interval itself (F10).
    const duty = this.state.duties.find((d) => d.reportFollowId === id);
    const stale =
      duty && (before.batchMinutes === null) !== (data.batchMinutes === null);
    return this.page(
      renderAlertBanner(`Saved the follow "${data.name}".`, "success") +
        (duty
          ? renderAlertBanner(
              `The Report Duty "${duty.name}" keeps the Duties it listens to${stale ? " and how it gathers them" : ""}. If you changed those, edit the Duty too.`,
              "warning",
            )
          : ""),
    );
  }

  async endFollow(id: string, form: FormData): Promise<Response> {
    const collection = this.followCollection();
    const { record, data } = this.requireOwnFollow(id);
    requireShownVersion(form, record);
    await updateRecord(this.client, collection, record, { status: "ended" });
    return this.done(
      `Ended the follow "${data.name}". Its Report Duty tells you nothing more.`,
    );
  }

  // --- Routes ---

  drawer(kind: string, id: string | null): Response {
    const { state, settings } = this;
    if (kind === "follow") return this.followDrawer(id);
    if (kind === "kgi") {
      return htmlResponse(
        id === null
          ? renderKgiCreateDrawer(state, settings)
          : renderKgiEditDrawer(
              this.decidableKgi(id, "edit").record,
              settings.default_follow_rules.default_pace_threshold_ratio,
            ),
      );
    }
    if (kind === "kpi") {
      return htmlResponse(
        id === null
          ? renderKpiCreateDrawer(state, settings)
          : renderKpiEditDrawer(state, this.shownKpi(id)),
      );
    }
    if (kind === "measurement" && id === null) {
      return htmlResponse(renderMeasurementDrawer(state));
    }
    throw notFound("Not found.");
  }

  /** A refused write leaves the Report on the screen, with the reason above. */
  async post(parts: string[], form: FormData): Promise<Response> {
    try {
      return await this.write(parts, form);
    } catch (err) {
      if (!(err instanceof AppApiError)) throw err;
      return this.page(renderAlertBanner(err.message), err.status);
    }
  }

  private async write(parts: string[], form: FormData): Promise<Response> {
    const [area, id, action] = parts;
    switch (parts.length === 3 ? `${area}/:id/${action}` : parts.join("/")) {
      case "open":
        await this.recordOpening();
        return this.page();
      case "collections/setup":
        return this.setUpCollections(form);
      case "collections/adopt":
        return this.adoptCollection(form);
      case "retention/sync":
        return this.applyRetention();
      case "kgis":
        return this.createKgi(form);
      case "kgis/:id/edit":
        return this.editKgi(id, form);
      case "kgis/:id/end":
        return this.endKgi(id, form);
      case "kgis/:id/takeover":
        return this.takeOverKgi(id, form);
      case "kgis/:id/certify":
        return this.certifyKgi(id, form);
      case "kpis":
        return this.createKpi(form);
      case "kpis/:id/edit":
        return this.editKpi(id, form);
      case "kpis/:id/certify":
        return this.certifyKpi(id, form);
      case "measurements":
        return this.recordMeasurement(form);
      case "follows":
        return this.createFollow(form);
      case "follows/:id/edit":
        return this.editFollow(id, form);
      case "follows/:id/end":
        return this.endFollow(id, form);
      default:
        throw notFound("Not found.");
    }
  }
}

/** What an indicator means; `current` keeps what the form leaves out. */
function meaning(
  form: FormData,
  current?: Pick<KpiData, "unit" | "direction" | "period" | "aggregation">,
) {
  return {
    unit: current
      ? text(form, "unit") || current.unit
      : requiredText(form, "unit", "Unit"),
    direction: choice(
      form,
      "direction",
      "Direction",
      DIRECTIONS,
      current?.direction ?? "higher_is_better",
    ),
    period: choice(
      form,
      "period",
      "Period",
      PERIODS,
      current?.period ?? "month",
    ),
    aggregation: choice(
      form,
      "aggregation",
      "Aggregation",
      AGGREGATIONS,
      current?.aggregation ?? "sum",
    ),
  };
}

export function createHandler(
  options?: HandlerOptions,
): (request: Request) => Promise<Response> {
  const apiUrl = options?.apiUrl ?? resolveDefaultApiUrl();

  return async function fetch(request: Request): Promise<Response> {
    const token = request.headers.get(VIEWER_TOKEN_HEADER)?.trim() || "";
    if (!token) {
      return htmlResponse(
        renderAlertBanner("Missing viewer session token."),
        401,
      );
    }
    try {
      const { pathname } = new URL(request.url);
      const parts = pathname
        .split("/")
        .filter((part) => part !== "")
        .map(decodeURIComponent);
      const method = request.method.toUpperCase();
      if (method !== "GET" && method !== "POST") {
        throw new AppApiError("Method not allowed.", "INVALID", 405);
      }
      const form = method === "POST" ? await readForm(request) : null;
      const page = await ReportsRequest.open(
        createAppApiClient({
          apiUrl,
          token,
          fetch: options?.fetch ?? globalThis.fetch,
        }),
        options?.now ?? (() => new Date()),
        method === "POST" && pathname === "/open",
      );
      if (form) return await page.post(parts, form);
      if (pathname === "/" || pathname === "/view") return page.page();
      if (parts[0] === "forms" && (parts.length === 2 || parts.length === 3)) {
        return page.drawer(parts[1], parts[2] ?? null);
      }
      if (pathname === "/duty-template/reports.follow") {
        return page.followDrawer(null);
      }
      throw notFound("Not found.");
    } catch (err) {
      if (err instanceof AppApiError) {
        return htmlResponse(renderAlertBanner(err.message), err.status);
      }
      const message = err instanceof Error ? err.message : String(err);
      return htmlResponse(
        renderAlertBanner(message.replaceAll(token, "[redacted]")),
        500,
      );
    }
  };
}

export default {
  fetch: createHandler(),
};
