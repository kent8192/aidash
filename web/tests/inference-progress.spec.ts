import { expect, test } from "@playwright/test";
import { setup } from "./collaboration-fixture";

const EVENTS: Record<string, string> = {
  started: "inference.outcome",
  outcome: "inference.outcome",
  text: "inference.delta",
  tool_call: "inference.tool_call",
};

function row(seq: number, attempt: string, kind: string, item: object) {
  const envelope = JSON.stringify({
    specversion: "1.0",
    id: `run-0:${seq}`,
    source: "aidash://home",
    type: "aidash.inference.progress.v1",
    subject: "run-0",
    time: "2026-10-10T00:00:00Z",
    datacontenttype: "application/json",
    data: { attempt_id: attempt, seq, kind, item },
  });
  return `id: ${seq}\r\nevent: ${EVENTS[kind]}\r\ndata: ${envelope}\r\n\r\n`;
}

test("a pending attempt keeps streaming until its outcome after the Run ends", async ({
  page,
}) => {
  const { errors, finishRuns } = await setup(page, {
    subject: true,
    locale: "en-US",
  });
  const cursors: (string | null)[] = [];
  let outcome = false;
  await page.route("**/api/executions/*/inference/stream", (route) => {
    const cursor = route.request().headers()["last-event-id"] ?? null;
    cursors.push(cursor);
    const rows =
      cursor === null
        ? [
            row(1, "last", "started", { outcome: "pending" }),
            row(2, "last", "text", { type: "text", text: "Final answer" }),
          ]
        : outcome
          ? [row(3, "last", "outcome", { outcome: "accepted" })]
          : [];
    return route.fulfill({
      status: 200,
      contentType: "text/event-stream",
      body: [": keepalive\n\n", ...rows].join(""),
    });
  });
  await page.goto("/collaboration?channel=thread-one");
  await page
    .getByRole("button", { name: "Execution history", exact: true })
    .click();
  await page
    .getByRole("dialog")
    .getByRole("button")
    .filter({ hasText: "Researcher" })
    .click();
  const dialog = page.getByRole("dialog");
  const pending = dialog.locator(".inference-attempt.pending");
  await expect(pending.locator(".inference-text")).toHaveText("Final answer");
  const pause = dialog.getByRole("button", { name: "Pause", exact: true });
  await expect(pause).toBeVisible();

  // The Run query observes the terminal transition before the stream delivers
  // the outcome written with it.
  finishRuns();
  await expect(pause).toHaveCount(0);
  const beforeOutcome = cursors.length;
  await expect.poll(() => cursors.length).toBeGreaterThan(beforeOutcome);
  outcome = true;

  await expect(pending).toHaveCount(0);
  await expect(dialog.locator("p.sr-only[role=status]")).toHaveText(
    "Response accepted",
  );
  expect(cursors[1]).toBe("2");
  expect(errors).toEqual([]);
});

test("subjects never subscribe to a foreign-home run's inference stream", async ({
  page,
}) => {
  const { errors } = await setup(page, {
    subject: true,
    locale: "en-US",
  });
  let streams = 0;
  await page.route("**/api/executions/*/inference/stream", (route) => {
    streams += 1;
    return route.fulfill({
      status: 403,
      json: { error: { message: "denied" } },
    });
  });
  await page.route("**/api/executions/run-0/management", (route) =>
    route.fulfill({
      json: { id: "run-0", phase: "THINKING", control: "RUNNING" },
    }),
  );
  await page.goto("/collaboration?channel=thread-one");
  await page
    .getByRole("button", { name: "Execution history", exact: true })
    .click();
  // The Run is stored here but homed on another node.
  const stored = await page.evaluate(() =>
    fetch("/api/executions/run-0").then((response) => response.json()),
  );
  await page.route(
    (url) => url.pathname === "/api/executions/run-0",
    (route) =>
      route.fulfill({
        json: {
          ...stored,
          run: { ...stored.run, home_node: "aidash://remote-home" },
        },
      }),
  );
  await page
    .getByRole("dialog")
    .getByRole("button")
    .filter({ hasText: "Researcher" })
    .click();
  await expect(
    page.getByRole("region", { name: "Execution management" }),
  ).toBeVisible();
  // Long enough for several reconnect attempts of a mounted reader.
  await page.waitForTimeout(4000);
  expect(streams).toBe(0);
  await expect(page.locator(".inference-progress")).toHaveCount(0);
  expect(errors).toEqual([]);
});

// A Deployment Administrator sees no Tenant content (ADR 0102), so both cases
// are a person's Mapping.
