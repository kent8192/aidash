/**
 * What a form or JSON request asks to store, read by the types the Placement
 * gives its fields.
 */

import { AppApiError } from "../lib/app_api.ts";
import {
  coerceFieldValue,
  EMPTY_COLUMN_SENTINEL,
  isPlainObject,
  parseExpectedVersion,
  setMergePatchPath,
  toPlainJsonObject,
  withoutCarriageReturns,
  type PlacementEnvelope,
  type ValueType,
} from "./model.ts";

/** A request body: exactly one of the two is set. */
export interface Submission {
  json?: Record<string, unknown>;
  form?: FormData;
}

export async function parseSubmission(request: Request): Promise<Submission> {
  const ct = (request.headers.get("content-type") || "").toLowerCase();
  if (ct.includes("application/json")) {
    let parsed: unknown;
    try {
      parsed = await request.json();
    } catch {
      throw new AppApiError("Invalid JSON request body.", "INVALID", 400);
    }
    if (!isPlainObject(parsed)) {
      throw new AppApiError(
        "JSON request body must be an object.",
        "INVALID",
        400,
      );
    }
    return { json: parsed };
  }
  try {
    return { form: await request.formData() };
  } catch {
    throw new AppApiError("Unable to parse form body.", "INVALID", 400);
  }
}

function buildFieldTypeLookup(
  placement: PlacementEnvelope,
): Map<string, ValueType> {
  const map = new Map<string, ValueType>();
  for (const entry of placement.settings.fields ?? []) {
    if (typeof entry !== "string" && entry.value_type) {
      map.set(entry.field, entry.value_type);
    }
  }
  for (const entry of placement.settings.form?.fields ?? []) {
    if (entry.value_type) {
      map.set(entry.field, entry.value_type);
    }
  }
  return map;
}

export function extractPatchFromSubmission(
  placement: PlacementEnvelope,
  submission: Submission,
): { expectedVersion: number; patch: Record<string, unknown> } {
  if (submission.json) {
    const expectedVersion = parseExpectedVersion(
      submission.json.expected_version,
    );
    const rawPatch = submission.json.patch;
    if (!isPlainObject(rawPatch)) {
      throw new AppApiError("JSON 'patch' must be an object.", "INVALID", 400);
    }
    return { expectedVersion, patch: toPlainJsonObject(rawPatch) };
  }

  const form = submission.form!;
  const expectedVersion = parseExpectedVersion(form.get("expected_version"));
  const typeMap = buildFieldTypeLookup(placement);
  let patch: Record<string, unknown> = {};

  const rawPatchJson = form.get("patch_json");
  if (typeof rawPatchJson === "string" && rawPatchJson.trim().length > 0) {
    let parsed: unknown;
    try {
      parsed = JSON.parse(rawPatchJson);
    } catch {
      throw new AppApiError("Invalid Merge Patch JSON.", "INVALID", 400);
    }
    if (!isPlainObject(parsed)) {
      throw new AppApiError(
        "Merge Patch JSON must be an object.",
        "INVALID",
        400,
      );
    }
    patch = toPlainJsonObject(parsed);
  }

  const presentFields = new Set<string>();
  for (const key of form.keys()) {
    if (key.startsWith("f_present:")) {
      presentFields.add(key.slice("f_present:".length));
    }
  }

  for (const fieldPath of presentFields) {
    const entered = form.get(`f:${fieldPath}`);
    const shown = form.get(`o:${fieldPath}`);
    const raw =
      typeof entered === "string" ? withoutCarriageReturns(entered) : null;
    if (
      typeof shown === "string" &&
      (raw ?? "") === withoutCarriageReturns(shown)
    ) {
      continue;
    }
    const inferred = form.get(`t:${fieldPath}`);
    const valueType =
      typeMap.get(fieldPath) ??
      (inferred === "boolean" || inferred === "number" ? inferred : undefined);
    if (valueType === "boolean") {
      setMergePatchPath(patch, fieldPath, raw !== null);
    } else if (raw !== null) {
      setMergePatchPath(
        patch,
        fieldPath,
        coerceFieldValue(raw, valueType, true),
      );
    }
  }

  for (const [key, val] of form.entries()) {
    if (!key.startsWith("f:")) continue;
    const fieldPath = key.slice("f:".length);
    if (presentFields.has(fieldPath) || typeof val !== "string") continue;
    const valueType = typeMap.get(fieldPath);
    setMergePatchPath(patch, fieldPath, coerceFieldValue(val, valueType, true));
  }

  return { expectedVersion, patch: toPlainJsonObject(patch) };
}

export function extractInsertDataFromSubmission(
  placement: PlacementEnvelope,
  submission: Submission,
): Record<string, unknown> {
  if (submission.json) {
    const candidate = isPlainObject(submission.json.data)
      ? submission.json.data
      : submission.json;
    return toPlainJsonObject(candidate);
  }
  const form = submission.form!;
  const data: Record<string, unknown> = {};
  const formFields = placement.settings.form?.fields ?? [];
  const configuredMap = new Map(formFields.map((f) => [f.field, f]));

  if (formFields.length > 0) {
    for (const f of formFields) {
      const raw = form.get(`f:${f.field}`);
      const isCheckbox =
        f.input_type === "checkbox" ||
        (!f.input_type && f.value_type === "boolean");
      if (isCheckbox) {
        const checked = raw !== null;
        if (f.required && !checked) {
          throw new AppApiError(
            `Field '${f.label || f.field}' is required.`,
            "INVALID",
            400,
          );
        }
        setMergePatchPath(data, f.field, checked);
      } else {
        const str = typeof raw === "string" ? raw : "";
        if (f.required && str.trim() === "") {
          throw new AppApiError(
            `Field '${f.label || f.field}' is required.`,
            "INVALID",
            400,
          );
        }
        if (str !== "") {
          setMergePatchPath(
            data,
            f.field,
            coerceFieldValue(str, f.value_type, false),
          );
        }
      }
    }
  } else {
    for (const [key, val] of form.entries()) {
      if (!key.startsWith("f:") || typeof val !== "string" || val === "") {
        continue;
      }
      const fieldPath = key.slice("f:".length);
      const spec = configuredMap.get(fieldPath);
      setMergePatchPath(
        data,
        fieldPath,
        coerceFieldValue(val, spec?.value_type, false),
      );
    }
  }
  return toPlainJsonObject(data);
}

/** The column a card is moved to, `null` for none, and the version it had. */
export function extractMoveFromSubmission(submission: Submission): {
  expectedVersion: number;
  column: string | null;
} {
  const { json, form } = submission;
  const expectedVersion = parseExpectedVersion(
    json ? json.expected_version : form!.get("expected_version"),
  );
  const column = json
    ? (json.column ?? json.value)
    : (form!.get("column") ?? form!.get("value"));
  if (typeof column !== "string") {
    throw new AppApiError("Target column is required.", "INVALID", 400);
  }
  return {
    expectedVersion,
    column: column === EMPTY_COLUMN_SENTINEL || column === "" ? null : column,
  };
}
