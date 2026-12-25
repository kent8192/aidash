/** How the person chose to measure an indicator. */

import type { AppApi } from "../api/client.ts";
import { findScriptTool } from "../api/placement.ts";
import { readsEveryTask } from "../api/kinds.ts";
import { choice, text } from "../domain/forms.ts";
import {
  MEASUREMENT_METHODS,
  type MeasurementMethod,
} from "../domain/logic.ts";
import { BUNDLED_MEASUREMENT_TOOL } from "../domain/measurement.ts";
import { invalid } from "../domain/refusals.ts";

interface MeasurementChoice {
  measurementMethod: MeasurementMethod;
  scriptToolVersion: string | null;
  marketplaceVersion: string | null;
}

/** Checks that `pin` names an exact Script tool version this Node can see. */
async function requireScriptTool(
  client: AppApi,
  node: string,
  pin: string,
): Promise<{ bundledApp: string | null }> {
  const at = pin.lastIndexOf("@");
  if (at <= 0 || at === pin.length - 1) {
    throw invalid((m) => m.scriptPin(pin));
  }
  const tool = await findScriptTool(
    client,
    node,
    pin.slice(0, at),
    pin.slice(at + 1),
  );
  if (!tool) throw invalid((m) => m.scriptNotFound(pin, node));
  return tool;
}

/** How an indicator is measured, with the exact version that measures it. */
export async function measurementChoice(
  client: AppApi,
  form: FormData,
  kind: "kgi" | "kpi",
  node: string,
  current: Partial<MeasurementChoice> | null,
  scope: "node" | "tenant" = "node",
): Promise<MeasurementChoice> {
  const measurementMethod = choice(
    form,
    "measurement_method",
    (m) => m.fMethod,
    MEASUREMENT_METHODS,
    current?.measurementMethod ?? "certified_script",
  );
  if (kind === "kgi" && measurementMethod === "self_reported") {
    throw invalid((m) => m.modelNeverKgi);
  }
  let scriptToolVersion: string | null = null;
  let marketplaceVersion: string | null = null;
  if (measurementMethod === "aidash_records") {
    scriptToolVersion = BUNDLED_MEASUREMENT_TOOL;
  } else if (measurementMethod === "certified_script") {
    scriptToolVersion =
      text(form, "script_tool_version") ||
      current?.scriptToolVersion ||
      BUNDLED_MEASUREMENT_TOOL;
  } else if (measurementMethod === "marketplace_measurement") {
    marketplaceVersion =
      text(form, "marketplace_version") || current?.marketplaceVersion || null;
    if (!marketplaceVersion) {
      throw invalid((m) => m.marketplacePin);
    }
  }
  if (
    scriptToolVersion &&
    scriptToolVersion !== (current?.scriptToolVersion ?? null)
  ) {
    await requireScriptTool(client, node, scriptToolVersion);
    // The tool counts with this person's rights, so it would fail every day.
    if (
      scope === "tenant" &&
      scriptToolVersion === BUNDLED_MEASUREMENT_TOOL &&
      !(await readsEveryTask(client))
    ) {
      throw invalid((m) => m.throughputNeedsAll);
    }
  }
  if (
    marketplaceVersion &&
    marketplaceVersion !== (current?.marketplaceVersion ?? null)
  ) {
    const pin = marketplaceVersion;
    const tool = await requireScriptTool(client, node, pin);
    if (tool.bundledApp !== null) {
      throw invalid((m) => m.notMarketplace(pin));
    }
  }
  return { measurementMethod, scriptToolVersion, marketplaceVersion };
}

/**
 * Carry-over keeps a Certification across one Marketplace version change, on an
 * administrator's word. It is written with every version change, so an earlier
 * yes never covers a later version.
 */
export function carryOver(
  form: FormData,
  next: MeasurementChoice,
  current: Partial<MeasurementChoice>,
  canCertify: boolean,
): { marketplaceCarryOver?: boolean } {
  if (next.marketplaceVersion === (current.marketplaceVersion ?? null)) {
    return {};
  }
  return {
    marketplaceCarryOver: canCertify && text(form, "carry_over") === "true",
  };
}
