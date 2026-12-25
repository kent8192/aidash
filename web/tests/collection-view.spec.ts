import { readFile } from "node:fs/promises";
import { expect, test, type Page } from "@playwright/test";
import { createHandler } from "../../apps/builtin/collection-view/server.ts";
import { bridgeScript } from "./app-bridge.ts";

/**
 * The built-in Collection View in the browser (#1658). The page runs what ships:
 * the handler, the static files, the gateway's bridge and the htmx the page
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

/** Serves the app at its own origin the way the gateway does. */
async function serveApp(
  page: Page,
  handler: ReturnType<typeof createHandler>,
): Promise<void> {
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
        body: pathname.endsWith("bridge.js")
          ? await bridgeScript("https://dashboard.test")
          : "",
      });
    const response = await handler(
      new Request(request.url(), {
        method: request.method(),
        headers: {
          "content-type":
            request.headers()["content-type"] ??
            "application/x-www-form-urlencoded",
          "x-aidash-viewer-token": "viewer",
          ...(request.headers()["hx-target"]
            ? { "hx-target": request.headers()["hx-target"] }
            : {}),
        },
        body: request.method() === "POST" ? (request.postData() ?? "") : null,
      }),
    );
    return route.fulfill({
      status: response.status,
      headers: Object.fromEntries(response.headers),
      body: await response.text(),
    });
  });
}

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
  await serveApp(page, handler);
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

test("a Record opens in a dialog, keeps what was typed when refused, and closes", async ({
  page,
}) => {
  const id = "11111111-1111-4111-8111-111111111111";
  const stamp = "2026-12-19T00:00:00Z";
  let version = 1;
  let title = "Before";
  let answer: "saved" | "refused" | "missing" = "refused";
  const record = () => ({
    id,
    collectionId: "c",
    version,
    data: { title },
    createdBy: "u",
    createdAt: stamp,
    updatedBy: "u",
    updatedAt: stamp,
  });
  const refusal = (code: string, message: string) =>
    Response.json({ errors: [{ message, extensions: { code } }] });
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
              name: "Tasks",
              settings: { view: "table", collection: "tasks" },
            },
          },
        });
      if (query.includes("updateRecord")) {
        if (answer === "refused")
          return refusal("VERSION_CONFLICT", "Someone else saved it first.");
        title = variables.patch.title;
        version += 1;
        return Response.json({
          data: {
            updateRecord: {
              record: record(),
              version,
              changedFields: ["title"],
            },
          },
        });
      }
      if (query.includes("records("))
        return Response.json({
          data: {
            records: { records: [record()], total: 1, limit: 25, offset: 0 },
          },
        });
      if (answer === "missing") return refusal("NOT_FOUND", "It is gone.");
      return Response.json({ data: { record: record() } });
    },
  });
  await serveApp(page, handler);
  await page.goto(`${ORIGIN}/`);

  const drawer = page.getByRole("dialog");
  const details = page.getByRole("button", { name: "Details" });
  await details.click();
  await expect(drawer).toHaveAccessibleName(id);
  const input = drawer.locator('input[name="f:title"]');
  await input.fill("After");
  await drawer.getByRole("button", { name: "Save changes" }).click();
  await expect(drawer.getByRole("alert").first()).toContainText(
    "Someone else saved it first.",
  );
  await expect(input).toHaveValue("After");

  answer = "saved";
  await drawer.getByRole("button", { name: "Save changes" }).click();
  await expect(drawer).toContainText("Saved record at v2.");
  await expect(page.locator("table")).toContainText("After");

  // Each way out, after which the button that opened it is reachable again.
  await drawer.getByRole("button", { name: "Close" }).click();
  await expect(drawer).toBeHidden();
  await details.click();
  await expect(drawer).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(drawer).toBeHidden();
  await expect(details).toBeFocused();

  // What cannot be read says so in a drawer that can be closed.
  answer = "missing";
  await details.click();
  await expect(drawer).toHaveAccessibleName("Could not open");
  await expect(drawer).toContainText("It is gone.");
  await drawer.getByRole("button", { name: "Close" }).click();

  // No answer at all: no empty drawer, and the page says it.
  await page.route(`${ORIGIN}/records/**`, (route) => route.abort());
  await details.click();
  await expect(drawer).toBeHidden();
  await expect(page.locator(".cv-notice")).toContainText(
    "Aidash could not be reached",
  );
  await expect(
    page.locator(".cv-notice").getByRole("button", { name: "Reload" }),
  ).toBeVisible();
});
