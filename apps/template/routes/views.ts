/**
 * The page itself, and its read-only HTMX view and drawer form routes.
 *
 * Notice that `/forms/item` loads only `placementSettings` rather than
 * reloading every collection record needed by `/view`.
 */

import { documentResponse, htmlResponse } from "../lib/htmx.ts";
import type { Router } from "../lib/router.ts";
import { renderNewItemDrawer } from "../views/drawers.ts";
import { renderMainView } from "../views/main.ts";
import type { AppDeps } from "./index.ts";

export function registerViewRoutes(router: Router<AppDeps>): void {
  const handleView = async ({
    viewerToken,
    deps,
  }: {
    viewerToken: string;
    deps: AppDeps;
  }) => {
    const [placement, viewer] = await Promise.all([
      deps.api.loadPlacement(viewerToken),
      deps.api.loadViewer(viewerToken),
    ]);
    const node = placement.node ?? viewer.defaultNode;
    const items = node
      ? await deps.api.listItems(
          viewerToken,
          node,
          placement.settings.collection,
        )
      : [];

    return htmlResponse(
      renderMainView({
        placement,
        viewer,
        node: node ?? "unassigned",
        items,
        generatedAt: deps.now(),
      }),
    );
  };

  router.get("/", () => documentResponse());
  router.get("/view", handleView);

  router.get("/forms/item", async ({ viewerToken, deps }) => {
    const placement = await deps.api.loadPlacement(viewerToken);
    return htmlResponse(renderNewItemDrawer(placement.settings.collection));
  });
}
