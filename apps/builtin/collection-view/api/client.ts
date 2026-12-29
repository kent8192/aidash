/**
 * App API calls of this app.
 *
 * Placement configuration is always read live from the App API, never from
 * query parameters or browser bridge messages (#1658 decision 37).
 */

import {
  isPlainObject,
  type AggregateRow,
  type AggregateSettings,
  type AggregateSpec,
  type GroupBySpec,
  type PlacementConfig,
  type PlacementEnvelope,
  type RecordItem,
  type RecordPage,
  type SortSpec,
  type ValueType,
} from "../domain/model.ts";
import { AppApiError, type AppApiClient } from "../lib/app_api.ts";
import {
  AGGREGATE_RECORDS_QUERY,
  INSERT_RECORD_MUTATION,
  PLACEMENT_SETTINGS_QUERY,
  RECORD_QUERY,
  RECORDS_QUERY,
  UPDATE_RECORD_MUTATION,
} from "./queries.ts";

const DEFAULT_PAGE_SIZE = 25;

function toGqlValueType(valueType: ValueType): string {
  return valueType.toUpperCase();
}

function toGqlSort(
  sort: SortSpec[] | undefined,
): Array<Record<string, string>> | undefined {
  if (!sort || sort.length === 0) return undefined;
  return sort.map((s) => ({
    field: s.field,
    valueType: toGqlValueType(s.value_type),
    direction: s.direction.toUpperCase(),
  }));
}

function toGqlGroupBy(
  groupBy: GroupBySpec[] | undefined,
): Array<Record<string, string>> | undefined {
  if (!groupBy || groupBy.length === 0) return undefined;
  return groupBy.map((g) => ({
    field: g.field,
    valueType: toGqlValueType(g.value_type),
  }));
}

function toGqlAggregates(
  aggregates: AggregateSpec[],
): Array<Record<string, string>> {
  return aggregates.map((agg) => {
    const out: Record<string, string> = {
      name: agg.name,
      op: agg.op.toUpperCase(),
    };
    if (agg.field) out.field = agg.field;
    if (agg.value_type) out.valueType = toGqlValueType(agg.value_type);
    return out;
  });
}

interface WrittenRecord {
  record: RecordItem;
  version: number;
}

export class CollectionApi {
  readonly #client: AppApiClient;

  constructor(client: AppApiClient) {
    this.#client = client;
  }

  async loadPlacement(viewerToken: string): Promise<PlacementEnvelope> {
    const data = await this.#client.graphql<{
      placementSettings?: {
        placementId?: string;
        node?: string;
        name?: string;
        settings?: unknown;
      };
    }>(viewerToken, PLACEMENT_SETTINGS_QUERY);
    const raw = data.placementSettings;
    if (!raw || typeof raw.node !== "string" || !raw.node) {
      throw new AppApiError(
        "Placement settings missing node identity.",
        "INVALID",
        502,
      );
    }
    let settingsObj: unknown = raw.settings;
    if (typeof settingsObj === "string") {
      try {
        settingsObj = JSON.parse(settingsObj);
      } catch {
        throw new AppApiError(
          "Placement settings JSON is invalid.",
          "INVALID",
          502,
        );
      }
    }
    if (!isPlainObject(settingsObj)) {
      throw new AppApiError(
        "Placement settings must be an object.",
        "INVALID",
        502,
      );
    }
    const view = settingsObj.view;
    const collection = settingsObj.collection;
    if (
      (view !== "table" &&
        view !== "board" &&
        view !== "form" &&
        view !== "aggregate") ||
      typeof collection !== "string" ||
      !collection
    ) {
      throw new AppApiError(
        "Placement settings require valid 'view' and 'collection'.",
        "INVALID",
        502,
      );
    }
    return {
      placementId: raw.placementId,
      node: raw.node,
      name: raw.name,
      settings: settingsObj as unknown as PlacementConfig,
    };
  }

  async recordsPage(
    viewerToken: string,
    placement: PlacementEnvelope,
    offset: number,
  ): Promise<RecordPage> {
    const { page_size, filter, sort, collection } = placement.settings;
    const limit =
      typeof page_size === "number" && page_size >= 1
        ? Math.floor(page_size)
        : DEFAULT_PAGE_SIZE;
    const { records: page } = await this.#client.graphql<{
      records: RecordPage;
    }>(viewerToken, RECORDS_QUERY, {
      node: placement.node,
      collectionName: collection,
      filter: filter ?? null,
      sort: toGqlSort(sort) ?? null,
      limit,
      offset,
    });
    // The last page may have emptied since the viewer opened it.
    if (page.records.length === 0 && page.total > 0 && offset > 0) {
      const last = Math.floor((page.total - 1) / limit) * limit;
      if (last < offset) return this.recordsPage(viewerToken, placement, last);
    }
    return page;
  }

  async record(
    viewerToken: string,
    placement: PlacementEnvelope,
    id: string,
  ): Promise<RecordItem> {
    const { record } = await this.#client.graphql<{
      record: RecordItem | null;
    }>(viewerToken, RECORD_QUERY, {
      node: placement.node,
      collectionName: placement.settings.collection,
      id,
    });
    if (!record) throw new AppApiError("Record not found.", "NOT_FOUND", 404);
    return record;
  }

  async insert(
    viewerToken: string,
    placement: PlacementEnvelope,
    data: Record<string, unknown>,
  ): Promise<WrittenRecord> {
    const { insertRecord } = await this.#client.graphql<{
      insertRecord: WrittenRecord;
    }>(viewerToken, INSERT_RECORD_MUTATION, {
      node: placement.node,
      collectionName: placement.settings.collection,
      data,
    });
    return insertRecord;
  }

  async update(
    viewerToken: string,
    placement: PlacementEnvelope,
    id: string,
    expectedVersion: number,
    patch: Record<string, unknown>,
  ): Promise<WrittenRecord> {
    const { updateRecord } = await this.#client.graphql<{
      updateRecord: WrittenRecord;
    }>(viewerToken, UPDATE_RECORD_MUTATION, {
      node: placement.node,
      collectionName: placement.settings.collection,
      id,
      expectedVersion,
      patch,
    });
    return updateRecord;
  }

  async aggregate(
    viewerToken: string,
    placement: PlacementEnvelope,
    settings: AggregateSettings,
  ): Promise<AggregateRow[]> {
    const { aggregateRecords } = await this.#client.graphql<{
      aggregateRecords: AggregateRow[];
    }>(viewerToken, AGGREGATE_RECORDS_QUERY, {
      node: placement.node,
      collectionName: placement.settings.collection,
      filter: placement.settings.filter ?? null,
      groupBy: toGqlGroupBy(settings.group_by) ?? null,
      aggregates: toGqlAggregates(settings.aggregates),
    });
    return aggregateRecords;
  }
}
