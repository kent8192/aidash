/** Follows: what a person wants to hear about, and when (F10). */

import {
  type CollectionStatus,
  managedCollection,
} from "../api/collections.ts";
import { insertRecord, updateRecord } from "../api/records.ts";
import {
  FOLLOW_RECORD_KIND,
  type FollowData,
  initialRouterState,
  MAX_BATCH_MINUTES,
  MIN_BATCH_MINUTES,
  type OwnFollow,
  storedFollow,
} from "../domain/follow.ts";
import {
  choice,
  requiredNumber,
  requiredText,
  requireShownVersion,
  text,
  texts,
} from "../domain/forms.ts";
import { invalid, notFound, type Say } from "../domain/refusals.ts";
import { effectiveTimeZone } from "../domain/viewer.ts";
import { joinHtml, SafeHtml } from "../lib/html.ts";
import type { Router } from "../lib/router.ts";
import { renderAlertBanner } from "../views/components.ts";
import {
  renderFollowDrawer,
  renderFollowDutyButton,
} from "../views/follows.ts";
import type { AppDeps } from "./deps.ts";
import {
  reading,
  type ReportsRequest,
  requireCollection,
  writing,
} from "./request.ts";

const MAX_NAME_CHARS = 80;

function requireOwnFollow(page: ReportsRequest, id: string): OwnFollow {
  const found = page.ownFollows().find((f) => f.record.id === id);
  if (!found) throw notFound((m) => m.followNotFound);
  return found;
}

/** Why this person cannot follow Reports, or null. */
function followProblem(page: ReportsRequest): Say | null {
  const { viewer, collections } = page.state;
  const node = viewer.defaultNode;
  if (node === null) {
    return (m) => m.followOutside;
  }
  if (!managedCollection(collections, node, "follow")) {
    return (m) => m.followNotSetUp(node);
  }
  return page.placement.placementId ? null : (m) => m.followNoPage;
}

function followDrawer(page: ReportsRequest, id: string | null): SafeHtml {
  const problem = followProblem(page);
  return renderFollowDrawer(
    page.state,
    page.settings,
    problem ? [] : page.ownFollows(),
    problem || id === null ? null : requireOwnFollow(page, id),
    problem?.(page.m) ?? null,
  );
}

function followFrom(page: ReportsRequest, form: FormData): FollowData {
  const { viewer, report, duties } = page.state;
  const mode = choice(
    form,
    "mode",
    (m) => m.fScope,
    ["all_followed", "selected"],
    "all_followed",
  );
  const picked = (name: string, readable: readonly string[]) => {
    const ids = mode === "selected" ? texts(form, name) : [];
    if (ids.some((id) => !readable.includes(id))) {
      throw invalid((m) => m.selectionOutside);
    }
    return ids;
  };
  const nodeIds = picked("node_ids", viewer.readableNodes);
  const dutyIds = picked(
    "duty_ids",
    duties.filter((d) => !d.reportFollowId).map((d) => d.id),
  );
  const kgiIds = picked(
    "kgi_ids",
    report.kgis.map((k) => k.id),
  );
  if (
    mode === "selected" &&
    nodeIds.length + dutyIds.length + kgiIds.length === 0
  ) {
    throw invalid((m) => m.selectionEmpty);
  }
  let batchMinutes: number | null = null;
  if (text(form, "every_time") !== "true") {
    batchMinutes = text(form, "batch_minutes")
      ? requiredNumber(form, "batch_minutes", (m) => m.fBatchInterval)
      : page.settings.default_follow_rules.default_batch_minutes;
    if (
      !Number.isInteger(batchMinutes) ||
      batchMinutes < MIN_BATCH_MINUTES ||
      batchMinutes > MAX_BATCH_MINUTES
    ) {
      throw invalid((m) => m.batchRange(MIN_BATCH_MINUTES, MAX_BATCH_MINUTES));
    }
  }
  const name = requiredText(form, "name", (m) => m.fName);
  if ([...name].length > MAX_NAME_CHARS) {
    throw invalid((m) => m.nameTooLong(MAX_NAME_CHARS));
  }
  const { tenant_kgis, administered_node_kgis, requested_duties } =
    page.settings.default_follow_rules;
  return {
    recordKind: FOLLOW_RECORD_KIND,
    subject: viewer.subject,
    name,
    mode,
    kgiIds,
    nodeIds,
    dutyIds,
    rules: { tenant_kgis, administered_node_kgis, requested_duties },
    batchMinutes,
    timeZone: effectiveTimeZone(viewer),
    link: page.pageLink(),
    // `followProblem` refused a page without a Placement.
    placementId: page.placement.placementId as string,
    status: "active",
  };
}

function followCollection(
  page: ReportsRequest,
): CollectionStatus & { id: string } {
  const problem = followProblem(page);
  if (problem) throw invalid(problem);
  return requireCollection(
    page.state,
    page.state.viewer.defaultNode as string,
    "follow",
  );
}

async function createFollow(
  page: ReportsRequest,
  form: FormData,
): Promise<Response> {
  const collection = followCollection(page);
  const data = followFrom(page, form);
  // What is there now is not news, so the first firing compares with it.
  const router = await initialRouterState(data, page.state, page.now);
  const id = await insertRecord(
    page.client,
    collection,
    await storedFollow({ ...data, router }, page.state.seal),
  );
  await page.reload();
  const created = requireOwnFollow(page, id);
  const said = page.m.didAddFollow(data.name);
  return page.page(
    joinHtml([
      renderAlertBanner(said, "success"),
      renderFollowDutyButton(created, page.state, page.state.viewer.locale),
    ]),
    200,
    said,
  );
}

async function editFollow(
  page: ReportsRequest,
  id: string,
  form: FormData,
): Promise<Response> {
  const collection = followCollection(page);
  const { record, data: before } = requireOwnFollow(page, id);
  requireShownVersion(form, record);
  const data = followFrom(page, form);
  const router = await initialRouterState(data, page.state, page.now);
  await updateRecord(
    page.client,
    collection,
    record,
    await storedFollow({ ...data, router }, page.state.seal),
  );
  await page.reload();
  // The Duty holds its triggers and interval itself (F10).
  const duty = page.state.duties.find((d) => d.reportFollowId === id);
  const stale =
    duty && (before.batchMinutes === null) !== (data.batchMinutes === null);
  const said = page.m.didSaveFollow(data.name);
  return page.page(
    joinHtml([
      renderAlertBanner(said, "success"),
      duty &&
        renderAlertBanner(
          page.m.dutyKeepsOwn(duty.name, Boolean(stale)),
          "warning",
        ),
    ]),
    200,
    said,
  );
}

async function endFollow(
  page: ReportsRequest,
  id: string,
  form: FormData,
): Promise<Response> {
  const collection = followCollection(page);
  const { record, data } = requireOwnFollow(page, id);
  requireShownVersion(form, record);
  await updateRecord(page.client, collection, record, { status: "ended" });
  return page.done(page.m.didEndFollow(data.name));
}

export function registerFollowRoutes(router: Router<AppDeps>): void {
  router
    .get(
      "/forms/follow",
      reading((page) => followDrawer(page, null)),
    )
    .get(
      "/forms/follow/:id",
      reading((page, { params }) => followDrawer(page, params.id)),
    )
    .get(
      "/duty-template/reports.follow",
      reading((page) => followDrawer(page, null)),
    )
    .post("/follows", writing(createFollow))
    .post(
      "/follows/:id/edit",
      writing((page, form, id) => editFollow(page, id, form)),
    )
    .post(
      "/follows/:id/end",
      writing((page, form, id) => endFollow(page, id, form)),
    );
}
