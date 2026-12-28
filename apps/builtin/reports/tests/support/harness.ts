/** Drives the shipped handler against the in-memory App API. */

import manifest from "../../app.json" with { type: "json" };
import { type AppApi, createAppApi } from "../../api/client.ts";
import { AppApiClient } from "../../lib/app_api.ts";
import { createHandler } from "../../server.ts";
import {
  type FakeAppApi,
  type FakeCaller,
  viaReports,
} from "./fake_app_api.ts";

export function assert(
  condition: unknown,
  message = "expected a truthy value",
): asserts condition {
  if (!condition) throw new Error(`Assertion failed: ${message}`);
}

export function assertEquals(
  actual: unknown,
  expected: unknown,
  message = "",
): void {
  const a = JSON.stringify(actual, null, 1);
  const e = JSON.stringify(expected, null, 1);
  if (a !== e) {
    throw new Error(`${message ? `${message}: ` : ""}expected ${e}, got ${a}`);
  }
}

export function assertIncludes(text: string, part: string): void {
  if (!text.includes(part)) {
    throw new Error(`expected "${part}" in:\n${text}`);
  }
}

export interface Reply {
  headers: Headers;
  status: number;
  html: string;
}

export interface Visitor {
  get(path: string, headers?: Record<string, string>): Promise<Reply>;
  post(
    path: string,
    fields?: Record<string, string | string[] | number>,
    headers?: Record<string, string>,
  ): Promise<Reply>;
}

/**
 * Markup without the line breaks and indentation the formatter gives the
 * templates, so a test can name a tag or a text as one string.
 */
function compact(html: string): string {
  return html
    .replace(/<[a-z][^>]*>/g, (tag) =>
      tag.replace(/\s+/g, " ").replace(/ >$/, ">"),
    )
    .replace(/([^>\s])\s*\n\s*(<(?:small|strong|span)\b)/g, "$1 $2")
    .replace(/(<\/(?:small|strong|span)>)\s*\n\s*([^<\s])/g, "$1 $2")
    .replace(/>\s*\n\s*/g, ">")
    .replace(/\s*\n\s*</g, "<")
    .replace(/\s*\n\s*/g, " ")
    .replace(/(<\/[a-z0-9]+)\s+>/g, "$1>");
}

/**
 * What a Tenant Administrator approves for a bundled tool that runs in `node`:
 * its declared flows from `sources` to the destinations `to` names, or to all.
 */
export function approve(
  api: FakeAppApi,
  tool: "report-router" | "measure-throughput",
  node: string,
  sources: readonly string[],
  to: (destination: string) => boolean = () => true,
): void {
  const declared = manifest.bundled_tools.find((t) => t.name === tool);
  for (const flow of declared?.data_flows ?? []) {
    if (!to(flow.to)) continue;
    for (const source of sources) {
      api.flows.push({
        ...flow,
        tool: `aidash.reports.${tool}@${manifest.version}`,
        node,
        source,
      });
    }
  }
}

/** Every Node and the Tenant's own data, for either tool. */
export function approveAll(api: FakeAppApi): void {
  const sources = api.nodes.map((n) => n.name);
  approve(api, "report-router", "default", [...sources, "tenant"]);
  for (const node of sources) approve(api, "measure-throughput", node, sources);
}

let runs = 0;

/** The token of a new Run of `caller`'s Script tool: it has read nothing yet. */
export function startRun(api: FakeAppApi, caller: FakeCaller): string {
  runs += 1;
  const token = `run-${runs}`;
  api.callers.set(token, { ...caller, seen: undefined });
  return token;
}

/** The App API as the holder of `token` sees it. */
export function appApi(api: FakeAppApi, token: string): AppApi {
  return createAppApi(
    new AppApiClient({ apiUrl: "http://api.test/", fetch: api.fetch }),
    token,
  );
}

/** `subject` using Reports in a browser. */
export function visit(api: FakeAppApi, subject: string): Visitor {
  const handler = createHandler({
    apiUrl: "http://api.test/",
    fetch: api.fetch,
    now: () => new Date(api.now),
  });
  const send = async (path: string, init: RequestInit) => {
    const headers = new Headers(init.headers);
    headers.set("x-aidash-viewer-token", `viewer-${subject}`);
    const response = await handler(
      new Request(`https://reports.test${path}`, { ...init, headers }),
    );
    return {
      status: response.status,
      headers: response.headers,
      html: compact(await response.text()),
    };
  };
  return {
    get: (path, headers) => send(path, { headers }),
    post: (path, fields = {}, headers) => {
      const body = new URLSearchParams();
      for (const [key, value] of Object.entries(fields)) {
        for (const one of Array.isArray(value) ? value : [value]) {
          body.append(key, String(one));
        }
      }
      return send(path, { method: "POST", body, headers });
    },
  };
}

