/** Values a person records by hand. */

import { insertRecord } from "../api/records.ts";
import { requiredNumber, text } from "../domain/forms.ts";
import { invalid } from "../domain/refusals.ts";
import type { Router } from "../lib/router.ts";
import { renderMeasurementDrawer } from "../views/drawers.ts";
import type { AppDeps } from "./deps.ts";
import {
  reading,
  type ReportsRequest,
  requireCollection,
  writing,
} from "./request.ts";

async function recordMeasurement(
  page: ReportsRequest,
  form: FormData,
): Promise<Response> {
  const ref = text(form, "indicator_ref");
  const { report } = page.state;
  const indicator = [
    ...report.kgis.filter((k) => k.lifecycle !== "ended"),
    ...report.certifiedKpis,
    ...report.uncertifiedKpis,
  ].find((i) => `${i.node}|${i.id}` === ref);
  if (!indicator) {
    throw invalid((m) => m.indicatorUnknown);
  }
  const value = requiredNumber(form, "value", (m) => m.fNumber);
  await insertRecord(
    page.client,
    requireCollection(page.state, indicator.node, "measurement"),
    {
      indicatorId: indicator.id,
      value,
      unit: indicator.unit,
      status: "ok",
      measuredAt: page.now.toISOString(),
      sourceKind: "manual",
    },
  );
  await page.syncRetention([indicator.node]);
  return page.done(
    page.m.didMeasure(String(value), indicator.unit, indicator.name),
  );
}

export function registerMeasurementRoutes(router: Router<AppDeps>): void {
  router
    .get(
      "/forms/measurement",
      reading((page) => renderMeasurementDrawer(page.state)),
    )
    .post("/measurements", writing(recordMeasurement));
}
