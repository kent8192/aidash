import type { Json, JsonObject } from "./api/types.ts";

/** The JSON value a person typed; `undefined` when it is not JSON. */
export const parseJson = (text: string): Json | undefined => {
  try {
    return JSON.parse(text) as Json;
  } catch {
    return undefined;
  }
};
export const isJsonObject = (value: unknown): value is JsonObject => {
  return typeof value === "object" && value !== null && !Array.isArray(value);
};
/** The same where only an object will do. */
export const parseJsonObject = (text: string): JsonObject | undefined => {
  const value = parseJson(text);
  return isJsonObject(value) ? value : undefined;
};
export const prettyJson = (value: Json): string => {
  return JSON.stringify(value, null, 2);
};
