/**
 * Pure domain types and rules for this Tenant App.
 *
 * Keep `domain/` free of HTTP, HTMX, and GraphQL I/O so every rule can be unit
 * tested directly with `deno test`.
 */

export const ITEM_STATUSES = ["open", "in_progress", "done"] as const;
export type ItemStatus = (typeof ITEM_STATUSES)[number];

export interface PlacementSettings {
  collection: string;
  title: string | null;
}

export const DEFAULT_SETTINGS: PlacementSettings = {
  collection: "items",
  title: null,
};

export interface PlacementMeta {
  placementId: string;
  node: string | null;
  name: string;
  settings: PlacementSettings;
}

export interface NodeSummary {
  name: string;
  label: string;
}

export interface ViewerSummary {
  subject: string;
  displayName: string;
  timeZone: string;
  locale: string;
  defaultNode: string | null;
  nodes: readonly NodeSummary[];
}

export interface TemplateItem {
  id: string;
  version: number;
  title: string;
  status: ItemStatus;
  notes: string | null;
  updatedBy: string;
  updatedAt: string;
}

export interface NewTemplateItemInput {
  title: string;
  status: ItemStatus;
  notes: string | null;
}

const VALID_COLLECTION_NAME = /^[a-z][a-z0-9_-]{0,127}$/;

export function parsePlacementSettings(raw: unknown): PlacementSettings {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
    return { ...DEFAULT_SETTINGS };
  }
  const obj = raw as Record<string, unknown>;
  const collection =
    typeof obj.collection === "string" &&
    VALID_COLLECTION_NAME.test(obj.collection)
      ? obj.collection
      : DEFAULT_SETTINGS.collection;
  const title =
    typeof obj.title === "string" && obj.title.trim().length > 0
      ? obj.title.trim()
      : null;
  return { collection, title };
}

export function normalizeItemStatus(raw: unknown): ItemStatus {
  if (
    typeof raw === "string" &&
    (ITEM_STATUSES as readonly string[]).includes(raw)
  ) {
    return raw as ItemStatus;
  }
  return "open";
}

export function toTemplateItem(row: {
  id: string;
  version: number;
  data: Record<string, unknown>;
  updatedBy: string;
  updatedAt: string;
}): TemplateItem {
  const title =
    typeof row.data.title === "string" && row.data.title.trim().length > 0
      ? row.data.title.trim()
      : "Untitled";
  const notes =
    typeof row.data.notes === "string" && row.data.notes.trim().length > 0
      ? row.data.notes.trim()
      : null;
  return {
    id: row.id,
    version: row.version,
    title,
    status: normalizeItemStatus(row.data.status),
    notes,
    updatedBy: row.updatedBy,
    updatedAt: row.updatedAt,
  };
}
