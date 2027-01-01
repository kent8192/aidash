/** Files, Memory and Collections of a Workspace. */
import type { Page } from "@playwright/test";
import {
  artifact,
  collection,
  file,
  member,
  minutes,
  note,
  record,
  sharedId,
  taskId,
  uuid,
} from "../workspace-data.ts";
import { catchUp, expect, test } from "../workspace-fixture.ts";
import { signInAs } from "../workspace-server.ts";

const at = (path: string) => `/w/${sharedId}/${path}`;
const dialog = (page: Page, name: string | RegExp) =>
  page.getByRole("dialog", { name });

test("every note stands on the same footing, whoever wrote it", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].notes.push(
    note(),
    note({
      id: uuid(801),
      title: "OCR trap",
      body: "Page numbers restart in part 2.",
      updated_by_kind: "dreaming",
      source: { kind: "task", id: taskId, version: 1 },
      updated_at: minutes(-20),
    }),
    note({
      id: uuid(802),
      title: "Slow archive",
      updated_by_kind: "agent",
      updated_at: minutes(-10),
    }),
  );
  await page.goto(at("library?kind=memory"));
  const notes = page.getByRole("article");
  // Newest first; who wrote a note neither lifts nor marks it.
  await expect(notes.getByRole("heading")).toHaveText([
    "Slow archive",
    "OCR trap",
    "Citation style",
  ]);
  await expect(
    page.getByText(/Notes never change permissions or Goals/),
  ).toBeVisible();
  await expect(
    page.getByText(/relevant excerpts when they start or the Goal changes/),
  ).toBeVisible();
  for (const [index, who] of [
    "Edited by Agent",
    "Extracted by Dreaming",
    "Edited by member",
  ].entries()) {
    await expect(notes.nth(index)).toContainText(who);
    await expect(
      notes.nth(index).getByRole("button", { name: /^(Edit|Delete) / }),
    ).toHaveCount(2);
    await expect(notes.nth(index).getByRole("button")).toHaveCount(2);
  }
  await expect(page.getByRole("main")).not.toContainText(
    /verif|trusted|promot|pinned|certif|priority/i,
  );
  await expect(
    notes.nth(1).getByRole("link", { name: "Origin Task" }),
  ).toHaveAttribute("href", at(`tasks/${taskId}`));
});

test("a search asks the Workspace's Memory", async ({ page, world }) => {
  world.shelves[sharedId].notes.push(
    note(),
    note({ id: uuid(801), title: "OCR trap", body: "Page numbers restart." }),
  );
  await page.goto(at("library?kind=memory"));
  await page.getByLabel("Search Memory notes").fill("restart");
  await expect(page.getByRole("article")).toHaveCount(1);
  await expect(page.getByRole("article")).toContainText("OCR trap");
  await page.getByLabel("Search Memory notes").fill("nothing like it");
  await expect(page.getByText("No notes match your search.")).toBeVisible();
});

test("a search returns the best matches and says when there are more", async ({
  page,
  world,
}) => {
  const { notes } = world.shelves[sharedId];
  for (let index = 0; index < 21; index++)
    notes.push(
      note({
        id: uuid(800 + index),
        title: `Scan ${index}`,
        updated_by_kind: "dreaming",
        source: { kind: "task", id: taskId, version: 1 },
      }),
    );
  await page.goto(at("library?kind=memory"));
  const found = page.getByRole("article");
  await expect(found).toHaveCount(21);
  await expect(found.first()).toContainText("Extracted by Dreaming");
  const more = page.getByText("Additional notes matched.");
  await expect(more).toHaveCount(0);
  await page.getByLabel("Search Memory notes").fill("scan");
  await expect(found).toHaveCount(20);
  await expect(more).toBeVisible();
  // A search does not say who wrote a note, and nothing makes it up.
  await expect(found.first()).not.toContainText(/Changed by|Source Task/);
  await page.getByRole("button", { name: "Edit Scan 3", exact: true }).click();
  const edit = dialog(page, "Edit note");
  await edit.getByLabel("Tags").fill("scans");
  await edit.getByRole("button", { name: "Save note" }).click();
  await expect(edit).toBeHidden();
  expect(notes[3]).toMatchObject({ tags: ["scans"], revision: 2 });
});

