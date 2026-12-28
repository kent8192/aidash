/** Setting up Reports' Collections and applying the retention period (F1). */

import {
  claimCollection,
  createCollection,
  managedCollection,
} from "../api/collections.ts";
import { batchWrite, readRecords } from "../api/records.ts";
import { choice, requiredText } from "../domain/forms.ts";
import {
  COLLECTION_KINDS,
  isMeasurement,
  resolvePeriodBounds,
} from "../domain/logic.ts";
import { conflict, forbidden } from "../domain/refusals.ts";
import { administers, neededCollections } from "../domain/viewer.ts";
import type { Router } from "../lib/router.ts";
import type { AppDeps } from "./deps.ts";
import {
  type ReportsRequest,
  requireReadableNode,
  writing,
} from "./request.ts";

const DELETE_BATCH = 200;

async function setUpCollections(
  page: ReportsRequest,
  form: FormData,
): Promise<Response> {
  const { viewer, collections } = page.state;
  const node = requiredText(form, "node", (m) => m.fNode);
  requireReadableNode(viewer, node);
  if (!administers(viewer, node)) {
    throw forbidden((m) => m.setupForbidden(node));
  }
  const missing = neededCollections(collections, viewer.defaultNode).filter(
    (c) => c.node === node && c.state === "missing",
  );
  for (const { kind } of missing) {
    await createCollection(
      page.client,
      node,
      kind,
      kind === "measurement" ? page.retentionDays : null,
    );
  }
  return page.done(page.m.didSetUp(node));
}

/** An administrator hands an existing Collection to Reports, by its ID. */
async function adoptCollection(
  page: ReportsRequest,
  form: FormData,
): Promise<Response> {
  const { viewer, collections } = page.state;
  const node = requiredText(form, "node", (m) => m.fNode);
  const kind = choice(form, "kind", (m) => m.fKind, COLLECTION_KINDS, "kgi");
  const id = requiredText(form, "collection_id", (m) => m.fCollection);
  requireReadableNode(viewer, node);
  if (!administers(viewer, node)) {
    throw forbidden((m) => m.adoptForbidden(node));
  }
  const found = neededCollections(collections, viewer.defaultNode).find(
    (c) => c.node === node && c.kind === kind && c.state === "foreign",
  );
  if (found?.id !== id) {
    throw conflict((m) => m.adoptGone);
  }
  await claimCollection(page.client, node, kind, id);
  return page.done(page.m.didAdopt(kind, node));
}

/**
 * Soft-deletes Reports measurements past the retention period, from the
 * Collection Reports owns. Anything else in it stays, and an administrator
 * can restore what was deleted until Aidash purges it.
 */
async function expireMeasurements(
  page: ReportsRequest,
  node: string,
): Promise<number> {
  const collection = managedCollection(
    page.state.collections,
    node,
    "measurement",
  );
  if (!collection) return 0;
  // Incremental totals depend on every live measurement Record in their
  // active period (all time for cumulative indicators), so expiring them
  // without a rollup would silently subtract past contributions.
  const keepFromById = new Map<string, number | null>();
  for (const indicator of [
    ...page.state.report.kgis,
    ...page.state.report.proposedKgis,
    ...page.state.report.certifiedKpis,
    ...page.state.report.uncertifiedKpis,
  ]) {
    if (indicator.node !== node || indicator.aggregation === "latest") continue;
    if (indicator.period === "cumulative") {
      keepFromById.set(indicator.id, null);
    } else {
      const bounds = resolvePeriodBounds(
        indicator.period,
        page.now,
        indicator.deadline,
        null,
        indicator.timeZone,
      );
      keepFromById.set(indicator.id, bounds.start?.getTime() ?? null);
    }
  }
  const cutoff = page.now.getTime() - page.retentionDays * 86_400_000;
  const old = (await readRecords(page.client, node, collection.id)).filter(
    (r) => {
      if (!isMeasurement(r.data)) return false;
      const measuredAt = Date.parse(String(r.data.measuredAt));
      if (measuredAt >= cutoff || Date.parse(r.createdAt) >= cutoff) {
        return false;
      }
      const id = String(r.data.indicatorId);
      if (keepFromById.has(id)) {
        const keepFrom = keepFromById.get(id) ?? null;
        if (keepFrom === null || measuredAt >= keepFrom) return false;
      }
      return true;
    },
  );
  for (let at = 0; at < old.length; at += DELETE_BATCH) {
    await batchWrite(
      page.client,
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

async function applyRetention(page: ReportsRequest): Promise<Response> {
  const { viewer } = page.state;
  const nodes = viewer.readableNodes.filter((n) => administers(viewer, n));
  if (nodes.length === 0) {
    throw forbidden((m) => m.retentionForbidden);
  }
  const updated = await page.syncRetention(nodes);
  let expired = 0;
  for (const node of nodes) expired += await expireMeasurements(page, node);
  return page.done(page.m.didRetention(page.retentionDays, updated, expired));
}

export function registerCollectionRoutes(router: Router<AppDeps>): void {
  router
    .post("/collections/setup", writing(setUpCollections))
    .post("/collections/adopt", writing(adoptCollection))
    .post("/retention/sync", writing(applyRetention));
}
