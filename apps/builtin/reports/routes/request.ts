/**
 * One request to Reports, and how a route answers it.
 *
 * Every KGI and Certification write checks the viewer's authority first.
 * `domain/logic.ts` relies on that: it takes a write through this app as proof
 * that its writer held the authority at that moment.
 */

import { type AppApi, createAppApi } from "../api/client.ts";
import {
  type CollectionStatus,
  managedCollection,
  setRetention,
} from "../api/collections.ts";
import { type Placement, readPlacement } from "../api/placement.ts";
import { batchWrite } from "../api/records.ts";
import { type LoadedReport, loadReport } from "../api/report.ts";
import type { OwnFollow } from "../domain/follow.ts";
import { readForm } from "../domain/forms.ts";
import { type Messages, messages } from "../domain/i18n.ts";
import {
  type CollectionKind,
  countForLimit,
  type KgiData,
  type KpiData,
  type LimitScope,
  type ReportsPlacementSettings,
  retentionMonthsToDays,
  type ViewerContext,
} from "../domain/logic.ts";
import { forbidden, invalid, wordError } from "../domain/refusals.ts";
import { administers } from "../domain/viewer.ts";
import { AppApiError } from "../lib/app_api.ts";
import { html, joinHtml, SafeHtml } from "../lib/html.ts";
import { htmlResponse, htmxResponse, oobSwap } from "../lib/htmx.ts";
import type { RouteContext, RouteHandler } from "../lib/router.ts";
import {
  renderCollectionsBanner,
  renderRetentionDriftBanner,
} from "../views/banners.ts";
import {
  DRAWER_ERROR,
  NOTHING,
  renderAlertBanner,
  renderFailure,
} from "../views/components.ts";
import { renderDrawerShell } from "../views/fields.ts";
import { renderReportHtml } from "../views/report.ts";
import type { AppDeps } from "./deps.ts";

const ADMISSION_ATTEMPTS = 3;

/** Refuses a Node the viewer cannot read. */
export function requireReadableNode(viewer: ViewerContext, node: string) {
  if (!viewer.readableNodes.includes(node)) {
    throw forbidden((m) => m.nodeOutside);
  }
}

/** The Collection of Reports' own, or a refusal that says to set it up. */
export function requireCollection(
  state: LoadedReport,
  node: string,
  kind: CollectionKind,
): CollectionStatus & { id: string } {
  const collection = managedCollection(state.collections, node, kind);
  if (!collection) {
    throw invalid((m) => m.collectionMissing(node, kind));
  }
  return collection;
}

/** One request: the viewer's authority, clock and Placement, and what it saw. */
export class ReportsRequest {
  constructor(
    readonly client: AppApi,
    readonly placement: Placement,
    private readonly clock: () => Date,
    public now: Date,
    public state: LoadedReport,
  ) {}

  static async open(
    client: AppApi,
    clock: () => Date,
    opening: boolean,
  ): Promise<ReportsRequest> {
    const now = clock();
    const placement = await readPlacement(client);
    const state = await loadReport(client, {
      now,
      settings: placement.settings,
      opening,
    });
    return new ReportsRequest(client, placement, clock, now, state);
  }

  get settings(): ReportsPlacementSettings {
    return this.placement.settings;
  }

  /** The viewer's language. */
  get m(): Messages {
    return messages(this.state.viewer.locale);
  }

  get retentionDays(): number {
    return retentionMonthsToDays(this.settings.measurement_retention_months);
  }

  async reload(): Promise<void> {
    this.now = this.clock();
    this.state = await loadReport(this.client, {
      now: this.now,
      settings: this.settings,
    });
  }

  /** The Report, and `said` to a screen reader once it is on the screen. */
  page(
    banner: SafeHtml = NOTHING,
    status = 200,
    said = this.m.updated,
  ): Response {
    const { state } = this;
    return htmxResponse(
      renderReportHtml(
        state,
        joinHtml([
          banner,
          renderCollectionsBanner(state.collections, state.viewer),
          renderRetentionDriftBanner(
            this.driftedRetention(),
            this.retentionDays,
            state.viewer.locale,
          ),
        ]),
      ),
      { status, oob: [oobSwap("app-status", html`${said}`)] },
    );
  }

  async done(message: string, ...more: SafeHtml[]): Promise<Response> {
    await this.reload();
    return this.page(
      joinHtml([renderAlertBanner(message, "success"), ...more]),
      200,
      message,
    );
  }

  driftedRetention(): (CollectionStatus & { id: string })[] {
    const { collections, viewer } = this.state;
    return viewer.readableNodes.flatMap((node) => {
      const own = managedCollection(collections, node, "measurement");
      return own &&
        administers(viewer, node) &&
        own.retentionDays !== this.retentionDays
        ? [own]
        : [];
    });
  }

