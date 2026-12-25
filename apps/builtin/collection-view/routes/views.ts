/**
 * The document and what htmx loads into it. The node, the Collection, the
 * filter, the sort and the view come from the Placement, never from the URL.
 */

import {
  parseNonNegativeInt,
  type PlacementEnvelope,
} from "../domain/model.ts";
import { AppApiError } from "../lib/app_api.ts";
import type { SafeHtml } from "../lib/html.ts";
import { documentResponse, htmlResponse, opensPage } from "../lib/htmx.ts";
import type { RouteContext, Router } from "../lib/router.ts";
import { renderAggregateView } from "../views/aggregate.ts";
import { renderBoardView } from "../views/board.ts";
import { renderRecordDrawer } from "../views/drawers.ts";
import { renderFormView } from "../views/form.ts";
import { renderTableView } from "../views/table.ts";
import type { AppDeps } from "./index.ts";

const UUID_RE =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export function recordId({ params }: RouteContext<AppDeps>): string {
  if (!UUID_RE.test(params.id)) {
    throw new AppApiError("Invalid record ID.", "INVALID", 400);
  }
  return params.id;
}

export function pageOffset(url: URL): number {
  return parseNonNegativeInt(url.searchParams.get("offset"), 0);
}

/** The view the Placement chose. */
export async function renderActiveView(
  { viewerToken, deps }: RouteContext<AppDeps>,
  placement: PlacementEnvelope,
  offset: number,
  banner?: SafeHtml,
): Promise<SafeHtml> {
  switch (placement.settings.view) {
    case "table":
      return renderTableView(
        placement,
        await deps.api.recordsPage(viewerToken, placement, offset),
      );
    case "board":
      return renderBoardView(
        placement,
        await deps.api.recordsPage(viewerToken, placement, offset),
        banner,
      );
    case "form":
      return renderFormView(placement, banner);
    case "aggregate": {
      const settings = placement.settings.aggregate;
      if (!settings || settings.aggregates.length === 0) {
        throw new AppApiError(
          "Aggregate view requires 'aggregate.aggregates' settings.",
          "INVALID",
          422,
        );
      }
      return renderAggregateView(
        placement,
        await deps.api.aggregate(viewerToken, placement, settings),
      );
    }
  }
}

/** The document, whose view starts on the page the URL names. */
function openDocument({ url }: RouteContext<AppDeps>): Promise<Response> {
  const offset = pageOffset(url);
  return documentResponse((shell) =>
    offset > 0
      ? shell.replace('data-offset="0"', `data-offset="${offset}"`)
      : shell,
  );
}

export function registerViewRoutes(router: Router<AppDeps>): void {
  router.get("/", openDocument);

  router.get("/view", async (ctx) => {
    if (opensPage(ctx.request)) return openDocument(ctx);
    const placement = await ctx.deps.api.loadPlacement(ctx.viewerToken);
    return htmlResponse(
      await renderActiveView(ctx, placement, pageOffset(ctx.url)),
    );
  });

  router.get("/records/:id", async (ctx) => {
    const id = recordId(ctx);
    const placement = await ctx.deps.api.loadPlacement(ctx.viewerToken);
    const record = await ctx.deps.api.record(ctx.viewerToken, placement, id);
    return htmlResponse(renderRecordDrawer(placement, record));
  });
}
