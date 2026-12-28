import { expect, test } from "@playwright/test";
import { setup } from "./collaboration-fixture";

test("semantic sources can page older messages and select remote agents", async ({
  page,
}) => {
  const { errors } = await setup(page);
  await page.route("**/api/discover**", (route) =>
    route.fulfill({
      json: {
        agents: [
          {
            node_id: "aidash://peer",
            entity: {
              id: "remote-analyst",
              version: "1.0.0",
              kind: "agent",
              name: { en: "Remote analyst" },
              description: {},
              config: {},
              schema: {},
              capabilities: [],
              languages: [],
              tags: [],
              skills: [],
            },
          },
        ],
        errors: [],
      },
    }),
  );
  await page.route("**/api/threads/thread-one/semantic/index", (route) =>
    route.fulfill({
      json: {
        revision: 1,
        spec: {
          enabled: true,
          auto_context: false,
          embedding: { model: "Fixture model", model_version: "1.0.0" },
          max_results: 10,
          max_result_tokens: 100,
          max_sources: 10,
        },
      },
    }),
  );
  await page.route("**/api/threads/thread-one/semantic/entries", (route) =>
    route.fulfill({ json: { entries: [], unconfirmed: [] } }),
  );
  await page.route("**/api/threads/thread-one/semantic/history", (route) =>
    route.fulfill({ json: [] }),
  );
  await page.route("**/api/threads/thread-one/semantic/cleanup", (route) =>
    route.fulfill({
      json: {
        points: { pending: 0, failed: 0 },
        collections: { pending: 0, failed: 0 },
      },
    }),
  );
  await page.route("**/api/threads/thread-one/message-history**", (route) => {
    const older = new URL(route.request().url()).searchParams.has("before");
    return route.fulfill({
      json: {
        messages: [
          {
            message: {
              id: older ? "older-message" : "recent-message",
              content: older ? "Older evidence" : "Recent evidence",
              created_at: "2026-09-23T10:00:00Z",
            },
            attachments: [],
            thread_id: null,
            is_thread_root: false,
          },
        ],
        next_before: older ? null : "cursor",
        unconfirmed: [],
      },
    });
  });
  await page.goto("/semantic");
  await page.getByRole("button", { name: "Add or edit source" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Source type").selectOption("message");
  await dialog.getByRole("button", { name: "Load older messages" }).click();
  await dialog
    .getByLabel("Source", { exact: true })
    .selectOption("older-message");
  await expect(dialog.getByLabel("Source", { exact: true })).toHaveValue(
    "older-message",
  );
  await dialog
    .getByLabel("Agent scope (optional)")
    .selectOption("aidash://peer/agents/remote-analyst@1.0.0");
  await expect(dialog.getByLabel("Agent scope (optional)")).toHaveValue(
    "aidash://peer/agents/remote-analyst@1.0.0",
  );
  await expect(dialog).toContainText("Remote analyst · 1.0.0");
  expect(errors).toEqual([]);
});
