/** KGIs: only who administers their scope may decide about them. */

import { insertRecord, updateRecord } from "../api/records.ts";
import {
  changedOnly,
  choice,
  deadline,
  meaning,
  paceThreshold,
  requiredNumber,
  requiredText,
  requireShownVersion,
  successor,
  text,
  timeZone,
} from "../domain/forms.ts";
import type { Messages } from "../domain/i18n.ts";
import {
  canAdministerKgi,
  type EvaluatedKgi,
  type KgiData,
  type RecordEntry,
} from "../domain/logic.ts";
import { forbidden, invalid, notFound } from "../domain/refusals.ts";
import { administers, effectiveTimeZone } from "../domain/viewer.ts";
import type { Router } from "../lib/router.ts";
import {
  renderKgiCreateDrawer,
  renderKgiEditDrawer,
} from "../views/drawers.ts";
import type { AppDeps } from "./deps.ts";
import { carryOver, measurementChoice } from "./measurement_choice.ts";
import {
  reading,
  type ReportsRequest,
  requireCollection,
  requireReadableNode,
  writing,
} from "./request.ts";

async function createKgi(
  page: ReportsRequest,
  form: FormData,
): Promise<Response> {
  const { viewer } = page.state;
  const scope = choice(
    form,
    "scope",
    (m) => m.fScope,
    ["node", "tenant"],
    "node",
  );
  if (scope === "tenant") {
    if (!viewer.isTenantAdmin) {
      throw forbidden((m) => m.tenantKgiForbidden);
    }
    if (viewer.defaultNode === null) {
      throw forbidden((m) => m.tenantOutside);
    }
  }
  const node =
    scope === "tenant"
      ? (viewer.defaultNode as string)
      : requiredText(form, "node", (m) => m.fNode);
  requireReadableNode(viewer, node);
  if (!administers(viewer, node)) {
    throw forbidden((m) => m.nodeKgiForbidden(node));
  }
  requireCollection(page.state, node, "kgi");
  const data: KgiData = {
    scope,
    name: requiredText(form, "name", (m) => m.fKgiName),
    ...meaning(form),
    target: requiredNumber(form, "target", (m) => m.fTarget),
    deadline: deadline(form),
    timeZone: timeZone(form, effectiveTimeZone(viewer)),
    ...(await measurementChoice(page.client, form, "kgi", node, null, scope)),
    successorId: successor(form, page.state.people),
    ownerId: viewer.subject,
    paceThreshold: paceThreshold(
      form,
      page.settings.default_follow_rules.default_pace_threshold_ratio,
    ),
    status: "active",
  };
  await page.admit(
    "kgi",
    node,
    data,
    scope === "tenant" ? "tenant_kgi" : "node_kgi",
    scope === "tenant" ? "tenant" : node,
  );
  await page.syncRetention([node]);
  return page.done(page.m.didCreateKgi(data.name));
}

/** The KGI as the Report shows it, for a viewer who may decide about it. */
function decidableKgi(
  page: ReportsRequest,
  id: string,
  action: keyof Messages["kgiForbidden"],
): { shown: EvaluatedKgi; record: RecordEntry<KgiData> } {
  const { report, kgis, viewer } = page.state;
  const shown = report.kgis.find((k) => k.id === id);
  const record = kgis.find((k) => k.id === id);
  if (!shown || !record) throw notFound((m) => m.kgiNotFound);
  if (!canAdministerKgi(shown, viewer)) {
    throw forbidden((m) => m.kgiForbidden[action]);
  }
  if (shown.lifecycle === "ended") {
    throw invalid((m) => m.kgiIsEnded);
  }
  return { shown, record };
}

/** An unchanged successor may have left; only a new one must be a member. */
function keptSuccessor(
  page: ReportsRequest,
  form: FormData,
  record: RecordEntry<KgiData>,
): string | null {
  const id = text(form, "successor_id");
  return id && id === record.data.successorId
    ? id
    : successor(form, page.state.people);
}

