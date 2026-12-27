/**
 * Typed FormData parsing and validation helpers for HTMX form submissions.
 *
 * Validation failures throw `AppApiError(..., "VALIDATION_ERROR", 422)` so
 * `Router` renders them consistently with HTTP 422.
 */

import { AppApiError } from "./app_api.ts";

export interface NumberFieldOptions {
  min?: number;
  max?: number;
  integer?: boolean;
}

export class FormParser {
  readonly #form: FormData;

  constructor(form: FormData) {
    this.#form = form;
  }

  static async fromRequest(request: Request): Promise<FormParser> {
    try {
      return new FormParser(await request.formData());
    } catch {
      throw new AppApiError(
        "Invalid form submission payload.",
        "VALIDATION_ERROR",
        422,
      );
    }
  }

  optionalString(field: string, maxLength = 4096): string | null {
    const raw = this.#form.get(field);
    if (typeof raw !== "string") return null;
    const trimmed = raw.trim();
    if (!trimmed) return null;
    if (trimmed.length > maxLength) {
      throw new AppApiError(
        `${field} must be at most ${maxLength} characters.`,
        "VALIDATION_ERROR",
        422,
      );
    }
    return trimmed;
  }

  requiredString(field: string, label = field, maxLength = 4096): string {
    const value = this.optionalString(field, maxLength);
    if (value === null) {
      throw new AppApiError(`${label} is required.`, "VALIDATION_ERROR", 422);
    }
    return value;
  }

  optionalNumber(
    field: string,
    label = field,
    options: NumberFieldOptions = {},
  ): number | null {
    const text = this.optionalString(field, 64);
    if (text === null) return null;
    const parsed = Number(text);
    if (!Number.isFinite(parsed)) {
      throw new AppApiError(
        `${label} must be a valid number.`,
        "VALIDATION_ERROR",
        422,
      );
    }
    if (options.integer && !Number.isInteger(parsed)) {
      throw new AppApiError(
        `${label} must be an integer.`,
        "VALIDATION_ERROR",
        422,
      );
    }
    if (options.min !== undefined && parsed < options.min) {
      throw new AppApiError(
        `${label} must be at least ${options.min}.`,
        "VALIDATION_ERROR",
        422,
      );
    }
    if (options.max !== undefined && parsed > options.max) {
      throw new AppApiError(
        `${label} must be at most ${options.max}.`,
        "VALIDATION_ERROR",
        422,
      );
    }
    return parsed;
  }

  requiredNumber(
    field: string,
    label = field,
    options: NumberFieldOptions = {},
  ): number {
    const value = this.optionalNumber(field, label, options);
    if (value === null) {
      throw new AppApiError(`${label} is required.`, "VALIDATION_ERROR", 422);
    }
    return value;
  }

  oneOf<T extends string>(
    field: string,
    allowed: readonly T[],
    fallback?: T,
    label = field,
  ): T {
    const value = this.optionalString(field, 128);
    if (value === null) {
      if (fallback !== undefined) return fallback;
      throw new AppApiError(`${label} is required.`, "VALIDATION_ERROR", 422);
    }
    if ((allowed as readonly string[]).includes(value)) {
      return value as T;
    }
    throw new AppApiError(
      `${label} must be one of: ${allowed.join(", ")}.`,
      "VALIDATION_ERROR",
      422,
    );
  }

  booleanFlag(field: string): boolean {
    const raw = this.#form.get(field);
    if (typeof raw !== "string") return false;
    const normalized = raw.trim().toLowerCase();
    return normalized === "true" || normalized === "1" || normalized === "on";
  }

  allStrings(field: string): string[] {
    return this.#form
      .getAll(field)
      .filter((v): v is string => typeof v === "string")
      .map((v) => v.trim())
      .filter((v) => v.length > 0);
  }
}
