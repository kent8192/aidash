/**
 * Domain-oriented App API adapter.
 *
 * Expose small, targeted read/write methods so each route fetches only the
 * data it needs (for example, drawer forms do not reload full list views).
 */

import {
  DEFAULT_SETTINGS,
  parsePlacementSettings,
  toTemplateItem,
  type NewTemplateItemInput,
  type PlacementMeta,
  type TemplateItem,
  type ViewerSummary,
} from "../domain/model.ts";
import { AppApiError, type AppApiClient } from "../lib/app_api.ts";
import {
  INSERT_RECORD_MUTATION,
  LIST_RECORDS_QUERY,
  PLACEMENT_SETTINGS_QUERY,
  VIEWER_CONTEXT_QUERY,
} from "./queries.ts";

interface RawPlacementResponse {
  placementSettings: {
    placementId: string;
    node: string | null;
    name: string;
    settings: unknown;
  };
}

interface RawViewerContextResponse {
  settings: {
    viewer: {
      subject: string;
      displayName: string | null;
      timeZone: string | null;
      locale: string | null;
    };
    nodes: Array<{ name: string; label: string | null; isDefault: boolean }>;
  };
}

interface RawRecordRow {
  id: string;
  version: number;
  data: Record<string, unknown>;
  createdBy: string;
  createdAt: string;
  updatedBy: string;
  updatedAt: string;
}

interface RawRecordsResponse {
  records: {
    records: RawRecordRow[];
    total: number;
  };
}

interface RawInsertResponse {
  insertRecord: { record: RawRecordRow };
}

export class TemplateApi {
  readonly #client: AppApiClient;

  constructor(client: AppApiClient) {
    this.#client = client;
  }

  async loadPlacement(viewerToken: string): Promise<PlacementMeta> {
    const data = await this.#client.graphql<RawPlacementResponse>(
      viewerToken,
      PLACEMENT_SETTINGS_QUERY,
    );
    const raw = data.placementSettings;
    return {
      placementId: raw.placementId,
      node: raw.node,
      name: raw.name || "App Template",
      settings: parsePlacementSettings(raw.settings ?? DEFAULT_SETTINGS),
    };
  }

  async loadViewer(viewerToken: string): Promise<ViewerSummary> {
    const data = await this.#client.graphql<RawViewerContextResponse>(
      viewerToken,
      VIEWER_CONTEXT_QUERY,
    );
    const { viewer, nodes } = data.settings;
    const defaultNode =
      nodes.find((n) => n.isDefault)?.name ?? nodes[0]?.name ?? null;
    return {
      subject: viewer.subject,
      displayName: viewer.displayName ?? viewer.subject,
      timeZone: viewer.timeZone || "UTC",
      locale: viewer.locale || "en",
      defaultNode,
      nodes: nodes.map((n) => ({ name: n.name, label: n.label || n.name })),
    };
  }

  async resolveTargetNode(
    viewerToken: string,
    placement: PlacementMeta,
  ): Promise<string> {
    if (placement.node) return placement.node;
    const viewer = await this.loadViewer(viewerToken);
    if (!viewer.defaultNode) {
      throw new AppApiError(
        "No readable Node is available for this Placement.",
        "FORBIDDEN",
        403,
      );
    }
    return viewer.defaultNode;
  }

  async listItems(
    viewerToken: string,
    node: string,
    collection: string,
  ): Promise<TemplateItem[]> {
    const rows = await this.#client.paginate<RawRecordRow>(
      async (offset, limit) => {
        const res = await this.#client.graphql<RawRecordsResponse>(
          viewerToken,
          LIST_RECORDS_QUERY,
          { node, collection, limit, offset },
        );
        return { items: res.records.records, total: res.records.total };
      },
    );
    return rows.map((row) => toTemplateItem(row));
  }

  async createItem(
    viewerToken: string,
    node: string,
    collection: string,
    input: NewTemplateItemInput,
  ): Promise<TemplateItem> {
    const res = await this.#client.graphql<RawInsertResponse>(
      viewerToken,
      INSERT_RECORD_MUTATION,
      {
        node,
        collection,
        data: {
          title: input.title,
          status: input.status,
          notes: input.notes,
        },
      },
    );
    return toTemplateItem(res.insertRecord.record);
  }
}