test("people write, change and delete notes", async ({ page, world }) => {
  await page.goto(at("library?kind=memory"));
  await page.getByRole("button", { name: "Create note" }).first().click();
  const form = dialog(page, "Create note");
  await form.getByLabel("Title").fill("Archive");
  await form.getByLabel("Content", { exact: true }).fill("It closes at 17:00.");
  await form.getByLabel("Tags").fill("archive, hours, archive");
  await form.getByRole("button", { name: "Save note" }).click();
  await expect(form).toBeHidden();
  await page.getByRole("button", { name: "Edit Archive" }).click();
  const edit = dialog(page, "Edit note");
  await edit.getByLabel("Content", { exact: true }).fill("It closes at 18:00.");
  await edit.getByRole("button", { name: "Save note" }).click();
  await expect(page.getByText("It closes at 18:00.")).toBeVisible();
  await page.getByRole("button", { name: "Delete Archive" }).click();
  await page.getByRole("button", { name: "Delete note" }).click();
  await expect(page.getByText("No Memory notes yet")).toBeVisible();
  const draft = { title: "Archive", tags: ["archive", "hours"] };
  expect(world.requests).toEqual([
    {
      route: "POST /api/workspaces/:ws/memory/notes",
      body: { ...draft, body: "It closes at 17:00." },
    },
    {
      route: "PATCH /api/workspaces/:ws/memory/notes/:note",
      body: { ...draft, body: "It closes at 18:00.", expected_revision: 1 },
    },
    {
      route: "DELETE /api/workspaces/:ws/memory/notes/:note",
      body: undefined,
    },
  ]);
});

test("a note that moved meanwhile is read before it is replaced", async ({
  page,
  world,
}) => {
  const kept = note();
  world.shelves[sharedId].notes.push(kept);
  await page.goto(at("library?kind=memory"));
  await page.getByRole("button", { name: "Edit Citation style" }).click();
  const form = dialog(page, "Edit note");
  await form.getByLabel("Content", { exact: true }).fill("Use footnotes.");
  Object.assign(kept, { body: "Use author and year.", revision: 2 });
  const save = form.getByRole("button", { name: "Save note" });
  await save.click();
  const conflict = form.getByRole("alert");
  await expect(conflict).toContainText("Use author and year.");
  await expect(save).toBeDisabled();
  expect(kept.body).toBe("Use author and year.");
  await conflict.getByRole("button", { name: "Keep my edits" }).click();
  await expect(form.getByLabel("Content", { exact: true })).toHaveValue(
    "Use footnotes.",
  );
  await save.click();
  await expect(form).toBeHidden();
  expect(world.requests.at(-1)?.body).toMatchObject({
    body: "Use footnotes.",
    expected_revision: 2,
  });
});

test("a Collection holds every save to its Rules", async ({ page, world }) => {
  await page.goto(at("library?kind=collections"));
  await page.getByRole("button", { name: "Create Collection" }).first().click();
  const form = dialog(page, "Create Collection");
  await form.getByLabel("Name").fill("Papers");
  await form.getByLabel("Slug").fill("papers");
  await form.getByRole("button", { name: "Add rule" }).click();
  await form.getByLabel("Field path").fill("title");
  await form.getByRole("button", { name: "Add rule" }).click();
  await form.getByLabel("Field path").nth(1).fill("title");
  await form
    .getByRole("combobox", { name: "Constraint" })
    .nth(1)
    .selectOption("Unique");
  await form.getByRole("button", { name: "Create Collection" }).click();
  await expect(page).toHaveURL(at("library/collections/papers"));
  expect(world.requests.at(-1)?.body).toEqual({
    label: "Papers",
    slug: "papers",
    rules: [
      { field_path: "title", kind: "required" },
      { field_path: "title", kind: "unique" },
    ],
  });

  await page.getByRole("button", { name: "Add Record" }).first().click();
  const editor = dialog(page, "Add Record");
  const json = editor.getByLabel("Payload (JSON)");
  const save = editor.getByRole("button", { name: "Save" });
  await json.fill("{ not json");
  await expect(editor).toContainText("Must be a valid JSON object ({…}).");
  await expect(save).toBeDisabled();
  await json.fill('{ "year": 2026 }');
  await save.click();
  await expect(editor.getByRole("alert")).toContainText("title is required");
  await json.fill('{ "title": "Paper 1", "year": 2026 }');
  await save.click();
  await expect(editor).toBeHidden();
  await expect(
    page.getByRole("cell", { name: "Paper 1", exact: true }),
  ).toBeVisible();
});

