/** The page itself, and remembering when it was last opened (F13). */

import { managedCollection } from "../api/collections.ts";
import { insertRecord, updateRecord } from "../api/records.ts";
import { OPENED_RECORD_KIND } from "../api/report.ts";
import { messages } from "../domain/i18n.ts";
import { AppApiError } from "../lib/app_api.ts";
import { documentResponse } from "../lib/htmx.ts";
import type { Router } from "../lib/router.ts";
import type { AppDeps } from "./deps.ts";
import { reading, type ReportsRequest, writing } from "./request.ts";

/** Remembers this opening, so the next Report can say what changed since. */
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
}

export function registerViewRoutes(router: Router<AppDeps>): void {
  router
    .get("/", ({ request }) => {
      // Until the dashboard says which language, the browser's is the best guess.
      const m = messages(request.headers.get("accept-language"));
      return documentResponse((shell) =>
        shell
          .replace('<html lang="en"', `<html lang="${m.lang}"`)
          .replace(messages("en").loading, m.loading),
      );
    })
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
