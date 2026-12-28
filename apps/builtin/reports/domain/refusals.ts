/** Refusals of this app's own, worded in the reader's language. */

import { AppApiError } from "../lib/app_api.ts";
import { status } from "../views/components.ts";
import { type Messages, messages } from "./i18n.ts";

/** Wording that waits until the viewer's language is known. */
export type Say = (m: Messages) => string;

/** A refusal of this app's own, worded when it is shown. */
export class Refusal extends AppApiError {
  constructor(
    readonly say: Say,
    code: string,
    status: number,
  ) {
    super(say(messages("en")), code, status);
  }
}

export const invalid = (say: Say) => new Refusal(say, "INVALID", 422);
export const forbidden = (say: Say) => new Refusal(say, "FORBIDDEN", 403);
export const notFound = (say: Say) => new Refusal(say, "NOT_FOUND", 404);
export const conflict = (say: Say) => new Refusal(say, "VERSION_CONFLICT", 409);

export function wordError(err: AppApiError, m: Messages): string {
  return err instanceof Refusal
    ? err.say(m)
    : m.apiRefused(err.code, err.message);
}