test("a Record save names its version and only what changed", async ({
  page,
  world,
}) => {
  const shelf = world.shelves[sharedId];
  const kept = record({ data: { title: "Paper 1", year: 2026, draft: true } });
  shelf.collections.push(collection());
  shelf.records.push(kept);
  await page.goto(at("library/collections/papers"));
  await page.getByRole("button", { name: "Inspect: Paper 1" }).click();
  const editor = dialog(page, /^Edit Record/);
  const json = editor.getByLabel("Payload (JSON)");
  const save = editor.getByRole("button", { name: "Save" });
  await expect(save).toBeDisabled();
  await json.fill('{ "title": "Paper 1", "year": 2025 }');
  // A Script changes another field first.
  Object.assign(kept, {
    data: { title: "Paper 1", year: 2026, draft: true, pages: 12 },
    version: 2,
    updated_by: uuid(31),
  });
  await save.click();
  const conflict = editor.getByRole("alert");
  await expect(conflict).toContainText('"pages": 12');
  await conflict.getByRole("button", { name: "Keep my edits" }).click();
  // Both changes survive: theirs is in the stored Record, mine on top of it.
  await expect(json).toHaveValue(/"pages": 12/);
  await expect(json).toHaveValue(/"year": 2025/);
  await expect(json).not.toHaveValue(/draft/);
  await save.click();
  await expect(editor).toBeHidden();
  const [first, second] = world.requests.map(
    ({ body }) => body as Record<string, unknown>,
  );
  expect(first).toMatchObject({
    patch: { year: 2025, draft: null },
    expected_version: 1,
  });
  expect(second).toMatchObject({
    patch: { year: 2025, draft: null },
    expected_version: 2,
  });
  expect(second.idempotency_key).not.toBe(first.idempotency_key);
  expect(kept.data).toEqual({ title: "Paper 1", year: 2025, pages: 12 });
});

test("a save whose answer got lost takes effect once", async ({
  page,
  world,
}) => {
  const shelf = world.shelves[sharedId];
  shelf.collections.push(collection());
  await page.goto(at("library/collections/papers"));
  await page.getByRole("button", { name: "Add Record" }).first().click();
  const editor = dialog(page, "Add Record");
  await editor.getByLabel("Payload (JSON)").fill('{ "title": "Paper 9" }');
  world.loseAnswerTo = "POST /api/workspaces/:ws/collections/:slug/records";
  const save = editor.getByRole("button", { name: "Save" });
  await save.click();
  await expect(editor.getByRole("alert")).toBeVisible();
  await save.click();
  await expect(editor).toBeHidden();
  expect(world.requests).toHaveLength(2);
  expect(world.requests[1]).toEqual(world.requests[0]);
  expect(shelf.records).toHaveLength(1);
});

test("files go up in pieces and become versions of their path", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].artifacts.push(artifact());
  await page.goto(at("library"));
  await expect(page.getByText("No files uploaded yet")).toBeVisible();
  await page.getByLabel("Target folder").fill("../outside");
  await expect(page.getByLabel("Select files")).toBeDisabled();
  await page.getByLabel("Target folder").fill("papers");
  const send = (body: string) =>
    page.getByLabel("Select files").setInputFiles({
      name: "notes.md",
      mimeType: "text/markdown",
      buffer: Buffer.from(body),
    });
  await send("# First");
  const uploads = page.getByRole("list", { name: "Upload queue" });
  await expect(uploads).toContainText("Uploaded");
  const row = page.getByRole("row", { name: /papers\/notes\.md/ });
  await expect(row).toContainText("7B");
  await send("# Second one");
  await expect(row).toContainText("12B");
  await expect(row.getByRole("cell").nth(1)).toHaveText("2");
  expect(
    world.requests
      .filter(({ route }) => route === "POST /api/workspaces/:ws/files")
      .map(({ body }) => body),
  ).toEqual([
    { upload_id: expect.any(String), path: "papers/notes.md" },
    {
      upload_id: expect.any(String),
      path: "papers/notes.md",
      expected_version: 1,
    },
  ]);
});

