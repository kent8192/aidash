/** KPIs: a Duty's own measures, each serving one KGI. */

import { insertRecord, updateRecord } from "../api/records.ts";
import {
  changedOnly,
  meaning,
  requiredNumber,
  requiredText,
  requireShownVersion,
  text,
  timeZone,
} from "../domain/forms.ts";
import type { KpiData, RecordEntry } from "../domain/logic.ts";
import { forbidden, invalid, notFound } from "../domain/refusals.ts";
import {
  administers,
  effectiveTimeZone,
  servableKgis,
} from "../domain/viewer.ts";
import type { Router } from "../lib/router.ts";
import {
  renderKpiCreateDrawer,
  renderKpiEditDrawer,
} from "../views/drawers.ts";
import type { AppDeps } from "./deps.ts";
import { carryOver, measurementChoice } from "./measurement_choice.ts";
import {
  reading,
  type ReportsRequest,
  requireCollection,
  writing,
} from "./request.ts";

function requireServableKgi(
  page: ReportsRequest,
  id: string,
  node: string,
): void {
  if (!servableKgis(page.state.report.kgis, node).some((k) => k.id === id)) {
    throw invalid((m) => m.kgiNotServable(node));
  }
}

async function createKpi(
  page: ReportsRequest,
  form: FormData,
): Promise<Response> {
  const dutyId = requiredText(form, "duty_id", (m) => m.fDuty);
  const kgiId = requiredText(form, "kgi_id", (m) => m.fServedKgi);
  const duty = page.state.duties.find((d) => d.id === dutyId);
  if (!duty) throw invalid((m) => m.dutyOutside);
  requireServableKgi(page, kgiId, duty.node);
  requireCollection(page.state, duty.node, "kpi");
  const data: KpiData = {
    name: requiredText(form, "name", (m) => m.fKpiName),
    ...meaning(form),
    target: requiredNumber(form, "target", (m) => m.fTarget),
    timeZone: timeZone(form, effectiveTimeZone(page.state.viewer)),
    ...(await measurementChoice(page.client, form, "kpi", duty.node, null)),
    kgiId,
    dutyId,
    status: "active",
  };
  await page.admit("kpi", duty.node, data, "duty_kpi", dutyId);
  return page.done(page.m.didCreateKpi(data.name));
}

function shownKpi(page: ReportsRequest, id: string): RecordEntry<KpiData> {
  const { report, kpis } = page.state;
  const shown = [...report.certifiedKpis, ...report.uncertifiedKpis].some(
    (k) => k.id === id,
  );
  const record = kpis.find((k) => k.id === id);
  if (!shown || !record) throw notFound((m) => m.kpiNotFound);
  return record;
}

async function editKpi(
  page: ReportsRequest,
  id: string,
  form: FormData,
): Promise<Response> {
  const record = shownKpi(page, id);
  requireShownVersion(form, record);
  const kgiId = text(form, "kgi_id") || record.data.kgiId;
  if (kgiId !== record.data.kgiId) {
    requireServableKgi(page, kgiId, record.node);
  }
  const measured = await measurementChoice(
    page.client,
    form,
    "kpi",
    record.node,
    record.data,
  );
  const patch = changedOnly(
    {
      ...(text(form, "target")
        ? { target: requiredNumber(form, "target", (m) => m.fTarget) }
        : {}),
      ...meaning(form, record.data),
      kgiId,
      ...measured,
      ...carryOver(
        form,
        measured,
        record.data,
        administers(page.state.viewer, record.node),
      ),
    },
    record.data as unknown as Record<string, unknown>,
  );
  if (Object.keys(patch).length > 0) {
    await updateRecord(
      page.client,
      requireCollection(page.state, record.node, "kpi"),
      record,
      patch,
    );
  }
  return page.done(page.m.didUpdateKpi(record.data.name));
}

async function certifyKpi(
  page: ReportsRequest,
  id: string,
  form: FormData,
): Promise<Response> {
  const record = shownKpi(page, id);
  if (!administers(page.state.viewer, record.node)) {
    throw forbidden((m) => m.kpiCertifyForbidden);
  }
  requireShownVersion(form, record);
  await insertRecord(
    page.client,
    requireCollection(page.state, record.node, "certification"),
    {
      targetKind: "kpi",
      kpiId: record.id,
      certifiedVersion: record.version,
      certifiedAt: page.now.toISOString(),
    },
  );
  return page.done(page.m.didCertifyKpi(record.data.name, record.version));
}

export function registerKpiRoutes(router: Router<AppDeps>): void {
  router
    .get(
      "/forms/kpi",
      reading((page, { url }) =>
        renderKpiCreateDrawer(
          page.state,
          page.settings,
          url.searchParams.get("duty_id"),
        ),
      ),
    )
    .get(
      "/forms/kpi/:id",
      reading((page, { params }) =>
        renderKpiEditDrawer(page.state, shownKpi(page, params.id)),
      ),
    )
    .post("/kpis", writing(createKpi))
    .post(
      "/kpis/:id/edit",
      writing((page, form, id) => editKpi(page, id, form)),
    )
    .post(
      "/kpis/:id/certify",
      writing((page, form, id) => certifyKpi(page, id, form)),
    );
}
