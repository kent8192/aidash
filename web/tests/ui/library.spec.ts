import type { Page } from "@playwright/test";
import {
  artifact,
  collection,
  connection,
  minutes,
  note,
  record,
  script,
  sharedId,
  taskId,
  uuid,
} from "../workspace-data.ts";
import { expect, test } from "../workspace-fixture.ts";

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
  await page.goto(at("memory"));
  const notes = page.getByRole("article");
  // Newest first; who wrote a note neither lifts nor marks it.
  await expect(notes.getByRole("heading")).toHaveText([
    "Slow archive",
    "OCR trap",
    "Citation style",
  ]);
  await expect(page.getByText(/no note counts as proven/)).toBeVisible();
  await expect(
    page.getByText(/Nothing is handed to an Agent at the start/),
  ).toBeVisible();
  for (const [index, who] of [
    "Changed by an Agent",
    "Changed by Dreaming",
    "Changed by a person",
  ].entries()) {
    await expect(notes.nth(index)).toContainText(who);
    await expect(
      notes.nth(index).getByRole("button", { name: /^(Edit|Delete): / }),
    ).toHaveCount(2);
    await expect(notes.nth(index).getByRole("button")).toHaveCount(2);
  }
  await expect(page.getByRole("main")).not.toContainText(
    /verif|trusted|promot|pinned|certif|priority/i,
  );
  await expect(
    notes.nth(1).getByRole("link", { name: "Source Task" }),
  ).toHaveAttribute("href", at(`tasks/${taskId}`));
});

test("a search asks the Workspace's Memory", async ({ page, world }) => {
  world.shelves[sharedId].notes.push(
    note(),
    note({ id: uuid(801), title: "OCR trap", body: "Page numbers restart." }),
  );
  await page.goto(at("memory"));
  await page.getByLabel("Search notes").fill("restart");
  await expect(page.getByRole("article")).toHaveCount(1);
  await expect(page.getByRole("article")).toContainText("OCR trap");
  await page.getByLabel("Search notes").fill("nothing like it");
  await expect(page.getByText("No note matches.")).toBeVisible();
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
  await page.goto(at("memory"));
  const found = page.getByRole("article");
  await expect(found).toHaveCount(21);
  await expect(found.first()).toContainText("Changed by Dreaming");
  const more = page.getByText("More notes match.");
  await expect(more).toHaveCount(0);
  await page.getByLabel("Search notes").fill("scan");
  await expect(found).toHaveCount(20);
  await expect(more).toBeVisible();
  // A search does not say who wrote a note, and nothing makes it up.
  await expect(found.first()).not.toContainText(/Changed by|Source Task/);
  await page.getByRole("button", { name: "Edit: Scan 3", exact: true }).click();
  const edit = dialog(page, "Edit note");
  await edit.getByLabel("Tags").fill("scans");
  await edit.getByRole("button", { name: "Save note" }).click();
  await expect(edit).toBeHidden();
  expect(notes[3]).toMatchObject({ tags: ["scans"], revision: 2 });
});

