import { expect, test } from "@playwright/test";
import type { CompletionNotice } from "../src/generated/models";
import { setup } from "./collaboration-fixture";

const thread = "thread-one";
const child = "27f076f5-acf3-4719-bd7c-8065f49ec688";

// What the Home sends: an entry about files carries both of its tags.
const report: CompletionNotice[] = [
  { report: "could_not", reason: "no access to the shop" },
  { report: "abandoned", titles: ["Write tests"], more: 0 },
  { report: "files", pod: "not_folded", paths: ["target/a", "b.o"], more: 2 },
  {
    report: "files",
    pod: "fold_conflicts",
    child,
    conflicts: ["a.txt: changed by both"],
  },
  {
    report: "files",
    pod: "child_withheld",
    child,
    reason: "the Layer is gone",
  },
];

test("a completion report names every entry with its reason, paths and rest", async ({
  page,
}) => {
  const { errors } = await setup(page, { subject: true, locale: "en-US" });
  await page.route(
    (url) => url.pathname === `/api/threads/${thread}/message-history`,
    (route) =>
      route.fulfill({
        json: {
          messages: [
            {
              message: {
                id: "ed53aed2-4dd3-41b6-b4e9-6dc160a12492",
                thread_id: thread,
                sender: "alice",
                content: "I stopped here.",
                created_at: "2026-09-22T12:00:00Z",
                completion: {
                  task_id: "task-one",
                  verdict: null,
                  attachments: [],
                  deliverable: { drive_versions: [], outside_versions: [] },
                  report,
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
  await page.goto(`/collaboration?channel=${thread}`);
  await expect(page.locator("[data-completion-report] li")).toHaveText([
    "The Agent declared that it could not complete the Task: no access to the shop",
    "Subtasks nobody was given were abandoned: Write tests",
    "Files outside the Fold were not published: target/a, b.o (more: 2)",
    "A child Task's files were folded except for the conflicting paths: a.txt: changed by both",
    "A child Task did not hand over all its files: the Layer is gone",
  ]);
  expect(errors).toEqual([]);
});
