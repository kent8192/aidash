/** What changes Records: creating, editing and moving a card. */

import { allowsUnknownColumns, buildMergePatch } from "../domain/model.ts";
import {
  extractInsertDataFromSubmission,
  extractMoveFromSubmission,
  extractPatchFromSubmission,
  parseSubmission,
} from "../domain/submission.ts";
import { AppApiError } from "../lib/app_api.ts";
import { htmxResponse } from "../lib/htmx.ts";
import type { Router } from "../lib/router.ts";
import { renderBoardView } from "../views/board.ts";
import { renderAlertBanner } from "../views/components.ts";
import { renderRecordDrawer } from "../views/drawers.ts";
import type { AppDeps } from "./index.ts";
import { pageOffset, recordId, renderActiveView } from "./views.ts";

export function registerActionRoutes(router: Router<AppDeps>): void {
  router.post("/records", async (ctx) => {
    const { request, viewerToken, deps } = ctx;
    const placement = await deps.api.loadPlacement(viewerToken);
    const data = extractInsertDataFromSubmission(
      placement,
      await parseSubmission(request),
    );
    const { record, version } = await deps.api.insert(
      viewerToken,
      placement,
      data,
    );
    const banner = renderAlertBanner(
      `Created record ${record.id} (v${version}).`,
      "",
      "success",
    );
    return htmxResponse(await renderActiveView(ctx, placement, 0, banner), {
      retarget: "#app-content",
      reswap: "innerHTML",
    });
  });

  router.post("/records/:id", async (ctx) => {
    const { request, viewerToken, deps } = ctx;
    const id = recordId(ctx);
    const placement = await deps.api.loadPlacement(viewerToken);
    const { expectedVersion, patch } = extractPatchFromSubmission(
      placement,
      await parseSubmission(request),
    );
    if (Object.keys(patch).length === 0) {
      const record = await deps.api.record(viewerToken, placement, id);
      return htmxResponse(
        renderRecordDrawer(
          placement,
          record,
          renderAlertBanner("Nothing was changed."),
        ),
        { retarget: "#drawer" },
      );
    }
    const { record, version } = await deps.api.update(
      viewerToken,
      placement,
      id,
      expectedVersion,
      patch,
    );
    const banner = renderAlertBanner(
      `Saved record at v${version}.`,
      "",
      "success",
    );
    return htmxResponse(renderRecordDrawer(placement, record, banner), {
      trigger: "cv-refresh",
      retarget: "#drawer",
    });
  });

  router.post("/records/:id/move", async (ctx) => {
    const { request, url, viewerToken, deps } = ctx;
    const id = recordId(ctx);
    const placement = await deps.api.loadPlacement(viewerToken);
    const board = placement.settings.board;
    if (!board?.column_field) {
      throw new AppApiError(
        "Board column_field is not configured for this Placement.",
        "INVALID",
        422,
      );
    }
    const { expectedVersion, column } = extractMoveFromSubmission(
      await parseSubmission(request),
    );
    if (
      column !== null &&
      !allowsUnknownColumns(board) &&
      !board.columns?.includes(column)
    ) {
      throw new AppApiError(
        `Unknown target column: ${column}.`,
        "INVALID",
        400,
      );
    }
    await deps.api.update(
      viewerToken,
      placement,
      id,
      expectedVersion,
      buildMergePatch(board.column_field, column),
    );
    const page = await deps.api.recordsPage(
      viewerToken,
      placement,
      pageOffset(url),
    );
    return htmxResponse(renderBoardView(placement, page), {
      retarget: "#app-content",
      reswap: "innerHTML",
    });
  });
}