/** The HTML of one Report section. */
export function section(html: string, id: string): string {
  const start = html.indexOf(`data-section-id="${id}"`);
  assert(start >= 0, `no section ${id}`);
  const next = html.indexOf("data-section-id=", start + 1);
  return html.slice(start, next < 0 ? undefined : next);
}

/** The HTML of one KGI or KPI card. */
export function card(html: string, kind: "kgi" | "kpi", id: string): string {
  const start = html.indexOf(`<article id="${kind}-${id}"`);
  assert(start >= 0, `no ${kind} card ${id}`);
  return html.slice(start, html.indexOf("</article>", start));
}

function unescape(text: string): string {
  return text
    .replaceAll("&quot;", '"')
    .replaceAll("&#39;", "'")
    .replaceAll("&lt;", "<")
    .replaceAll("&gt;", ">")
    .replaceAll("&amp;", "&");
}

export interface OpenRequest {
  target: string;
  id: string;
  params: Record<string, string>;
}

/** What each button in `html` asks the dashboard to open. */
export function openRequests(html: string): OpenRequest[] {
  return [
    ...html.matchAll(
      /data-open-target="([^"]*)" data-open-id="([^"]*)" data-open-params="([^"]*)"/g,
    ),
  ].map(([, target, id, params]) => ({
    target,
    id: unescape(id),
    params: JSON.parse(unescape(params)),
  }));
}

export const KGI = {
  scope: "node",
  name: "Throughput",
  unit: "tasks",
  direction: "higher_is_better",
  target: 100,
  period: "month",
  aggregation: "sum",
  timeZone: "UTC",
  measurementMethod: "certified_script",
  scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
  paceThreshold: 0.2,
  status: "active",
};

const LONG_AGO = "2026-12-01T00:00:00.000Z";

export function addKgi(
  api: FakeAppApi,
  node: string,
  data: object = {},
  by: FakeCaller = viaReports("alice"),
  at = LONG_AGO,
): string {
  return api.insert(node, "kgi", { ...KGI, ownerId: by.subject, ...data }, by, {
    at,
  });
}

export function addKpi(
  api: FakeAppApi,
  node: string,
  data: { kgiId: string; dutyId: string } & Record<string, unknown>,
  by: FakeCaller = viaReports("dave"),
  at = LONG_AGO,
): string {
  const shared: Record<string, unknown> = { ...KGI };
  delete shared.scope;
  delete shared.paceThreshold;
  return api.insert(node, "kpi", { ...shared, name: "Reviews", ...data }, by, {
    at,
  });
}

export function addMeasurement(
  api: FakeAppApi,
  node: string,
  indicatorId: string,
  value: number | null,
  by: FakeCaller,
  at = "2026-12-10T03:00:00.000Z",
  extra: object = {},
): string {
  return api.insert(
    node,
    "measurement",
    {
      indicatorId,
      value,
      unit: "tasks",
      status: "ok",
      measuredAt: at,
      ...extra,
    },
    by,
    { at },
  );
}

export function addDuty(
  api: FakeAppApi,
  id: string,
  node: string,
  requester: string,
  extra: Partial<FakeAppApi["duties"][number]> = {},
): string {
  api.duties.push({
    id,
    node,
    name: `Duty ${id}`,
    enabled: true,
    halt: null,
    requester,
    triggers: [],
    ...extra,
  });
  return id;
}

/** A Card's one Task, and the Run that ended it when `endedAt` is given. */
export function addTask(
  api: FakeAppApi,
  id: string,
  node: string,
  extra: Partial<FakeAppApi["tasks"][number]> & {
    endedAt?: string;
    cost?: number;
    unpriced?: number;
  } = {},
): void {
  const { endedAt, cost = 0, unpriced = 0, ...task } = extra;
  api.tasks.push({
    id,
    threadId: `card-${id}`,
    node,
    threadTitle: `Card ${id}`,
    cardNumber: null,
    parentId: null,
    title: `Task ${id}`,
    status: endedAt ? "COMPLETED" : "RUNNING",
    kanbanColumn: endedAt ? "ended" : "doing",
    startedByDuty: null,
    runsScript: false,
    goalJudgment: null,
    completedAt: endedAt ?? null,
    ...task,
  });
  if (endedAt || cost) {
    api.runs.push({
      id: `run-${id}`,
      taskId: id,
      node,
      endedAt: endedAt ?? null,
      costNanocredits: cost * 1e9,
      unpricedCalls: unpriced,
    });
  }
}
