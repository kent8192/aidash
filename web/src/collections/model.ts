import { detailOf, statusOf } from "../api/errors.ts";
import type {
  CollectionRecord,
  CollectionRule,
  Json,
  JsonObject,
  RuleViolation,
} from "../api/types.ts";
import { isJsonObject } from "../json.ts";

/** What a Collection's name may look like, as a pattern for its field. */
export const SLUG_PATTERN = "[a-z][a-z0-9_\\-]{0,127}";

/** Structural equality of JSON values, whatever order their keys come in. */
const same = (left: Json | undefined, right: Json | undefined): boolean => {
  if (left === right) return true;
  if (Array.isArray(left) || Array.isArray(right))
    return (
      Array.isArray(left) &&
      Array.isArray(right) &&
      left.length === right.length &&
      left.every((value, index) => same(value, right[index]))
    );
  if (!isJsonObject(left) || !isJsonObject(right)) return false;
  const keys = Object.keys(left);
  return (
    keys.length === Object.keys(right).length &&
    keys.every((key) => key in right && same(left[key], right[key]))
  );
};
/**
 * The RFC 7396 merge patch that turns `before` into `after`. A removed field
 * becomes `null`, so a patch can never store `null` itself.
 */
export const mergePatch = (
  before: JsonObject,
  after: JsonObject,
): JsonObject => {
  const patch: JsonObject = {};
  for (const key of Object.keys(before)) if (!(key in after)) patch[key] = null;
  for (const [key, value] of Object.entries(after)) {
    const previous = before[key];
    if (same(previous, value)) continue;
    patch[key] =
      isJsonObject(previous) && isJsonObject(value)
        ? mergePatch(previous, value)
        : value;
  }
  return patch;
};
export const applyPatch = (
  target: JsonObject,
  patch: JsonObject,
): JsonObject => {
  const result = { ...target };
  for (const [key, value] of Object.entries(patch)) {
    if (value === null) delete result[key];
    else if (isJsonObject(value)) {
      const nested = result[key];
      result[key] = applyPatch(isJsonObject(nested) ? nested : {}, value);
    } else result[key] = value;
  }
  return result;
};
/** Column order of a Record table: fields with Rules first, then the rest. */
export const recordFields = (
  rules: Pick<CollectionRule, "field_path">[],
  rows: JsonObject[],
  limit: number,
): string[] => {
  return [
    ...new Set([
      ...rules.map((rule) => rule.field_path.split(".")[0]),
      ...rows.flatMap((row) => Object.keys(row)),
    ]),
  ].slice(0, limit);
};
/** One value as a table cell shows it. */
export const cellText = (value: Json | undefined): string => {
  if (value === undefined || value === null) return "";
  return typeof value === "string" ? value : JSON.stringify(value);
};
/** Records that hold every word of `query` somewhere in their data. */
export const findRecords = (
  records: CollectionRecord[],
  query: string,
): CollectionRecord[] => {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  return records.filter((record) => {
    const text = JSON.stringify(record.data).toLowerCase();
    return words.every((word) => text.includes(word));
  });
};

/** What a Rule refused about a Record that was sent. */
export const violationsOf = (error: unknown): RuleViolation[] => {
  const { violations } = detailOf(error);
  return Array.isArray(violations) ? (violations as RuleViolation[]) : [];
};
/**
 * Whether a save lost to an earlier one. A value that must be unique is
 * refused with the same status, but then no other version is named.
 */
export const lostToNewerVersion = (error: unknown): boolean => {
  return statusOf(error) === 409 && "current_version" in detailOf(error);
};