test("people write, change and delete notes", async ({ page, world }) => {
  await page.goto(at("memory"));
  await page.getByRole("button", { name: "New note" }).first().click();
  const form = dialog(page, "New note");
  await form.getByLabel("Title").fill("Archive");
  await form.getByLabel("Note", { exact: true }).fill("It closes at 17:00.");
  await form.getByLabel("Tags").fill("archive, hours, archive");
  await form.getByRole("button", { name: "Save note" }).click();
  await expect(form).toBeHidden();
  await page.getByRole("button", { name: "Edit: Archive" }).click();
  const edit = dialog(page, "Edit note");
  await edit.getByLabel("Note", { exact: true }).fill("It closes at 18:00.");
  await edit.getByRole("button", { name: "Save note" }).click();
  await expect(page.getByText("It closes at 18:00.")).toBeVisible();
  await page.getByRole("button", { name: "Delete: Archive" }).click();
  await page.getByRole("button", { name: "Delete note" }).click();
  await expect(page.getByText("No notes yet")).toBeVisible();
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
  await page.goto(at("memory"));
  await page.getByRole("button", { name: "Edit: Citation style" }).click();
  const form = dialog(page, "Edit note");
  await form.getByLabel("Note", { exact: true }).fill("Use footnotes.");
  Object.assign(kept, { body: "Use author and year.", revision: 2 });
  const save = form.getByRole("button", { name: "Save note" });
  await save.click();
  const conflict = form.getByRole("alert");
  await expect(conflict).toContainText("Use author and year.");
  await expect(save).toBeDisabled();
  expect(kept.body).toBe("Use author and year.");
  await conflict.getByRole("button", { name: "Go on with my changes" }).click();
  await expect(form.getByLabel("Note", { exact: true })).toHaveValue(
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
  await page.goto(at("collections"));
  await page.getByRole("button", { name: "New Collection" }).first().click();
  const form = dialog(page, "New Collection");
  await form.getByLabel("Name").fill("Papers");
  await form.getByLabel("Address").fill("papers");
  await form.getByRole("button", { name: "Add a Rule" }).click();
  await form.getByLabel("Field").fill("title");
  await form.getByRole("button", { name: "Add a Rule" }).click();
  await form.getByLabel("Field").nth(1).fill("title");
  await form
    .getByRole("combobox", { name: "Rule" })
    .nth(1)
    .selectOption("Unique");
  await form.getByRole("button", { name: "Create Collection" }).click();
  await expect(page).toHaveURL(at("collections/papers"));
  expect(world.requests.at(-1)?.body).toEqual({
    label: "Papers",
    slug: "papers",
    rules: [
      { field_path: "title", kind: "required" },
      { field_path: "title", kind: "unique" },
    ],
  });

  await page.getByRole("button", { name: "New Record" }).first().click();
  const editor = dialog(page, "New Record");
  const json = editor.getByLabel("Data (JSON)");
  const save = editor.getByRole("button", { name: "Save" });
  await json.fill("{ not json");
  await expect(editor).toContainText("This is not a JSON object.");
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
  await page.goto(at("collections/papers"));
  await page.getByRole("button", { name: "Open: Paper 1" }).click();
  const editor = dialog(page, /^Edit Record/);
  const json = editor.getByLabel("Data (JSON)");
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
  await conflict.getByRole("button", { name: "Go on with my changes" }).click();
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
  await page.goto(at("collections/papers"));
  await page.getByRole("button", { name: "New Record" }).first().click();
  const editor = dialog(page, "New Record");
  await editor.getByLabel("Data (JSON)").fill('{ "title": "Paper 9" }');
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

test("a Script runs without a model, by the version on screen", async ({
  page,
  world,
}) => {
  await page.goto(at("scripts"));
  await page.getByRole("button", { name: "New Script" }).first().click();
  const form = dialog(page, "New Script");
  await form.getByLabel("Name").fill("count-papers");
  await form.getByLabel("What it does").fill("Counts the papers of a year.");
  await expect(form.getByLabel("Source")).toHaveValue(/run_script/);
  const lost = form.getByLabel("When an answer is lost");
  await lost.selectOption("Run it again: it changes nothing");
  // A Script that may write cannot say so.
  await form.getByLabel("Create and change Records").check();
  await expect(lost).toHaveValue("");
  await expect(lost.getByRole("option")).toHaveText([
    "Choose…",
    "Run it again: it takes effect once",
    "Wait until a person decides",
  ]);
  await lost.selectOption("Run it again: it takes effect once");
  await form.getByLabel("What it shows").fill("Counts a year");
  await form.getByLabel("Input (JSON)").fill('{ "year": 2026 }');
  await form.getByLabel("Output (JSON)").fill("3");
  await form.getByRole("button", { name: "Add an example" }).click();
  const create = form.getByRole("button", { name: "Create Script" });
  // A box nobody has typed in yet is unfinished, not wrong.
  await expect(form).not.toContainText("This is not JSON.");
  await expect(create).toBeDisabled();
  await form.getByLabel("What it shows").nth(1).fill("Needs a year");
  await form
    .getByLabel("It should")
    .nth(1)
    .selectOption("Fail with this message");
  await form.getByLabel("Message").fill("year is missing");
  await create.click();
  await expect(form).toBeHidden();
  expect(world.requests[0]).toEqual({
    route: "POST /api/workspaces/:ws/scripts",
    body: {
      name: "count-papers",
      description: "Counts the papers of a year.",
      language: "python",
      source: expect.stringContaining("run_script(main)"),
      declared_effects: ["records:write"],
      replay: "idempotent",
      input_schema: {},
      output_schema: {},
      examples: [
        { name: "Counts a year", input: { year: 2026 }, expected_output: 3 },
        { name: "Needs a year", input: {}, expected_error: "year is missing" },
      ],
    },
  });
  await expect(page.getByRole("article")).toContainText(
    "Create and change Records",
  );
  await page.getByRole("button", { name: "Run count-papers" }).click();
  const run = dialog(page, "Run count-papers");
  await expect(run).toContainText("Create and change Records");
  // The first example is a call that is known to work.
  await expect(run.getByLabel("Input (JSON)")).toHaveValue(/"year": 2026/);
  await run.getByLabel("Input (JSON)").fill('{ "year": ');
  await expect(run.getByRole("button", { name: "Run" })).toBeDisabled();
  await run.getByLabel("Input (JSON)").fill('{ "year": 2026 }');
  world.runScript = (_script, input) => ({ given: input, count: 3 });
  world.loseAnswerTo = "POST /api/workspaces/:ws/scripts/:script/invoke";
  await run.getByRole("button", { name: "Run" }).click();
  await expect(run.getByRole("alert")).toBeVisible();
  await run.getByRole("button", { name: "Run" }).click();
  await expect(run).toContainText('"count": 3');
  const invocations = world.requests.slice(1);
  expect(invocations).toHaveLength(2);
  expect(invocations[0].body).toMatchObject({
    version: "1",
    input: { year: 2026 },
  });
  expect(invocations[1]).toEqual(invocations[0]);
  // Asking again after an answer is a new run.
  await run.getByRole("button", { name: "Run" }).click();
  await expect.poll(() => world.requests.length).toBe(4);
  expect(world.requests[3].body).not.toEqual(invocations[0].body);
});

test("a Script declares each Connection that it calls", async ({
  page,
  world,
}) => {
  const shelf = world.shelves[sharedId];
  shelf.connections.push(
    connection({ id: uuid(41), name: "Paper index" }),
    connection({ id: uuid(42), name: "old-tracker", state: "revoked" }),
  );
  await page.goto(at("scripts"));
  await page.getByRole("button", { name: "New Script" }).first().click();
  const form = dialog(page, "New Script");
  await form.getByLabel("Name", { exact: true }).fill("new-issues");
  await form.getByLabel("What it does").fill("Finds new issues.");
  // Only a Connection that works, under a name that fits into an address.
  await expect(form.getByLabel(/^Call /)).toHaveCount(2);
  await expect(form.getByLabel(/^Call Paper index/)).toBeDisabled();
  await form.getByLabel("Call GitHub").check();
  const lost = form.getByLabel("When an answer is lost");
  await lost.selectOption("Run it again: it changes nothing");
  await form.getByLabel("Run other Scripts").check();
  await expect(lost).toHaveValue("");
  await form.getByLabel("Run other Scripts").uncheck();
  await expect(lost).toHaveValue("read_only");
  await form.getByRole("button", { name: "Create Script" }).click();
  await expect(form).toBeHidden();
  expect(world.requests[0].body).toMatchObject({
    declared_effects: ["external:GitHub"],
    replay: "read_only",
  });
  await expect(page.getByRole("article")).toContainText("Call GitHub");
  await page.getByRole("button", { name: "Run new-issues" }).click();
  await expect(dialog(page, "Run new-issues")).toContainText("Call GitHub");
});

test("a Script shows what it brings along and what it may do", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].scripts.push(
    script({
      dependencies: [{ ecosystem: "pypi", name: "pypdf", version: "6.4.2" }],
    }),
    // The server leaves an empty list out.
    script({ id: uuid(1101), version: "2", declared_effects: undefined }),
  );
  await page.goto(at("scripts"));
  const [first, second] = [0, 1].map((at) => page.getByRole("article").nth(at));
  await expect(first).toContainText("Read Records");
  await first.getByText("Source and examples").click();
  await expect(first).toContainText("pypdf 6.4.2 (pypi)");
  const nothing = "Nothing. It works only with its input.";
  await expect(second).toContainText(nothing);
  // Each version is a program of its own, and runs as such.
  await page.getByRole("button", { name: "Run count-papers v2" }).click();
  const run = dialog(page, "Run count-papers v2");
  await expect(run).toContainText(nothing);
  await run.getByRole("button", { name: "Run" }).click();
  await expect.poll(() => world.requests).toHaveLength(1);
  expect(world.requests[0].body).toMatchObject({ version: "2" });
});

test("files go up in pieces and become versions of their path", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].artifacts.push(artifact());
  await page.goto(at("files"));
  await expect(page.getByText("No files yet")).toBeVisible();
  await page.getByLabel("Folder").fill("../outside");
  await expect(page.getByLabel("Choose files")).toBeDisabled();
  await page.getByLabel("Folder").fill("papers");
  const send = (body: string) =>
    page.getByLabel("Choose files").setInputFiles({
      name: "notes.md",
      mimeType: "text/markdown",
      buffer: Buffer.from(body),
    });
  await send("# First");
  const uploads = page.getByRole("list", { name: "Uploads" });
  await expect(uploads).toContainText("Stored");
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
  await page.goto(at("files"));
  await expect(page.getByText("No files yet")).toBeVisible();
  // Which paths are taken decides whether a file becomes a new version.
  world.loseAnswerTo = "GET /api/workspaces/:ws/files";
  const files = ["a.md", "b.md"].map((name) => ({
    name,
    mimeType: "text/markdown",
    buffer: Buffer.from("# Note"),
  }));
  await page.getByLabel("Choose files").setInputFiles(files);
  const uploads = page.getByRole("list", { name: "Uploads" });
  await expect(uploads.getByText("Not stored", { exact: true })).toHaveCount(2);
  expect(world.requests).toEqual([]);
  await page.getByLabel("Choose files").setInputFiles(files);
  await expect(uploads.getByText("Stored", { exact: true })).toHaveCount(2);
});
