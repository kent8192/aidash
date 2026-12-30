import { expect, test } from "@playwright/test";
import { fixture, setup } from "./collaboration-fixture";

test("a Task execution shows its saved External Agent exchange on demand", async ({
  page,
}) => {
  await page.clock.install();
  const { errors, finishRuns } = await setup(page, {
    subject: true,
    locale: "en-US",
  });
  const path = "/api/executions/run-0/external-agent-history";
  let reads = 0;
  let reportPublished = false;
  await page.route(
    (url) => url.pathname === path,
    (route) => {
      if (!reportPublished) {
        return route.fulfill({ json: { exchanges: [], next_before: null } });
      }
      return route.fulfill({
        json: {
          exchanges: [
            {
              exchange_id: "pending-sign-in",
              harness: "codex",
              status: "authentication_required",
              captured_at: "2026-11-30T00:08:00Z",
              started_at: "2026-11-30T00:08:00Z",
              record_count: 0,
            },
            {
              exchange_id: "slide-replay",
              delegation_id: "slide-exchange",
              previous_exchange_id: "slide-revision",
              harness: "claude_code",
              status: "uncertain",
              history_recovery: "replayed",
              recovered: true,
              captured_at: "2026-11-30T00:06:00Z",
              record_count: 3,
            },
            {
              exchange_id: "slide-revision",
              delegation_id: "slide-exchange",
              previous_exchange_id: "slide-exchange",
              harness: "claude_code",
              status: "uncertain",
              history_truncated: true,
              captured_at: "2026-11-30T00:05:00Z",
              record_count: 4,
            },
            {
              exchange_id: "slide-exchange",
              delegation_id: "slide-exchange",
              harness: "claude_code",
              status: "completed",
              captured_at: "2026-11-30T00:00:00Z",
              record_count: 1,
              model: "claude-sonnet-4-6",
              adapter_version: "0.114.0",
              stop_reason: "end_turn",
              first_response_ms: 250,
              turn_ms: 700,
            },
          ],
          next_before: null,
        },
      });
    },
  );
  await page.route(
    "**/api/executions/run-0/external-agent-history/slide-exchange",
    (route) => {
      reads += 1;
      return route.fulfill({
        json: {
          findings: {
            items: [
              {
                kind: "decision",
                text: "Use the completed slides.",
                records: [1],
              },
            ],
          },
          records: [
            {
              actor: "external_agent",
              source: "live",
              sequence: 1,
              observed_at_unix_ms: null,
              session_id: "slides",
              method: "session/update",
              payload: {
                sessionUpdate: "agent_message_chunk",
                content: { type: "text", text: "Slides ready" },
              },
            },
          ],
        },
      });
    },
  );

  let extractionPublished = false;
  let taskRequests = 0;
  await page.route(`**${path}/slide-revision`, (route) =>
    route.fulfill({
      json: {
        records: [
          {
            actor: "external_agent",
            source: "live",
            sequence: 8,
            observed_at_unix_ms: null,
            session_id: "slides",
            method: "session/update",
            payload: {
              sessionUpdate: "agent_message_chunk",
              content: {
                type: "text",
                text: "Move the references to the final slide.",
              },
            },
          },
        ],
        ...(extractionPublished
          ? {
              findings: {
                items: [
                  {
                    kind: "decision",
                    text: "Move the references.",
                    records: [8],
                  },
                ],
              },
            }
          : {}),
      },
    }),
  );
  await page.route(
    (url) => url.pathname === "/api/threads/thread-one/tasks",
    (route) => {
      const request = route.request();
      if (request.method() !== "POST") return route.fallback();
      taskRequests += 1;
      return route.fulfill({
        json: {
          ...request.postDataJSON(),
          id: "findings-task",
          thread_id: "thread-one",
          status: "OPEN",
        },
      });
    },
  );

  await page.goto("/collaboration?channel=thread-one");
  await page
    .getByRole("button", { name: "Execution history", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  const initialHistory = page.waitForResponse(
    (response) => new URL(response.url()).pathname === path,
  );
  await dialog.getByRole("button").filter({ hasText: "Researcher" }).click();
  await initialHistory;
  await expect(
    dialog.getByText("External Agent history", { exact: true }),
  ).toBeHidden();
  reportPublished = true;
  await page.clock.fastForward(16_000);
  await expect(
    dialog.getByText("External Agent history", { exact: true }),
  ).toBeVisible();
  const signIn = dialog
    .locator("summary")
    .filter({ hasText: "Sign-in required" });
  await expect(signIn).toBeVisible();
  await signIn.click();
  await expect(dialog.getByText("No ACP events captured.")).toBeVisible();
  const delegation = dialog
    .locator("summary")
    .filter({ hasText: "3 exchanges" });
  await expect(delegation).toContainText("Claude Code");
  await delegation.click();
  await expect(dialog.getByText("Follow-up", { exact: true })).toBeVisible();
  await expect(
    dialog.getByText("Recovered history", { exact: true }),
  ).toBeVisible();
  await expect(
    dialog.getByText("Captured history is incomplete", { exact: true }),
  ).toBeVisible();
  const exchange = dialog.locator("summary").filter({ hasText: "1 record" });
  await expect(exchange).toBeVisible();
  expect(reads).toBe(0);
  await exchange.click();
  await expect(dialog.getByText("claude-sonnet-4-6")).toBeVisible();
  await expect(dialog.getByText("0.114.0")).toBeVisible();
  await expect(dialog.getByText("end_turn")).toBeVisible();
  await expect(dialog.getByText("250 ms")).toBeVisible();
  await expect(dialog.getByText("700 ms")).toBeVisible();
  await expect(dialog.getByText("Use the completed slides.")).toBeVisible();
  await dialog.getByRole("link", { name: "Record 1", exact: true }).click();
  await expect(
    dialog.getByText("agent_message_chunk", { exact: true }),
  ).toBeVisible();
  await expect(dialog.getByText(/Slides ready/)).toBeVisible();
  expect(reads).toBe(1);
  const partial = dialog.locator("summary").filter({ hasText: "4 records" });
  await partial.click();
  const extract = dialog.getByRole("button", { name: "Create findings task" });
  await expect(extract).toBeHidden();
  expect(taskRequests).toBe(0);
  finishRuns();
  await page.clock.fastForward(3_000);
  await expect(extract).toBeVisible();
  expect(taskRequests).toBe(0);
  const [request] = await Promise.all([
    page.waitForRequest(
      (request) =>
        new URL(request.url()).pathname === "/api/threads/thread-one/tasks" &&
        request.method() === "POST",
    ),
    extract.click(),
  ]);
  expect(request.headers()["idempotency-key"]).toBeTruthy();
  expect(request.postDataJSON().requirements).toEqual({
    extract_external_agent_findings: {
      run_id: "run-0",
      exchange_id: "slide-revision",
    },
  });
  await expect(dialog.getByText("Findings task created.")).toBeVisible();
  await expect(
    dialog.getByRole("button", { name: "Assign an Agent" }),
  ).toBeVisible();
  extractionPublished = true;
  await page.clock.fastForward(16_000);
  await expect(
    dialog.getByRole("listitem").filter({ hasText: "Move the references." }),
  ).toBeVisible();
  await dialog.getByRole("link", { name: "Record 8", exact: true }).click();
  await expect(
    dialog.getByText(/Move the references to the final slide/),
  ).toBeVisible();

  expect(errors).toEqual([]);
});

test("assigning a new findings task skips the execution check until task details open", async ({
  page,
}) => {
  const { finishRuns, errors } = await setup(page, {
    subject: true,
    locale: "en-US",
  });
  finishRuns();
  const history = "/api/executions/run-0/external-agent-history";
  await page.route(`**${history}`, (route) =>
    route.fulfill({
      json: {
        exchanges: [
          {
            exchange_id: "report",
            captured_at: "2026-11-30T00:00:00Z",
            record_count: 1,
          },
        ],
        next_before: null,
      },
    }),
  );
  await page.route(`**${history}/report`, (route) =>
    route.fulfill({ json: { records: [] } }),
  );
  const { threads, tasks } = fixture();
  const thread = threads[0];
  await page.route("**/api/threads/thread-one/tasks", async (route) => {
    const task = {
      ...tasks[0],
      ...route.request().postDataJSON(),
      id: "findings-task",
      status: "OPEN",
      owner: null,
    };
    await page.route("**/api/threads/thread-one", (read) =>
      read.fulfill({
        json: { thread, tasks: [tasks[0], task], messages: [], events: [] },
      }),
    );
    await route.fulfill({ json: task });
  });
  let checks = 0;
  await page.route("**/api/tasks/findings-task/executions**", (route) => {
    checks += 1;
    return route.fulfill({ json: { items: [], next_cursor: null } });
  });

  await page.goto("/collaboration?channel=thread-one");
  await page
    .getByRole("button", { name: "Execution history", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("button").filter({ hasText: "Researcher" }).click();
  await dialog.locator("summary").filter({ hasText: "1 record" }).click();
  await dialog.getByRole("button", { name: "Create findings task" }).click();
  await dialog.getByRole("button", { name: "Assign an Agent" }).click();
  await expect(dialog.locator("select[name=agent]")).toBeVisible();
  expect(checks).toBe(0);

  await page.keyboard.press("Escape");
  await page
    .getByRole("button", { name: "Tasks and results", exact: true })
    .click();
  await dialog
    .getByRole("button")
    .filter({ hasText: "Extract External Agent findings" })
    .click();
  await expect(dialog.getByRole("button", { name: /abandon/i })).toBeVisible();
  expect(checks).toBe(1);
  expect(errors).toEqual([]);
});
