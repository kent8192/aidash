/** The page itself, and remembering when it was last opened (F13). */

import { managedCollection } from "../api/collections.ts";
import { insertRecord, updateRecord } from "../api/records.ts";
import { OPENED_RECORD_KIND } from "../api/report.ts";
import { AppApiError } from "../lib/app_api.ts";
import { documentResponse } from "../lib/htmx.ts";
import type { Router } from "../lib/router.ts";
import type { AppDeps } from "./deps.ts";
import { reading, type ReportsRequest, writing } from "./request.ts";

/** Gives this Placement's threshold to the viewer's follows opened on it. */
async function refreshPaceThreshold(
  page: ReportsRequest,
  collection: {
    node: string;
    id: string;
  },
): Promise<void> {
  if (!page.placement.placementId) return;
  const { default_pace_threshold_ratio } = page.settings.default_follow_rules;
  const link = page.pageLink();
  for (const { record, data } of page.ownFollows()) {
    if (
      data.link !== link ||
      data.rules.default_pace_threshold_ratio === default_pace_threshold_ratio
    ) {
      continue;
    }
    try {
      await updateRecord(page.client, collection, record, {
        rules: { default_pace_threshold_ratio },
      });
    } catch (err) {
      // The next opening tries again.
      if (
        !(err instanceof AppApiError) ||
        (err.status !== 409 && err.status !== 403)
      ) {
        throw err;
      }
    }
  }
}

/** Remembers page opening, so the next Report can say what changed since. */
async function recordOpening(page: ReportsRequest): Promise<void> {
  const { state, client } = page;
  const collection = managedCollection(
    state.collections,
    state.viewer.defaultNode,
    "follow",
  );
  if (!collection) return;
  const openedAt = page.now.toISOString();
  try {
    if (state.opened) {
      await updateRecord(client, collection, state.opened, {
        openedAt,
        previousOpenedAt: state.opened.openedAt,
      });
    } else {
      await insertRecord(client, collection, {
        recordKind: OPENED_RECORD_KIND,
        subject: state.viewer.subject,
        openedAt,
        previousOpenedAt: null,
      });
    }
  } catch (err) {
    // A second tab was faster, or this person may only read the default Node.
    // The Report itself is unaffected.
    if (
      !(err instanceof AppApiError) ||
      (err.status !== 409 && err.status !== 403)
    ) {
      throw err;
    }
  }
  await refreshPaceThreshold(page, collection);
}

export function registerViewRoutes(router: Router<AppDeps>): void {
  router
    .get("/", () => documentResponse())
    .get(
      "/view",
      reading((page) => page.page()),
    )
    .post(
      "/open",
      writing(
        async (page) => {
          await recordOpening(page);
          return page.page();
        },
        { opening: true },
      ),
    );
}