  /** Applies the Placement's retention to Reports' own Collections, by ID. */
  async syncRetention(nodes: readonly string[]): Promise<string[]> {
    const drifted = this.driftedRetention().filter((c) =>
      nodes.includes(c.node),
    );
    for (const collection of drifted) {
      await setRetention(this.client, collection, this.retentionDays);
    }
    return drifted.map((c) => c.node);
  }

  /**
   * Inserts an indicator unless its limit is reached. The insert also changes
   * the Collection's marker at the version read before the Records, so of two
   * people adding the last one at once, one starts over and sees the other's.
   */
  async admit(
    kind: "kgi" | "kpi",
    node: string,
    data: KgiData | KpiData,
    scope: LimitScope,
    targetId: string,
  ): Promise<void> {
    const limit = this.settings.limits[scope];
    for (let attempt = 1; ; attempt += 1) {
      const collection = requireCollection(this.state, node, kind);
      const count = countForLimit(
        scope,
        targetId,
        this.state.report.kgis,
        this.state.kpis,
      );
      if (count >= limit) {
        throw invalid((m) => m.limitReached(limit, count));
      }
      const marker = collection.marker as { id: string; version: number };
      try {
        await batchWrite(this.client, collection, [
          {
            op: "update",
            id: marker.id,
            expected_version: marker.version,
            patch: { lastAdmission: crypto.randomUUID() },
          },
          { op: "insert", data },
        ]);
        return;
      } catch (err) {
        const raced = err instanceof AppApiError && err.status === 409;
        if (!raced || attempt === ADMISSION_ATTEMPTS) throw err;
        await this.reload();
      }
    }
  }

  /** Where the dashboard shows this Placement. */
  pageLink(): string {
    const { node, placementId } = this.placement;
    // A Tenant-wide Placement has no Node; the dashboard shows it on any.
    const pageNode = node ?? (this.state.viewer.defaultNode as string);
    return `/nodes/${encodeURIComponent(pageNode)}/apps/${encodeURIComponent(placementId as string)}`;
  }

  ownFollows(): OwnFollow[] {
    return this.state.follows.filter(({ data }) => data.status === "active");
  }
}

type Context = RouteContext<AppDeps>;

function openRequest(
  { deps, viewerToken }: Context,
  opening = false,
): Promise<ReportsRequest> {
  return ReportsRequest.open(
    createAppApi(deps.api, viewerToken),
    deps.now,
    opening,
  );
}

const target = (request: Request) => request.headers.get("hx-target") ?? "";

/** A refusal in the shape of the place it goes to. */
export function refusalFor(
  request: Request,
  banner: SafeHtml,
  m: Messages,
): SafeHtml {
  switch (target(request)) {
    case "drawer":
      return renderDrawerShell(m.cannotShow, banner, m);
    case "app-content":
      return renderFailure(m, banner);
    default:
      return banner;
  }
}

/** Words a refusal in the viewer's language, once that is known. */
function refusal(page: ReportsRequest, err: unknown): [SafeHtml, number] {
  if (!(err instanceof AppApiError)) throw err;
  return [renderAlertBanner(wordError(err, page.m)), err.status];
}

/** A GET of a part of the page: a refusal takes that part's place. */
export function reading(
  show: (page: ReportsRequest, ctx: Context) => Response | SafeHtml,
): RouteHandler<AppDeps> {
  return async (ctx) => {
    const page = await openRequest(ctx);
    try {
      const shown = show(page, ctx);
      return shown instanceof Response ? shown : htmlResponse(shown);
    } catch (err) {
      const [banner, status] = refusal(page, err);
      return htmlResponse(refusalFor(ctx.request, banner, page.m), status);
    }
  };
}

/**
 * A POST: a refused one leaves the Report on the screen, with the reason above.
 * From the drawer the reason goes into the drawer, which stays with what was
 * typed; what succeeds closes it and shows the Report.
 */
export function writing(
  act: (
    page: ReportsRequest,
    form: FormData,
    id: string,
  ) => Promise<Response> | Response,
  { opening = false } = {},
): RouteHandler<AppDeps> {
  return async (ctx) => {
    const form = await readForm(ctx.request);
    const page = await openRequest(ctx, opening);
    const fromDrawer = `#${target(ctx.request)}` === DRAWER_ERROR;
    try {
      const response = await act(page, form, ctx.params.id ?? "");
      if (fromDrawer) {
        response.headers.set("hx-retarget", "#app-content");
        response.headers.set("hx-trigger", "aidash:close");
      }
      return response;
    } catch (err) {
      const [banner, status] = refusal(page, err);
      return fromDrawer
        ? htmlResponse(banner, status)
        : page.page(banner, status, "");
    }
  };
}
