/** The Placement this page is opened on, and the tools its Node can see. */

import {
  normalizeSettings,
  type ReportsPlacementSettings,
} from "../domain/logic.ts";
import { AppApiError } from "../lib/app_api.ts";
import type { AppApi } from "./client.ts";

export interface Placement {
  placementId: string | null;
  node: string | null;
  settings: ReportsPlacementSettings;
}

export async function readPlacement(client: AppApi): Promise<Placement> {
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

/** The Script tool version at this Node, or null when it can see none. */
export async function findScriptTool(
  client: AppApi,
  node: string,
  id: string,
  version: string,
): Promise<{ bundledApp: string | null } | null> {
  try {
    const { scriptTool } = await client.graphql<{
      scriptTool: { bundledApp: string | null };
    }>(
      `query Reports_scriptTool($node: String!, $id: String!, $version: String!) {
        scriptTool(node: $node, id: $id, version: $version) { bundledApp }
      }`,
      { node, id, version },
    );
    return scriptTool;
  } catch (err) {
    if (err instanceof AppApiError && err.code === "NOT_FOUND") return null;
    throw err;
  }
}
