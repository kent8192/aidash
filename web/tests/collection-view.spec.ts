import { readFile } from "node:fs/promises";
import { expect, test } from "@playwright/test";
import { createHandler } from "../../apps/builtin/collection-view/server.ts";

/**
 * The built-in Collection View's form in a zone whose clocks change (#1658).
 * The page runs what ships: the handler, the static files and the htmx the page
 * names. Only the App API answers from here.
 */

const ORIGIN = "https://collection-view.aidashusercontent.app";
const STATIC_DIR = new URL(
  "../../apps/builtin/collection-view/static/",
  import.meta.url,
);
const STATIC_FILES: Record<string, [file: string, type: string]> = {
  "/": ["index.html", "text/html"],
  "/board.js": ["board.js", "text/javascript"],
  "/styles.css": ["styles.css", "text/css"],
};

test.use({ timezoneId: "America/New_York" });

test("a form refuses a time the clocks skip and saves the one the person entered", async ({
  page,
}) => {
  const saved: unknown[] = [];
  const handler = createHandler({
    apiUrl: "http://api.test/",
    fetch: async (_input, init) => {
      const { query, variables } = JSON.parse(String(init?.body));
      if (query.includes("placementSettings"))
        return Response.json({
          data: {
            placementSettings: {
              placementId: "p",
              node: "node-a",
              name: "Shifts",
              settings: {
                view: "form",
                collection: "shifts",
                form: { fields: [{ field: "at", value_type: "datetime" }] },
              },
            },
          },
        });
      saved.push(variables.data);
      const stamp = "2026-12-19T00:00:00Z";
      return Response.json({
        data: {
          insertRecord: {
            record: {
              id: `11111111-1111-4111-8111-11111111111${saved.length}`,
              collectionId: "c",
              version: 1,
              data: variables.data,
              createdBy: "u",
              createdAt: stamp,
              updatedBy: "u",
              updatedAt: stamp,
            },
            version: 1,
            changedFields: ["at"],
          },
        },
      });
    },
  });
  await page.route(`${ORIGIN}/**`, async (route) => {
    const request = route.request();
    const { pathname } = new URL(request.url());
    const file = STATIC_FILES[pathname];
    if (file)
      return route.fulfill({
        contentType: file[1],
        body: await readFile(new URL(file[0], STATIC_DIR), "utf8"),
      });
    if (pathname.startsWith("/_aidash/"))
      return route.fulfill({
        status: pathname === "/_aidash/events" ? 204 : 200,
        contentType: pathname.endsWith(".css") ? "text/css" : "text/javascript",
        body: "",
      });
    const response = await handler(
      new Request(request.url(), {
        method: request.method(),
        headers: {
          "content-type":
            request.headers()["content-type"] ??
            "application/x-www-form-urlencoded",
          "x-aidash-viewer-token": "viewer",
        },
        body: request.method() === "POST" ? (request.postData() ?? "") : null,
      }),
    );
    return route.fulfill({
      status: response.status,
      contentType: response.headers.get("content-type") ?? "text/html",
      body: await response.text(),
    });
  });
  await page.goto(`${ORIGIN}/`);
  const at = page.locator('input[type="datetime-local"]');
  const submit = page.locator('button[type="submit"]');

  // 02:30 does not exist on the day the clocks go forward.
  await at.fill("2026-03-08T02:30");
  await submit.click();
  await expect
    .poll(() =>
      at.evaluate((input: HTMLInputElement) => input.validationMessage),
    )
    .toContain("does not exist");
  expect(saved).toEqual([]);

  // Another time is sent, as the instant it names there.
  await at.fill("2026-03-08T03:30");
  await submit.click();
  await expect.poll(() => saved).toEqual([{ at: "2026-03-08T07:30:00.000Z" }]);

  // Of the 01:30 that comes twice, the first one is meant.
  await expect(at).toHaveValue("");
  await at.fill("2026-11-01T01:30");
  await submit.click();
  await expect
    .poll(() => saved.at(-1))
    .toEqual({ at: "2026-11-01T05:30:00.000Z" });
});
