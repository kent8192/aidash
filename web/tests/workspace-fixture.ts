/** Playwright tests of the dashboard in front of the server in memory. */
import { createServer, type Server, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import {
  test as base,
  expect,
  type Page,
  type Request,
} from "@playwright/test";
import { furnishedWorld } from "./furnished-world.ts";
import * as data from "./workspace-data.ts";
import {
  answer,
  newWorld,
  personalWorld,
  type Sent,
  type World,
} from "./workspace-server.ts";

const CSRF = "fixture-csrf";
const sentBy = (request: Request): Sent => {
  const url = new URL(request.url());
  return {
    method: request.method(),
    url: url.pathname + url.search,
    headers: request.headers(),
    bytes: request.postDataBuffer(),
  };
};
/** Puts the page in front of `world`, in English unless a test chose. */
export const serveWorld = async (page: Page, world: World): Promise<void> => {
  await page.clock.install({ time: data.NOW });
  await page.addInitScript((csrf) => {
    document.cookie = `aidash-csrf=${csrf}`;
    localStorage["aidash-locale"] ??= "en-US";
  }, CSRF);
  await page.route(/^https?:\/\/[^/]+\/(api|auth)\//, async (route) => {
    if (world.down) return route.abort("connectionrefused");
    const sent = sentBy(route.request());
    // A browser session proves each change with its own token; the desktop
    // app sends its credential with every request instead.
    if (
      !["GET", "HEAD"].includes(sent.method) &&
      !sent.headers.authorization?.startsWith("Bearer ") &&
      sent.headers["x-aidash-csrf"] !== CSRF
    )
      return route.fulfill({ status: 403, json: { error: "CSRF" } });
    const { route: name, reply } = answer(world, sent);
    if (world.loseAnswerTo === name) {
      world.loseAnswerTo = null;
      return route.abort("connectionreset");
    }
    await route.fulfill(reply);
  });
};

/** A streaming answer whose events reach the page when a test says so. */
export type PacedAnswer = {
  /** Lets everything through up to the next event of this name. */
  until: (event: string) => Promise<void>;
  /** Lets the rest through and ends the answer. */
  finish: () => Promise<void>;
};
/**
 * Answers the next streaming request to `path` over a real connection.
 * `route.fulfill` would hand over the whole answer at once.
 */
const paceAnswer = async (
  page: Page,
  world: World,
  server: Server,
  path: RegExp,
): Promise<PacedAnswer> => {
  let frames: string[] = [];
  const connected = new Promise<ServerResponse>((resolve) =>
    server.once("request", (_request, response) => {
      response.writeHead(200, { "content-type": "text/event-stream" });
      response.flushHeaders();
      resolve(response);
    }),
  );
  await new Promise<void>((resolve) =>
    server.listen(0, "127.0.0.1", () => resolve()),
  );
  const { port } = server.address() as AddressInfo;
  await page.route(path, async (route) => {
    const sent = sentBy(route.request());
    if (sent.headers.accept !== "text/event-stream") return route.fallback();
    const { reply } = answer(world, sent);
    frames = reply.body.toString().split(/(?<=\n\n)/);
    await route.continue({ url: `http://127.0.0.1:${port}/` });
  });
  return {
    until: async (event) => {
      const response = await connected;
      const last = frames.findIndex((frame) =>
        frame.includes(`event: ${event}\n`),
      );
      if (last < 0) throw new Error(`The answer has no further "${event}"`);
      response.write(frames.splice(0, last + 1).join(""));
    },
    finish: async () => {
      (await connected).end(frames.splice(0).join(""));
    },
  };
};

const worlds = {
  /** A Personal Tenant and a Shared one, each with a working Agent. */
  shared: newWorld,
  /** One person alone, with one Workspace. */
  personal: personalWorld,
  /** The Shared Tenant with at least one of everything. */
  furnished: furnishedWorld,
};

/** A test in front of a fresh world, where nothing may fail unseen. */
export const test = base.extend<{
  start: keyof typeof worlds;
  /** Hosts that a test leaves Aidash for on purpose. */
  leavesFor: string;
  world: World;
  pace: (path: RegExp) => Promise<PacedAnswer>;
}>({
  start: ["shared", { option: true }],
  leavesFor: ["", { option: true }],
  world: [
    async ({ page, context, start, leavesFor }, provide) => {
      const world = worlds[start]();
      const problems: string[] = [];
      page.on("pageerror", (error) => problems.push(error.message));
      page.on("console", (message) => {
        // The browser itself notes each refused request, which tests ask for.
        if (
          message.type() === "error" &&
          !message.text().startsWith("Failed to load resource")
        )
          problems.push(message.text());
      });
      context.on("request", (request) => {
        const { protocol, hostname } = new URL(request.url());
        if (
          protocol.startsWith("http") &&
          hostname !== "127.0.0.1" &&
          hostname !== leavesFor
        )
          problems.push(`Request to ${hostname}`);
      });
      await serveWorld(page, world);
      await provide(world);
      expect(problems).toEqual([]);
      expect(world.unknown).toEqual([]);
    },
    { auto: true },
  ],
  pace: async ({ page, world }, provide) => {
    const servers: Server[] = [];
    await provide((path) => {
      const server = createServer();
      servers.push(server);
      return paceAnswer(page, world, server, path);
    });
    for (const server of servers) {
      server.closeAllConnections();
      server.close();
    }
  },
});
export { expect };

/** What the page sent to one route, in order. */
export const sentTo = (world: World, route: string): unknown[] =>
  world.requests
    .filter((request) => request.route === route)
    .map(({ body }) => body);

/** Lets the page's own timers bring it up to date with the world. */
export const catchUp = async (page: Page): Promise<void> => {
  await page.clock.runFor(11_000);
};
