/** Which Collections are Reports' own. */

import { fieldAuthors } from "../domain/history.ts";
import { COLLECTION_KINDS, type CollectionKind } from "../domain/logic.ts";
import { type AppApi, inBatches } from "./client.ts";
import {
  insertRecord,
  readRecords,
  textEquals,
  withHistories,
} from "./records.ts";

/** Marks the Collections Reports may read and write. */
export const MARKER_RECORD_KIND = "aidash.reports.collection";

/**
 * Guards one indicator's measurements: each measurement changes it at the
 * version read before counting, so of two at once only one is written.
 */
export const MEASURING_RECORD_KIND = "aidash.reports.measuring";

export interface CollectionStatus {
  node: string;
  kind: CollectionKind;
  /**
   * `managed`: Reports made this Collection or an administrator adopted it.
   * `foreign`: a Collection of that name exists, and is none of Reports' business.
   */
  state: "managed" | "foreign" | "missing";
  id: string | null;
  retentionDays: number | null;
  /** The marker Record, whose version guards admission against the limits. */
  marker: { id: string; version: number } | null;
}

interface RawCollection {
  id: string;
  name: string;
  retentionDays: number | null;
}

/**
 * Finds the Collections Reports may touch. A name is not enough: `measurement`
 * may be anyone's. A Collection counts only when it holds a marker Record that
 * names its own ID and was written through the Reports app.
 */
export async function readCollections(
  client: AppApi,
  nodes: readonly string[],
): Promise<CollectionStatus[]> {
  const listed = await inBatches<string, RawCollection[]>(
    client,
    "Reports_collections",
    nodes,
    (i) => ({
      args: `collections(node: $node${i})`,
      body: "id name retentionDays",
      types: { node: "String!" },
      variables: (node) => ({ node }),
    }),
  );
  const statuses = nodes.flatMap((node, i) =>
    COLLECTION_KINDS.map((kind): CollectionStatus => {
      const found = listed[i].find((c) => c.name === kind);
      return {
        node,
        kind,
        state: found ? "foreign" : "missing",
        id: found?.id ?? null,
        retentionDays: found?.retentionDays ?? null,
        marker: null,
      };
    }),
  );
  await Promise.all(
    statuses.map(async (status) => {
      if (!status.id) return;
      const markers = await withHistories(
        client,
        status.node,
        status.id,
        await readRecords(
          client,
          status.node,
          status.id,
          textEquals("recordKind", MARKER_RECORD_KIND),
        ),
      );
      const own = markers
        .filter(
          (marker) =>
            marker.data.collectionId === status.id &&
            marker.data.collectionKind === status.kind &&
            fieldAuthors(marker.versions, [
              "recordKind",
              "collectionKind",
              "collectionId",
            ]).every((author) => author.viaReports),
        )
        .sort((a, b) => a.id.localeCompare(b.id))[0];
      if (own) {
        status.state = "managed";
        status.marker = { id: own.id, version: own.version };
      }
    }),
  );
  return statuses;
}

export function managedCollection(
  collections: readonly CollectionStatus[],
  node: string | null,
  kind: CollectionKind,
): (CollectionStatus & { id: string }) | null {
  const found = collections.find(
    (c) => c.node === node && c.kind === kind && c.state === "managed",
  );
  return found?.id ? { ...found, id: found.id } : null;
}

/** Creates a Collection of Reports' own, marked as such. */
export async function createCollection(
  client: AppApi,
  node: string,
  kind: CollectionKind,
  retentionDays: number | null,
): Promise<void> {
  const { createCollection: created } = await client.graphql<{
    createCollection: { id: string };
  }>(
    `mutation Reports_createCollection($node: String!, $name: String!, $days: Int) {
      createCollection(node: $node, name: $name, retentionDays: $days) { id }
    }`,
    { node, name: kind, days: retentionDays },
  );
  await claimCollection(client, node, kind, created.id);
}

/** Marks a Collection as one Reports may read and write. */
export async function claimCollection(
  client: AppApi,
  node: string,
  kind: CollectionKind,
  id: string,
): Promise<void> {
  await insertRecord(
    client,
    { node, id },
    {
      recordKind: MARKER_RECORD_KIND,
      collectionKind: kind,
      collectionId: id,
    },
  );
}

export async function setRetention(
  client: AppApi,
  collection: { node: string; id: string },
  days: number,
): Promise<void> {
  await client.graphql(
    `mutation Reports_retention($node: String!, $id: ID, $days: Int) {
      updateCollectionRetention(node: $node, id: $id, retentionDays: $days) { id }
    }`,
    { node: collection.node, id: collection.id, days },
  );
}
