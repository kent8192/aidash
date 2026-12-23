import { expect, test, type Page } from "@playwright/test";
import { setup } from "./collaboration-fixture";

const thread = "thread-one";
const drive = "27f076f5-acf3-4719-bd7c-8065f49ec688";
const completion = "ed53aed2-4dd3-41b6-b4e9-6dc160a12492";

async function showCompletion(page: Page) {
  await page.route(
    (url) => url.pathname === `/api/threads/${thread}/message-history`,
    (route) =>
      route.fulfill({
        json: {
          messages: [
            {
              message: {
                id: completion,
                thread_id: thread,
                sender: "alice",
                content: "The deck is ready.",
                created_at: "2026-09-22T12:00:00Z",
                completion: {
                  task_id: "task-one",
                  verdict: null,
                  attachments: [],
                  deliverable: {
                    drive_versions: [
                      { drive_id: drive, version: 1, paths: ["draft.pptx"] },
                      {
                        drive_id: drive,
                        version: 3,
                        paths: ["slides/deck.pptx", "notes.md"],
                      },
                    ],
                    outside_versions: [],
                  },
                },
              },
              attachments: [],
              citations: [],
            },
          ],
          next_before: null,
          unconfirmed: [],
        },
      }),
  );
}

test("a Completion Message starts a correction Task for the selected version and path", async ({
  page,
}) => {
  const { errors } = await setup(page, { subject: true, locale: "en-US" });
  await showCompletion(page);
  let attempts = 0;
  await page.route(
    (url) => url.pathname === `/api/threads/${thread}/tasks`,
    (route) => {
      if (route.request().method() !== "POST") return route.fallback();
      attempts += 1;
      if (attempts === 1)
        return route.fulfill({ json: { error: "Try again" }, status: 503 });
      return route.fulfill({ json: { id: "correction" }, status: 201 });
    },
  );

  await page.goto(`/collaboration?channel=${thread}`);
  await page.getByText("Request a correction", { exact: true }).click();
  await page.getByLabel("Drive version").selectOption("1");
  await page.getByRole("checkbox", { name: "notes.md" }).uncheck();
  const instructions = "Use Claude Code over ACP to update slide three.";
  await page
    .getByRole("textbox", { name: "Correction instructions" })
    .fill(instructions);
  const submit = page.getByRole("button", { name: "Create correction task" });
  const createTask = (request: { url(): string; method(): string }) =>
    new URL(request.url()).pathname === `/api/threads/${thread}/tasks` &&
    request.method() === "POST";
  const [first] = await Promise.all([
    page.waitForRequest(createTask),
    submit.click(),
  ]);
  await expect(page.getByRole("alert")).toBeVisible();
  const [retry] = await Promise.all([
    page.waitForRequest(createTask),
    submit.click(),
  ]);
  await expect(
    page.getByText("Correction task created.", { exact: true }),
  ).toBeVisible();
  expect(retry.postDataJSON()).toEqual({
    title: "Correct deliverable",
    description: instructions,
    requirements: {
      corrects_deliverable: {
        completion_message_id: completion,
        drive_versions: [
          { drive_id: drive, version: 3, paths: ["slides/deck.pptx"] },
        ],
      },
    },
    parent_id: "task-0",
  });
  expect(first.headers()["idempotency-key"]).toBeTruthy();
  expect(retry.headers()["idempotency-key"]).toBe(
    first.headers()["idempotency-key"],
  );
  expect(errors).toEqual([]);
});

test("the result of a closed Thread is corrected in a new Thread", async ({
  page,
}) => {
  const { errors } = await setup(page, { subject: true, locale: "en-US" });
  await showCompletion(page);
  const created_at = "2026-09-22T10:00:00Z";
  await page.route(
    (url) => url.pathname === `/api/threads/${thread}`,
    (route) =>
      route.fulfill({
        json: {
          thread: {
            id: thread,
            title: "Deck",
            node: "default-node",
            created_at,
          },
          tasks: [
            {
              id: "root",
              thread_id: thread,
              title: "Deck",
              status: "COMPLETED",
              parent_id: null,
              dependencies: [],
              requirements: {},
              created_at,
            },
          ],
          events: [],
          messages: [],
          unconfirmed: [],
        },
      }),
  );
  await page.route(
    (url) => url.pathname === `/api/threads/${thread}/corrections`,
    (route) => route.fulfill({ json: { id: "thread-new" } }),
  );
  await page.goto(`/collaboration?channel=${thread}`);
  await page.getByText("Request a correction", { exact: true }).click();
  await page
    .getByRole("textbox", { name: "Correction instructions" })
    .fill("The first slide names the wrong year.");
  const [request] = await Promise.all([
    page.waitForRequest(
      (sent) =>
        new URL(sent.url()).pathname === `/api/threads/${thread}/corrections`,
    ),
    page.getByRole("button", { name: "Create correction task" }).click(),
  ]);
  expect(request.postDataJSON()).toEqual({
    completion_message_id: completion,
    drive_versions: [{ drive_id: drive, version: 1, paths: ["draft.pptx"] }],
    reason: "The first slide names the wrong year.",
  });
  await expect(
    page.getByRole("link", { name: "A new Thread corrects it." }),
  ).toHaveAttribute("href", "/collaboration?channel=thread-new");
  expect(errors).toEqual([]);
});
