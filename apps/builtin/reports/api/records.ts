/**
 * Records with the versions that say who wrote them. Data is never paired with
 * another version's writer.
 */

import type { RecordVersionRow } from "../domain/history.ts";
import type { RecordEntry } from "../domain/logic.ts";
import { type AppApi, inBatches, isPlainObject, readAll } from "./client.ts";

const VERSION_PAGE = 100;

interface RawVersion {
  version: number;
  changeKind: string;
  data: unknown;
  changedFields: string[];
  provenance: {
    changedBy: string | null;
    changedAt: string;
    runId: string | null;
    appVersionId: string | null;
    scriptToolVersion: string | null;
  } | null;
}

function toVersionRow(raw: RawVersion): RecordVersionRow {
  return {
    version: raw.version,
    changeKind: raw.changeKind.toLowerCase() as RecordVersionRow["changeKind"],
    data: isPlainObject(raw.data) ? raw.data : {},
    changedFields: raw.changedFields ?? [],
    changedBy: raw.provenance?.changedBy ?? null,
    changedAt: raw.provenance?.changedAt ?? "",
    runId: raw.provenance?.runId ?? null,
    appVersionId: raw.provenance?.appVersionId ?? null,
    scriptToolVersion: raw.provenance?.scriptToolVersion ?? null,
  };
}

interface RecordRef {
  node: string;
  collectionId: string;
  id: string;
}

/** The kept history of each Record, newest first, in bounded requests. */
async function readHistories(
  client: AppApi,
  refs: readonly RecordRef[],
): Promise<Map<string, RecordVersionRow[]>> {
  const histories = new Map<string, RecordVersionRow[]>();
  let open = refs.map((ref) => ({ ref, offset: 0 }));
  while (open.length > 0) {
    const pages = await inBatches<(typeof open)[number], RawVersion[]>(
      client,
      "Reports_recordVersions",
      open,
      (i) => ({
        args: `recordVersions(node: $node${i}, collectionId: $collection${i}, recordId: $record${i}, limit: ${VERSION_PAGE}, offset: $offset${i})`,
        body: "version changeKind data changedFields provenance { changedBy changedAt runId appVersionId scriptToolVersion }",
        types: {
          node: "String!",
          collection: "ID",
          record: "ID!",
          offset: "Int",
        },
        variables: ({ ref, offset }) => ({
          node: ref.node,
          collection: ref.collectionId,
          record: ref.id,
          offset,
        }),
      }),
    );
    const next: typeof open = [];
    pages.forEach((page, i) => {
      const { ref, offset } = open[i];
      const rows = histories.get(ref.id) ?? [];
      // A write between two pages shifts them by one; keep each version once.
      const known = new Set(rows.map((row) => row.version));
      rows.push(
        ...page.filter((row) => !known.has(row.version)).map(toVersionRow),
      );
      histories.set(ref.id, rows);
      if (page.length === VERSION_PAGE) {
        next.push({ ref, offset: offset + VERSION_PAGE });
      }
    });
    open = next;
  }
  return histories;
}

export interface RawRecord {
  id: string;
  version: number;
  data: Record<string, unknown>;
  createdAt: string;
  updatedAt: string;
  deletedAt: string | null;
}

export function readRecords(
  client: AppApi,
  node: string,
  collectionId: string,
  filter: Record<string, unknown> | null = null,
  includeDeleted = false,
): Promise<RawRecord[]> {
  return readAll<RawRecord>(
    "Records",
    (record) => record.id,
    async (limit, offset) => {
      const { records } = await client.graphql<{
        records: { records: RawRecord[]; total: number };
      }>(
        `query Reports_records($node: String!, $collection: ID, $filter: JSON, $deleted: Boolean!, $limit: Int, $offset: Int) {
          records(node: $node, collectionId: $collection, filter: $filter, includeDeleted: $deleted, limit: $limit, offset: $offset) {
            records { id version data createdAt updatedAt deletedAt }
            total
          }
        }`,
        {
          node,
          collection: collectionId,
          filter,
          deleted: includeDeleted,
          limit,
          offset,
        },
      );
      return { items: records.records, total: records.total };
    },
  );
}

/**
 * Joins Records with their histories. Data and writers both come from the
 * history's newest version, which may be newer than the Record that was read:
 * whether a Record is deleted now is what `isDeleted` says of the result. A
 * Record whose newest version is missing is dropped.
 */
export async function joinHistories(
  client: AppApi,
  node: string,
  collectionId: string,
  records: readonly RawRecord[],
): Promise<RecordEntry<Record<string, unknown>>[]> {
  const histories = await readHistories(
    client,
    records.map((record) => ({ node, collectionId, id: record.id })),
  );
  return records.flatMap((record) => {
    const versions = histories.get(record.id) ?? [];
    const [latest] = versions;
    if (!latest || latest.version < record.version) return [];
    return [
      {
        id: record.id,
        node,
        version: latest.version,
        data: latest.data,
        createdAt: record.createdAt,
        updatedAt: latest.changedAt || record.updatedAt,
        versions,
      },
    ];
  });
}

export function isDeleted(entry: RecordEntry<unknown>): boolean {
  return entry.versions[0]?.changeKind === "deleted";
}

/** {@link joinHistories} for the Records that are not deleted. */
export async function withHistories(
  ...args: Parameters<typeof joinHistories>
): Promise<RecordEntry<Record<string, unknown>>[]> {
  return (await joinHistories(...args)).filter((entry) => !isDeleted(entry));
}

export function textEquals(
  field: string,
  value: string,
): Record<string, unknown> {
  return {
    condition: { field, value_type: "text", op: "exact", value },
  };
}

export async function insertRecord(
  client: AppApi,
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

export async function updateRecord(
  client: AppApi,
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

export async function batchWrite(
  client: AppApi,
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
