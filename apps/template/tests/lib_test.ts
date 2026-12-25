import { AppApiClient, AppApiError, sanitizeMessage } from "../lib/app_api.ts";
import { FormParser } from "../lib/forms.ts";
import {
  formatDelta,
  formatDuration,
  formatInTimeZone,
  formatNumber,
} from "../lib/format.ts";
import { attrs, escapeHtml, html, joinHtml, raw, when } from "../lib/html.ts";
import { clearSlot, htmxResponse, oobSwap } from "../lib/htmx.ts";
import { Router } from "../lib/router.ts";

function assert(
  condition: unknown,
  msg = "assertion failed",
): asserts condition {
  if (!condition) throw new Error(msg);
}

function assertEquals<T>(actual: T, expected: T, msg = ""): void {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) {
    throw new Error(`${msg ? `${msg}: ` : ""}expected ${e}, got ${a}`);
  }
}

Deno.test("app.json declares the effects its queries need", async () => {
  const read = (name: string) =>
    Deno.readTextFile(new URL(`../${name}`, import.meta.url));
  const { declared_effects } = JSON.parse(await read("app.json"));
  const queries = await read("api/queries.ts");
  const needs: Record<string, RegExp> = {
    "records:read": /^ {4}records\(/m,
    "records:write": /^ {4}(insert|update|delete|restore)Record\(/m,
    "aidash:settings": /^ {4}settings \{/m,
  };
  for (const [effect, query] of Object.entries(needs)) {
    assertEquals(
      declared_effects.includes(effect),
      query.test(queries),
      effect,
    );
  }
});

Deno.test(
  "html tagged template auto-escapes untrusted values and preserves SafeHtml",
  () => {
    const untrusted = `<script>alert("xss")</script>`;
    const nested = html`<strong>${"a & b"}</strong>`;
    const rendered =
      html`<div${attrs({ "data-id": 'x"1', disabled: true, hidden: false })}>
    ${untrusted}
    ${nested}
    ${when(true, html`<span>shown</span>`)}
    ${when(false, html`<span>hidden</span>`)}
    ${joinHtml(["<one>", raw("<em>two</em>")], ", ")}
  </div>`.toString();

    assert(!rendered.includes("<script>"), "raw script tag must be escaped");
    assert(
      rendered.includes("&lt;script&gt;alert(&quot;xss&quot;)&lt;/script&gt;"),
    );
    assert(rendered.includes("<strong>a &amp; b</strong>"));
    assert(rendered.includes('data-id="x&quot;1" disabled'));
    assert(!rendered.includes("hidden"));
    assert(rendered.includes("&lt;one&gt;, <em>two</em>"));
    assertEquals(escapeHtml(null), "");
  },
);

Deno.test(
  "Router matches URLPattern params, enforces viewer token, and returns 405/404",
  async () => {
    const router = new Router<{ label: string }>();
    router.get("/items/:id", ({ params, deps }) =>
      htmxResponse(html`<p>${deps.label}:${params.id}</p>`, {
        trigger: "item-loaded",
        oob: [
          clearSlot("drawer-slot"),
          oobSwap("banner", html`<span>ok</span>`),
        ],
      }),
    );

    // Missing viewer token -> 401
    const unauth = await router.handle(
      new Request("http://app.local/items/a%20b"),
      { label: "demo" },
    );
    assertEquals(unauth.status, 401);

    // Valid GET -> 200 with decoded params, HX-Trigger, and OOB slots
    const ok = await router.handle(
      new Request("http://app.local/items/a%20b", {
        headers: { "x-aidash-viewer-token": "secret-tok" },
      }),
      { label: "demo" },
    );
    assertEquals(ok.status, 200);
    assertEquals(ok.headers.get("hx-trigger"), "item-loaded");
    const okBody = await ok.text();
    assert(okBody.includes("<p>demo:a b</p>"));
    assert(okBody.includes('id="drawer-slot" hx-swap-oob="innerHTML"'));
    assert(
      okBody.includes('id="banner" hx-swap-oob="innerHTML"><span>ok</span>'),
    );

    // Wrong method -> 405 with Allow header
    const wrongMethod = await router.handle(
      new Request("http://app.local/items/a", {
        method: "POST",
        headers: { "x-aidash-viewer-token": "secret-tok" },
      }),
      { label: "demo" },
    );
    assertEquals(wrongMethod.status, 405);
    assertEquals(wrongMethod.headers.get("allow"), "GET");

    // Unknown route -> 404
    const notFound = await router.handle(
      new Request("http://app.local/unknown", {
        headers: { "x-aidash-viewer-token": "secret-tok" },
      }),
      { label: "demo" },
    );
    assertEquals(notFound.status, 404);
  },
);

Deno.test(
  "AppApiClient redacts viewer tokens and maps GraphQL error codes",
  async () => {
    assertEquals(
      sanitizeMessage("failed for token-123 in call", "token-123"),
      "failed for [redacted] in call",
    );

    const client = new AppApiClient({
      apiUrl: "http://api.aidash.internal",
      fetch: () =>
        Promise.resolve(
          Response.json({
            errors: [
              {
                message: "Denied for secret-xyz",
                extensions: { code: "FORBIDDEN" },
              },
            ],
          }),
        ),
    });

    let caught: AppApiError | null = null;
    try {
      await client.graphql("secret-xyz", "query { test }");
    } catch (err) {
      caught = err as AppApiError;
    }
    assert(caught instanceof AppApiError);
    assertEquals(caught.status, 403);
    assert(!caught.message.includes("secret-xyz"));
    assert(caught.message.includes("[redacted]"));
  },
);

Deno.test(
  "FormParser validates required strings, bounded numbers, and enums",
  () => {
    const fd = new FormData();
    fd.set("title", "  Ship template  ");
    fd.set("count", "5");
    fd.set("mode", "done");
    fd.set("pinned", "on");

    const form = new FormParser(fd);
    assertEquals(form.requiredString("title"), "Ship template");
    assertEquals(
      form.requiredNumber("count", "Count", { min: 1, integer: true }),
      5,
    );
    assertEquals(form.oneOf("mode", ["open", "done"] as const), "done");
    assertEquals(form.booleanFlag("pinned"), true);

    let errStatus = 0;
    try {
      form.requiredString("missing", "Missing");
    } catch (err) {
      errStatus = (err as AppApiError).status;
    }
    assertEquals(errStatus, 422);
  },
);

Deno.test(
  "format utilities handle time zones, numbers, deltas, and durations",
  () => {
    assert(
      formatInTimeZone("2026-12-16T12:00:00Z", "Asia/Tokyo", "en").includes(
        "2026",
      ),
    );
    assertEquals(formatNumber(12.345), "12.35");
    assertEquals(formatDelta(4), "+4");
    assertEquals(formatDuration(5400), "1h 30m");
  },
);

Deno.test(
  "a control opens a dashboard page through the gateway's bridge",
  async () => {
    const script = await Deno.readTextFile(
      new URL("../static/app.js", import.meta.url),
    );
    const attributes: Record<string, string> = {
      "data-open-target": "duty_template",
      "data-open-id": "weekly",
      "data-open-param-node": "sales",
    };
    const trigger = {
      attributes: Object.entries(attributes).map(([name, value]) => ({
        name,
        value,
      })),
      getAttribute: (name: string) => attributes[name],
    };
    const click = async (embedded: boolean) => {
      const opened: unknown[] = [];
      let prevented = false;
      // deno-lint-ignore no-explicit-any
      const handlers: Record<string, (event: any) => void> = {};
      // deno-lint-ignore no-explicit-any
      const page: any = {
        aidashBridge: { open: (...asked: unknown[]) => opened.push(asked) },
      };
      page.parent = embedded ? {} : page;
      new Function("window", "document", script)(page, {
        // The dashboard's frame sends no referrer.
        referrer: "",
        // deno-lint-ignore no-explicit-any
        addEventListener: (name: string, run: (event: any) => void) =>
          (handlers[name] = run),
      });
      await handlers.click({
        target: {
          closest: (selector: string) =>
            selector === "[data-open-target]" ? trigger : null,
        },
        preventDefault: () => (prevented = true),
      });
      return { opened, prevented };
    };
    assertEquals(await click(true), {
      opened: [["duty_template", "weekly", { node: "sales" }]],
      prevented: true,
    });
    assertEquals(await click(false), { opened: [], prevented: false });
  },
);
