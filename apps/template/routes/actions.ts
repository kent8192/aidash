/**
 * HTMX mutation routes (`POST`, `PATCH`, `DELETE`).
 *
 * A form's own target is `#drawer-error`, so a refusal shows beside what was
 * typed. On success, retarget the updated partial fragment to the list, close
 * the drawer with `aidash:close`, and emit `app-refresh` so the shell can
 * reconcile counts without re-rendering the full page inline.
 */

import { ITEM_STATUSES } from "../domain/model.ts";
import { AppApiError } from "../lib/app_api.ts";
import { FormParser } from "../lib/forms.ts";
import { htmxResponse } from "../lib/htmx.ts";
import type { Router } from "../lib/router.ts";
import { renderItemCard } from "../views/main.ts";
import type { AppDeps } from "./index.ts";

export function registerActionRoutes(router: Router<AppDeps>): void {
  router.post("/items", async ({ request, viewerToken, deps }) => {
    const form = await FormParser.fromRequest(request);
    const title = form.requiredString("title", "Title", 200);
    const status = form.oneOf("status", ITEM_STATUSES, "open", "Status");
    const notes = form.optionalString("notes", 2000);

    const [placement, viewer] = await Promise.all([
      deps.api.loadPlacement(viewerToken),
      deps.api.loadViewer(viewerToken),
    ]);
    const node = placement.node ?? viewer.defaultNode;
    if (!node) {
      throw new AppApiError(
        "No readable Node is available for this Placement.",
        "FORBIDDEN",
        403,
      );
    }
    const created = await deps.api.createItem(
      viewerToken,
      node,
      placement.settings.collection,
      { title, status, notes },
    );

    return htmxResponse(renderItemCard(created, viewer), {
      status: 201,
      trigger: "aidash:close, app-refresh",
      retarget: "#items-list",
      reswap: "beforeend",
    });
  });
}
