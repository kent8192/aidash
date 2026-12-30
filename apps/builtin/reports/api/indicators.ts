/** The Records of KGIs, KPIs, their measurements and Certifications. */

import {
  type CertificationData,
  countsFor,
  finalKgi,
  type IgnoredRecord,
  isInternal,
  isMeasurement,
  type KgiData,
  type KpiData,
  type MeasurementData,
  measurementsInPeriods,
  neverMeasured,
  type PersonInfo,
  type RecordEntry,
  recordProblem,
  type ViewerContext,
} from "../domain/logic.ts";
import { type AppApi, BATCH_SIZE } from "./client.ts";
import { type CollectionStatus, managedCollection } from "./collections.ts";
import {
  isDeleted,
  joinHistories,
  type RawRecord,
  type RecordQuery,
  readRecordSets,
  withHistoriesMany,
} from "./records.ts";

interface IndicatorRecords {
  kgis: RecordEntry<KgiData>[];
  kpis: RecordEntry<KpiData>[];
  measurements: RecordEntry<MeasurementData>[];
  goneMeasurements: RecordEntry<MeasurementData>[];
  certifications: RecordEntry<CertificationData>[];
  ignoredRecords: IgnoredRecord[];
}

export async function readIndicatorRecords(
  client: AppApi,
  collections: readonly CollectionStatus[],
  scope: {
    now: Date;
    previous: Date | null;
    viewer: ViewerContext;
    people: readonly PersonInfo[];
  },
): Promise<IndicatorRecords> {
  const result: IndicatorRecords = {
    kgis: [],
    kpis: [],
    measurements: [],
    goneMeasurements: [],
    certifications: [],
    ignoredRecords: [],
  };
  const peopleById = new Map(scope.people.map((p) => [p.id, p]));
  const { previous } = scope;

  /** Keeps what is a Record of `kind`, and says what was left out. */
  function valid<T extends { id: string; data: Record<string, unknown> }>(
    kind: "kgi" | "kpi" | "measurement" | "certification",
    node: string,
    records: readonly T[],
  ): T[] {
    return records.filter((record) => {
      if (isInternal(record.data)) return false;
      const reason = recordProblem(kind, record.data);
      if (reason) {
        result.ignoredRecords.push({ kind, id: record.id, node, reason });
      }
      return reason === null;
    });
  }

  type ManagedKind = "kgi" | "kpi" | "certification" | "measurement";
  const targets: Array<{
    node: string;
    kind: ManagedKind;
    collectionId: string;
    query: RecordQuery;
  }> = [];
  for (const node of scope.viewer.readableNodes) {
    for (const kind of [
      "kgi",
      "kpi",
      "certification",
      "measurement",
    ] as const) {
      const collection = managedCollection(collections, node, kind);
      if (!collection) continue;
      targets.push({
        node,
        kind,
        collectionId: collection.id,
        query: {
          node,
          collectionId: collection.id,
          includeDeleted: kind === "measurement" && previous !== null,
        },
      });
    }
  }
  const rawSets = await readRecordSets(
    client,
    targets.map((target) => target.query),
  );
  const nonMeasurementTargets = targets
    .map((target, index) => ({ target, raw: rawSets[index] }))
    .filter(({ target }) => target.kind !== "measurement");
  const hydratedSets = await withHistoriesMany(
    client,
    nonMeasurementTargets.map(({ target, raw }) => ({
      node: target.node,
      collectionId: target.collectionId,
      records: raw,
    })),
  );
  const byNode = new Map<
    string,
    {
      kgis: RecordEntry<KgiData>[];
      kpis: RecordEntry<KpiData>[];
      certifications: RecordEntry<CertificationData>[];
      measurement?: { collectionId: string; raw: RawRecord[] };
    }
  >();
  const bucketFor = (node: string) => {
    let bucket = byNode.get(node);
    if (!bucket) {
      bucket = { kgis: [], kpis: [], certifications: [] };
      byNode.set(node, bucket);
    }
    return bucket;
  };
  nonMeasurementTargets.forEach(({ target }, i) => {
    const bucket = bucketFor(target.node);
    if (target.kind === "kgi") {
      bucket.kgis = valid(
        "kgi",
        target.node,
        hydratedSets[i],
      ) as unknown as RecordEntry<KgiData>[];
    } else if (target.kind === "kpi") {
      bucket.kpis = valid(
        "kpi",
        target.node,
        hydratedSets[i],
      ) as unknown as RecordEntry<KpiData>[];
    } else if (target.kind === "certification") {
      bucket.certifications = valid(
        "certification",
        target.node,
        hydratedSets[i],
      ) as unknown as RecordEntry<CertificationData>[];
    }
  });
  targets.forEach((target, i) => {
    if (target.kind === "measurement") {
      bucketFor(target.node).measurement = {
        collectionId: target.collectionId,
        raw: rawSets[i],
      };
    }
  });

  await Promise.all(
    scope.viewer.readableNodes.map(async (node) => {
      const bucket = byNode.get(node);
      if (!bucket) return;
      result.kgis.push(...bucket.kgis);
      result.kpis.push(...bucket.kpis);
      result.certifications.push(...bucket.certifications);
      if (!bucket.measurement) return;

      const indicators = [
        ...bucket.kgis.map((k) =>
          finalKgi(k, scope.viewer.defaultNode, peopleById),
        ),
        ...bucket.kpis,
      ];
      const { usable, gone } = await readMeasurements(
        client,
        node,
        bucket.measurement.collectionId,
        bucket.measurement.raw.filter(({ data }) => !neverMeasured(data)),
        (records) => valid("measurement", node, records),
        indicators,
        scope,
        peopleById,
      );
      result.measurements.push(...usable);
      result.goneMeasurements.push(...gone);
    }),
  );
  return result;
}

