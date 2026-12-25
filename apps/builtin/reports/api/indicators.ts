/** The Records of KGIs, KPIs, their measurements and Certifications. */

import {
  type CertificationData,
  countsFor,
  finalKgi,
  type IgnoredRecord,
  type KgiData,
  type KpiData,
  type MeasurementData,
  measurementsInPeriods,
  type PersonInfo,
  type RecordEntry,
  recordProblem,
  type ViewerContext,
} from "../domain/logic.ts";
import { type AppApi, BATCH_SIZE } from "./client.ts";
import {
  type CollectionStatus,
  managedCollection,
  MARKER_RECORD_KIND,
  MEASURING_RECORD_KIND,
} from "./collections.ts";
import { type RawRecord, readRecords, withHistories } from "./records.ts";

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
      if (
        record.data.recordKind === MARKER_RECORD_KIND ||
        record.data.recordKind === MEASURING_RECORD_KIND
      ) {
        return false;
      }
      const reason = recordProblem(kind, record.data);
      if (reason) {
        result.ignoredRecords.push({ kind, id: record.id, node, reason });
      }
      return reason === null;
    });
  }

  await Promise.all(
    scope.viewer.readableNodes.map(async (node) => {
      async function load<T>(
        kind: "kgi" | "kpi" | "certification",
      ): Promise<RecordEntry<T>[]> {
        const collection = managedCollection(collections, node, kind);
        if (!collection) return [];
        const records = await withHistories(
          client,
          node,
          collection.id,
          await readRecords(client, node, collection.id),
        );
        return valid(kind, node, records) as unknown as RecordEntry<T>[];
      }
      const measured = managedCollection(collections, node, "measurement");
      const [kgis, kpis, certifications, rawMeasurements] = await Promise.all([
        load<KgiData>("kgi"),
        load<KpiData>("kpi"),
        load<CertificationData>("certification"),
        measured
          ? readRecords(client, node, measured.id, null, previous !== null)
          : [],
      ]);
      result.kgis.push(...kgis);
      result.kpis.push(...kpis);
      result.certifications.push(...certifications);
      if (!measured) return;

      const indicators = [
        ...kgis.map((k) => finalKgi(k, scope.viewer.defaultNode, peopleById)),
        ...kpis,
      ];
      result.measurements.push(
        ...(await readMeasurements(
          client,
          node,
          measured.id,
          valid(
            "measurement",
            node,
            rawMeasurements.filter((record) => record.deletedAt === null),
          ),
          indicators,
          scope,
          peopleById,
        )),
      );
      if (previous === null) return;
      // Those deleted or made unusable since still counted in that Report.
      const gone = rawMeasurements.filter(
        (record) =>
          changedSince(record, previous) &&
          record.data.recordKind !== MARKER_RECORD_KIND &&
          record.data.recordKind !== MEASURING_RECORD_KIND &&
          (record.deletedAt !== null ||
            recordProblem("measurement", record.data) !== null),
      );
      const histories = await Promise.all(
        [true, false].map((deleted) =>
          withHistories(
            client,
            node,
            measured.id,
            gone.filter((record) => (record.deletedAt !== null) === deleted),
            deleted,
          ),
        ),
      );
      result.goneMeasurements.push(
        ...(histories.flat() as unknown as RecordEntry<MeasurementData>[]),
      );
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
  indicators: readonly (RecordEntry<KgiData> | RecordEntry<KpiData>)[],
  scope: { now: Date; previous: Date | null; viewer: ViewerContext },
  peopleById: ReadonlyMap<string, PersonInfo>,
): Promise<RecordEntry<MeasurementData>[]> {
  const loaded = new Map<string, RecordEntry<MeasurementData>>();
  const tried = new Set<string>();
  const load = async (ids: ReadonlySet<string>) => {
    const missing = records.filter((r) => ids.has(r.id) && !tried.has(r.id));
    for (const record of missing) tried.add(record.id);
    for (const entry of await withHistories(
      client,
      node,
      collectionId,
      missing,
    )) {
      if (recordProblem("measurement", entry.data)) continue;
      loaded.set(entry.id, entry as unknown as RecordEntry<MeasurementData>);
    }
  };
  const unverified = records.map(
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
      const entry = loaded.get(id);
      if (!entry || entry.data.status === "failed") return false;
      return kind === "kpi" || countsFor(indicator, kind, entry, peopleById);
    };
    for (let start = 0; start < newestFirst.length; start += BATCH_SIZE) {
      const step = newestFirst.slice(start, start + BATCH_SIZE);
      await load(new Set(step.map((m) => m.id)));
      if (step.some((m) => isGood(m.id))) break;
    }
  }
  return [...loaded.values()];
}
