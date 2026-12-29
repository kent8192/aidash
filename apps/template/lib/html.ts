/**
 * Safe HTML tagged template utilities for Deno + HTMX Tenant Apps.
 *
 * Every interpolated value in `html`...`` is HTML-escaped automatically unless
 * it is already a `SafeHtml` instance (produced by `html`, `raw`, `joinHtml`,
 * or `when`). This prevents accidental XSS from forgotten manual escaping.
 */

const HTML_ESCAPE_MAP: Record<string, string> = {
  "&": "&amp;",
  "<": "&lt;",
  ">": "&gt;",
  '"': "&quot;",
  "'": "&#39;",
};

export function escapeHtml(value: unknown): string {
  if (value === null || value === undefined) return "";
  return String(value).replace(/[&<>"']/g, (ch) => HTML_ESCAPE_MAP[ch] ?? ch);
}

/**
 * Branded wrapper for trusted HTML fragments produced by `html` or `raw`.
 */
export class SafeHtml {
  readonly #content: string;

  constructor(content: string) {
    this.#content = content;
  }

  toString(): string {
    return this.#content;
  }

  get isEmpty(): boolean {
    return this.#content.length === 0;
  }
}

export type HtmlValue =
  | SafeHtml
  | string
  | number
  | boolean
  | null
  | undefined
  | readonly HtmlValue[];

/**
 * Mark an already-escaped or static HTML string as safe. Use sparingly and
 * never pass untrusted user input directly to `raw()`.
 */
export function raw(content: string): SafeHtml {
  return new SafeHtml(content);
}

function renderValue(value: HtmlValue): string {
  if (value === null || value === undefined || value === false) return "";
  if (value instanceof SafeHtml) return value.toString();
  if (Array.isArray(value)) {
    return value.map((item) => renderValue(item as HtmlValue)).join("");
  }
  return escapeHtml(value);
}

/**
 * Auto-escaping HTML tagged template literal.
 */
export function html(
  strings: TemplateStringsArray,
  ...values: HtmlValue[]
): SafeHtml {
  let out = strings[0] ?? "";
  for (let i = 0; i < values.length; i++) {
    out += renderValue(values[i]);
    out += strings[i + 1] ?? "";
  }
  return new SafeHtml(out);
}

/**
 * Join multiple `HtmlValue` items with an optional safe separator.
 */
export function joinHtml(
  items: readonly HtmlValue[],
  separator: SafeHtml | string = "",
): SafeHtml {
  const sep =
    separator instanceof SafeHtml
      ? separator.toString()
      : escapeHtml(separator);
  return new SafeHtml(items.map((item) => renderValue(item)).join(sep));
}

/**
 * Conditionally render an HTML fragment when `condition` is truthy.
 */
export function when(
  condition: unknown,
  fragment: SafeHtml | (() => SafeHtml),
): SafeHtml {
  if (!condition) return new SafeHtml("");
  return typeof fragment === "function" ? fragment() : fragment;
}

const VALID_ATTR_NAME = /^[a-zA-Z_:][a-zA-Z0-9_.:-]*$/;

/**
 * Render an attribute map safely. `false`, `null`, and `undefined` omit the
 * attribute; `true` renders a boolean attribute.
 */
export function attrs(
  map: Record<string, string | number | boolean | null | undefined>,
): SafeHtml {
  const parts: string[] = [];
  for (const [key, value] of Object.entries(map)) {
    if (value === null || value === undefined || value === false) continue;
    if (!VALID_ATTR_NAME.test(key)) {
      throw new Error(`Unsafe HTML attribute name: "${key}"`);
    }
    if (value === true) {
      parts.push(key);
    } else {
      parts.push(`${key}="${escapeHtml(value)}"`);
    }
  }
  return new SafeHtml(parts.length > 0 ? ` ${parts.join(" ")}` : "");
}
