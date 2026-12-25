/**
 * HTMX response and out-of-band (OOB) swap helpers for Tenant Apps.
 */

import { escapeHtml, html, joinHtml, type SafeHtml } from "./html.ts";

export type HtmxTriggerPayload = string | Record<string, unknown>;

export interface HtmxResponseOptions {
  status?: number;
  /** Emits `HX-Trigger` header (event name or JSON event map). */
  trigger?: HtmxTriggerPayload;
  /** Emits `HX-Trigger-After-Swap` header. */
  triggerAfterSwap?: HtmxTriggerPayload;
  /** Emits `HX-Retarget` header to redirect swap target on error/fallback. */
  retarget?: string;
  /** Emits `HX-Reswap` header (e.g. `innerHTML`, `none`). */
  reswap?: string;
  /** Appends out-of-band swap fragments after the primary body. */
  oob?: readonly SafeHtml[];
  /** Additional response headers. */
  headers?: Record<string, string>;
}

const DEFAULT_HTML_HEADERS: Record<string, string> = {
  "content-type": "text/html; charset=utf-8",
  "cache-control": "private, no-store",
  "x-content-type-options": "nosniff",
};

function encodeTrigger(payload: HtmxTriggerPayload): string {
  return typeof payload === "string" ? payload : JSON.stringify(payload);
}

/**
 * Serve `static/index.html`, the document that loads the scripts and then asks
 * for `/view`. `/` must answer with it: the gateway serves only files by name.
 * `edit` changes the document first, for example to start on a later page.
 */
export async function documentResponse(
  edit: (shell: string) => string = (shell) => shell,
): Promise<Response> {
  const shell = await Deno.readTextFile(
    new URL("../static/index.html", import.meta.url),
  );
  return new Response(edit(shell), { headers: { ...DEFAULT_HTML_HEADERS } });
}

/** Whether the browser itself opens this URL as a page, rather than htmx. */
export function opensPage(request: Request): boolean {
  return (
    request.headers.get("hx-request") === null &&
    (request.headers.get("accept") ?? "").includes("text/html")
  );
}

/**
 * Build a standard HTML fragment response (`no-store`).
 */
export function htmlResponse(
  body: SafeHtml,
  status = 200,
  extraHeaders?: Record<string, string>,
): Response {
  return new Response(body.toString(), {
    status,
    headers: {
      ...DEFAULT_HTML_HEADERS,
      ...(extraHeaders ?? {}),
    },
  });
}

/**
 * Build an HTMX-aware HTML response supporting `HX-Trigger`, `HX-Retarget`,
 * `HX-Reswap`, and out-of-band swap fragments.
 */
export function htmxResponse(
  body: SafeHtml,
  options: HtmxResponseOptions = {},
): Response {
  const headers: Record<string, string> = {
    ...DEFAULT_HTML_HEADERS,
    ...(options.headers ?? {}),
  };
  if (options.trigger !== undefined) {
    headers["hx-trigger"] = encodeTrigger(options.trigger);
  }
  if (options.triggerAfterSwap !== undefined) {
    headers["hx-trigger-after-swap"] = encodeTrigger(options.triggerAfterSwap);
  }
  if (options.retarget) {
    headers["hx-retarget"] = options.retarget;
  }
  if (options.reswap) {
    headers["hx-reswap"] = options.reswap;
  }
  const fullBody =
    options.oob && options.oob.length > 0
      ? joinHtml([body, ...options.oob])
      : body;
  return new Response(fullBody.toString(), {
    status: options.status ?? 200,
    headers,
  });
}

/**
 * Wrap a fragment in an `hx-swap-oob` container targeting `elementId`.
 */
export function oobSwap(
  elementId: string,
  content: SafeHtml,
  swapMode: "innerHTML" | "outerHTML" | "beforeend" = "innerHTML",
): SafeHtml {
  const id = elementId.replace(/^#/, "");
  return html`<div id="${id}" hx-swap-oob="${swapMode}">${content}</div>`;
}

/**
 * Emit an OOB fragment that clears a slot (for example `#drawer-slot` after a
 * successful form submission).
 */
export function clearSlot(elementId: string): SafeHtml {
  const id = elementId.replace(/^#/, "");
  return html`<div id="${id}" hx-swap-oob="innerHTML"></div>`;
}

/**
 * Render an inline error alert suitable for HTMX responses.
 */
export function htmxErrorAlert(
  message: string,
  status = 422,
  options: Omit<HtmxResponseOptions, "status"> = {},
): Response {
  const body = html`<div class="app-alert app-alert-error" role="alert">
    ${message}
  </div>`;
  return htmxResponse(body, { ...options, status });
}

/**
 * Detect whether the incoming request originated from HTMX.
 */
export function isHtmxRequest(request: Request): boolean {
  return request.headers.get("hx-request") === "true";
}

/**
 * Encode a path segment safely for HTMX `hx-get` / `hx-post` attributes.
 */
export function encodePathSegment(segment: string): string {
  return escapeHtml(encodeURIComponent(segment));
}