/** Whether a Record that was there at `moment` has changed since. */
function changedSince(record: RawRecord, moment: Date): boolean {
  return (
    Date.parse(record.createdAt) <= moment.getTime() &&
    Date.parse(record.updatedAt) > moment.getTime()
  );
}

/**
 * Measurements with their histories, for the Records a Report can use: those in
 * the periods it shows, those changed since the previous Report, whose dates of
 * then only their histories tell, and before them as many as it takes to find each
 * indicator's last good value. Thirteen months of values stay unread.
 */
async function readMeasurements(
  client: AppApi,
  node: string,
  collectionId: string,
  records: readonly RawRecord[],
  valid: <T extends { id: string; data: Record<string, unknown> }>(
    records: readonly T[],
  ) => T[],
  indicators: readonly (RecordEntry<KgiData> | RecordEntry<KpiData>)[],
  scope: { now: Date; previous: Date | null; viewer: ViewerContext },
  peopleById: ReadonlyMap<string, PersonInfo>,
): Promise<{
  usable: RecordEntry<MeasurementData>[];
  /** Deleted, or no usable measurements any more. */
  gone: RecordEntry<MeasurementData>[];
}> {
  // A Record may change between the two reads. Its history alone then says
  // whether it counts now, and what it was before.
  const loaded = new Map<string, RecordEntry<Record<string, unknown>>>();
  const tried = new Set<string>();
  const load = async (ids: ReadonlySet<string>) => {
    const missing = records.filter((r) => ids.has(r.id) && !tried.has(r.id));
    for (const record of missing) tried.add(record.id);
    for (const entry of await joinHistories(
      client,
      node,
      collectionId,
      missing,
    )) {
      loaded.set(entry.id, entry);
    }
  };
  const isUsable = (entry: RecordEntry<Record<string, unknown>>) =>
    !isDeleted(entry) && isMeasurement(entry.data);
  const unverified = records
    .filter((record) => record.deletedAt === null && isMeasurement(record.data))
    .map(
      (record) =>
        ({
          ...record,
          node,
          versions: [],
        }) as unknown as RecordEntry<MeasurementData>,
    );
  const moments = scope.previous ? [scope.now, scope.previous] : [scope.now];
  await load(
    new Set(
      indicators.flatMap((indicator) =>
        measurementsInPeriods(
          indicator,
          unverified,
          scope.viewer.tenantDefaultTimeZone,
          moments,
        ).map((m) => m.id),
      ),
    ),
  );

  const { previous } = scope;
  if (previous) {
    const changed = records.filter((record) => changedSince(record, previous));
    await load(new Set(changed.map((record) => record.id)));
  }

  const byIndicator = new Map<string, RecordEntry<MeasurementData>[]>();
  for (const record of unverified) {
    const list = byIndicator.get(record.data.indicatorId) ?? [];
    list.push(record);
    byIndicator.set(record.data.indicatorId, list);
  }
  for (const indicator of indicators) {
    const newestFirst = (byIndicator.get(indicator.id) ?? []).sort(
      (a, b) => Date.parse(b.data.measuredAt) - Date.parse(a.data.measuredAt),
    );
    const kind = "scope" in indicator.data ? "kgi" : "kpi";
    const isGood = (id: string) => {
      const found = loaded.get(id);
      if (!found || !isUsable(found)) return false;
      const entry = found as unknown as RecordEntry<MeasurementData>;
      if (entry.data.status === "failed") return false;
      return kind === "kpi" || countsFor(indicator, kind, entry, peopleById);
    };
    for (let start = 0; start < newestFirst.length; start += BATCH_SIZE) {
      const step = newestFirst.slice(start, start + BATCH_SIZE);
      await load(new Set(step.map((m) => m.id)));
      if (step.some((m) => isGood(m.id))) break;
    }
  }
  const entries = [...loaded.values()];
  // What was read only once is reported as it was then.
  const unread = records.filter(
    (record) => record.deletedAt === null && !tried.has(record.id),
  );
  valid(unread);
  const usable = valid(entries.filter((entry) => !isDeleted(entry)));
  return {
    usable: usable as unknown as RecordEntry<MeasurementData>[],
    gone: entries.filter(
      (entry) => !isUsable(entry),
    ) as unknown as RecordEntry<MeasurementData>[],
  };
}
