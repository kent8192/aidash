/**
 * How Reports asks the App API (#1868 d1).
 *
 * The App Server and the bundled Report Router share the modules here, so a
 * notice is always about the same Report the person sees. Each read carries the
 * caller's own token: Aidash decides what is in view, and nothing here widens
 * it or stops at a first page.
 */

import { AppApiClient, AppApiError } from "../lib/app_api.ts";

export const PAGE_SIZE = 1000;
export const BATCH_SIZE = 25;
const PAGING_ATTEMPTS = 3;

/** The App API as one caller sees it. */
export interface AppApi {
  graphql<T>(query: string, variables?: Record<string, unknown>): Promise<T>;
}

export function createAppApi(client: AppApiClient, token: string): AppApi {
  return {
    graphql: (query, variables) => client.graphql(token, query, variables),
  };
}

export interface Page<T> {
  items: T[];
  total: number;
}

/**
 * Reads every page. The list may change between two pages, so the pages only
 * count once they add up to the total the last one names; otherwise the whole
 * read starts again, and after a few attempts fails rather than fall short.
 */
export async function readAll<T>(
  what: string,
  idOf: (item: T) => string,
  fetchPage: (limit: number, offset: number) => Promise<Page<T>>,
): Promise<T[]> {
  for (let attempt = 0; attempt < PAGING_ATTEMPTS; attempt += 1) {
    const found = new Map<string, T>();
    let offset = 0;
    while (true) {
      const page = await fetchPage(PAGE_SIZE, offset);
      for (const item of page.items) found.set(idOf(item), item);
      offset += page.items.length;
      if (offset >= page.total) {
        if (found.size === page.total) return [...found.values()];
        break;
      }
      if (page.items.length === 0) break;
    }
  }
  throw new AppApiError(
    `The list of ${what} kept changing while it was read. Try again.`,
    "UPSTREAM",
    502,
  );
}

/** Runs one aliased query per batch of `items`; `alias` names each field. */
export async function inBatches<I, R>(
  client: AppApi,
  name: string,
  items: readonly I[],
  field: (index: number) => {
    args: string;
    body: string;
    variables: (item: I) => Record<string, unknown>;
    types: Record<string, string>;
  },
): Promise<R[]> {
  const results: R[] = [];
  for (let start = 0; start < items.length; start += BATCH_SIZE) {
    const batch = items.slice(start, start + BATCH_SIZE);
    const declarations: string[] = [];
    const fields: string[] = [];
    const variables: Record<string, unknown> = {};
    batch.forEach((item, i) => {
      const spec = field(i);
      for (const [key, type] of Object.entries(spec.types)) {
        declarations.push(`$${key}${i}: ${type}`);
      }
      for (const [key, value] of Object.entries(spec.variables(item))) {
        variables[`${key}${i}`] = value;
      }
      fields.push(`f${i}: ${spec.args} { ${spec.body} }`);
    });
    const data = await client.graphql<Record<string, R>>(
      `query ${name}(${declarations.join(", ")}) { ${fields.join("\n")} }`,
      variables,
    );
    batch.forEach((_, i) => results.push(data[`f${i}`]));
  }
  return results;
}

export function isPlainObject(
  value: unknown,
): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
