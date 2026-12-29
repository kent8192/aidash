/** What the viewer's own position lets a page offer them. */

import type { CollectionStatus } from "../api/collections.ts";
import type { EvaluatedKgi, ViewerContext } from "./logic.ts";

export function effectiveTimeZone(viewer: ViewerContext): string {
  return (
    viewer.timeZone?.trim() || viewer.tenantDefaultTimeZone?.trim() || "UTC"
  );
}

/** Whether the viewer may set up and decide things at `node`. */
export function administers(viewer: ViewerContext, node: string): boolean {
  return viewer.isTenantAdmin || viewer.administeredNodes.includes(node);
}

/** The KGIs a KPI on `node` may serve: its own Node's, or a Tenant KGI. */
export function servableKgis(
  kgis: readonly EvaluatedKgi[],
  node: string | null,
): EvaluatedKgi[] {
  return kgis.filter(
    (k) =>
      k.lifecycle !== "ended" &&
      (node === null || k.scope === "tenant" || k.node === node),
  );
}

/** The Collections a Node needs: follows live only in the default Node. */
export function neededCollections(
  collections: readonly CollectionStatus[],
  defaultNode: string | null,
): CollectionStatus[] {
  return collections.filter(
    (c) => c.kind !== "follow" || c.node === defaultNode,
  );
}