test("an upload that cannot start says why", async ({ page, world }) => {
  await page.goto(at("library"));
  await expect(page.getByText("No files uploaded yet")).toBeVisible();
  // Which paths are taken decides whether a file becomes a new version.
  world.loseAnswerTo = "GET /api/workspaces/:ws/files";
  const files = ["a.md", "b.md"].map((name) => ({
    name,
    mimeType: "text/markdown",
    buffer: Buffer.from("# Note"),
  }));
  await page.getByLabel("Select files").setInputFiles(files);
  const uploads = page.getByRole("list", { name: "Upload queue" });
  await expect(uploads.getByText("Upload failed", { exact: true })).toHaveCount(
    2,
  );
  expect(world.requests).toEqual([]);
  await page.getByLabel("Select files").setInputFiles(files);
  await expect(uploads.getByText("Uploaded", { exact: true })).toHaveCount(2);
});

test("a file opens on the spot and downloads", async ({ page, world }) => {
  const stored = file({ path: "notes.md", media_type: "text/markdown" });
  world.shelves[sharedId].files.push(stored);
  world.contents[`${stored.id}@${stored.version}`] = "# Reading notes\n";
  await page.goto(at("library"));
  const table = page.getByRole("table", { name: "Workspace files" });
  await table.getByRole("button", { name: "notes.md", exact: true }).click();
  await expect(
    page.getByRole("dialog").getByRole("heading", { name: "Reading notes" }),
  ).toBeVisible();
  await page.keyboard.press("Escape");
  const download = page.waitForEvent("download");
  await table.getByRole("button", { name: "Download notes.md" }).click();
  expect((await download).suggestedFilename()).toBe("notes.md");
});

test("an administrator turns Dreaming on where its notes are", async ({
  page,
  world,
}) => {
  await page.goto(at("library?kind=memory"));
  const learn = page.getByRole("checkbox", {
    name: "Enable Dreaming on completed Tasks",
  });
  await expect(learn).not.toBeChecked();
  await learn.click();
  await expect(learn).toBeChecked();
  expect(world.requests).toEqual([
    { route: "PATCH /api/workspaces/:ws", body: { dreaming_enabled: true } },
  ]);
  signInAs(world, member);
  await page.reload();
  await expect(
    page.getByRole("button", { name: "Create note" }).first(),
  ).toBeVisible();
  await expect(learn.and(page.locator(":enabled"))).toHaveCount(0);
});

test("collection_over_100_records_loads_and_searches_all_pages", async ({
  page,
  world,
}) => {
  const shelf = world.shelves[sharedId];
  shelf.collections.push(collection());
  for (let number = 1; number <= 150; number += 1)
    shelf.records.push(
      record({
        id: uuid(70_000 + number),
        data: { title: `Paper #${number}` },
      }),
    );
  await page.goto(at("library/collections/papers"));
  const table = page.getByRole("table", { name: "Papers" });
  const row = (number: number) =>
    table.getByRole("cell", { name: `Paper #${number}`, exact: true });
  // One row more is the head.
  await expect(table.getByRole("row")).toHaveCount(151);
  const search = page.getByRole("searchbox", { name: "Filter Records" });
  for (const number of [1, 100, 101, 150]) {
    await search.fill(`#${number}`);
    await expect(row(number)).toBeVisible();
  }

  // A Record of a later page can be edited like any other.
  await page.getByRole("button", { name: "Inspect: Paper #150" }).click();
  const editor = dialog(page, /^Edit Record/);
  await editor.getByLabel("Payload (JSON)").fill('{ "title": "Paper #150b" }');
  await editor.getByRole("button", { name: "Save" }).click();
  await expect(editor).toBeHidden();
  await expect(
    table.getByRole("cell", { name: "Paper #150b", exact: true }),
  ).toBeVisible();

  await search.fill("");
  await page.getByRole("button", { name: "Add Record" }).first().click();
  const added = dialog(page, "Add Record");
  await added.getByLabel("Payload (JSON)").fill('{ "title": "Paper #151" }');
  await added.getByRole("button", { name: "Save" }).click();
  await expect(added).toBeHidden();
  await expect(row(151)).toBeVisible();
  await catchUp(page);
  await expect(row(151)).toBeVisible();
  await page.reload();
  await expect(row(151)).toBeVisible();
  await expect(table.getByRole("row")).toHaveCount(152);
});