async function editKgi(
  page: ReportsRequest,
  id: string,
  form: FormData,
): Promise<Response> {
  const { record } = decidableKgi(page, id, "edit");
  requireShownVersion(form, record);
  const measured = await measurementChoice(
    page.client,
    form,
    "kgi",
    record.node,
    record.data,
    record.data.scope,
  );
  const patch = changedOnly(
    {
      ...(text(form, "target")
        ? { target: requiredNumber(form, "target", (m) => m.fTarget) }
        : {}),
      ...(text(form, "pace_threshold")
        ? { paceThreshold: paceThreshold(form, 0) }
        : {}),
      ...(form.has("successor_id")
        ? { successorId: keptSuccessor(page, form, record) }
        : {}),
      ...measured,
      ...carryOver(form, measured, record.data, true),
    },
    record.data as unknown as Record<string, unknown>,
  );
  if (Object.keys(patch).length > 0) {
    await updateRecord(
      page.client,
      requireCollection(page.state, record.node, "kgi"),
      record,
      patch,
    );
  }
  return page.done(page.m.didUpdateKgi(record.data.name));
}

async function endKgi(
  page: ReportsRequest,
  id: string,
  form: FormData,
): Promise<Response> {
  const { record } = decidableKgi(page, id, "end");
  requireShownVersion(form, record);
  await updateRecord(
    page.client,
    requireCollection(page.state, record.node, "kgi"),
    record,
    {
      status: "ended",
      endedAt: page.now.toISOString(),
      endedBy: page.state.viewer.subject,
    },
  );
  return page.done(page.m.didEndKgi(record.data.name));
}

async function takeOverKgi(
  page: ReportsRequest,
  id: string,
  form: FormData,
): Promise<Response> {
  const { shown, record } = decidableKgi(page, id, "takeOver");
  if (shown.lifecycle !== "awaiting_takeover") {
    throw invalid((m) => m.notAwaitingTakeover);
  }
  requireShownVersion(form, record);
  await updateRecord(
    page.client,
    requireCollection(page.state, record.node, "kgi"),
    record,
    { ownerId: page.state.viewer.subject },
  );
  return page.done(page.m.didTakeOver(record.data.name));
}

async function certifyKgi(
  page: ReportsRequest,
  id: string,
  form: FormData,
): Promise<Response> {
  const { record } = decidableKgi(page, id, "certify");
  requireShownVersion(form, record);
  await insertRecord(
    page.client,
    requireCollection(page.state, record.node, "certification"),
    {
      targetKind: "kgi",
      kgiId: record.id,
      certifiedVersion: record.version,
      certifiedAt: page.now.toISOString(),
    },
  );
  return page.done(page.m.didCertifyKgi(record.data.name, record.version));
}

export function registerKgiRoutes(router: Router<AppDeps>): void {
  router
    .get(
      "/forms/kgi",
      reading((page) => renderKgiCreateDrawer(page.state, page.settings)),
    )
    .get(
      "/forms/kgi/:id",
      reading((page, { params }) =>
        renderKgiEditDrawer(
          decidableKgi(page, params.id, "edit").record,
          page.settings.default_follow_rules.default_pace_threshold_ratio,
          page.state.viewer.locale,
          page.state.people,
        ),
      ),
    )
    .post("/kgis", writing(createKgi))
    .post(
      "/kgis/:id/edit",
      writing((page, form, id) => editKgi(page, id, form)),
    )
    .post(
      "/kgis/:id/end",
      writing((page, form, id) => endKgi(page, id, form)),
    )
    .post(
      "/kgis/:id/takeover",
      writing((page, form, id) => takeOverKgi(page, id, form)),
    )
    .post(
      "/kgis/:id/certify",
      writing((page, form, id) => certifyKgi(page, id, form)),
    );
}
