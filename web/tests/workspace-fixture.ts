/** Playwright tests of the dashboard in front of the server in memory. */
import { test as base, expect, type Page } from "@playwright/test";
import * as data from "./workspace-data.ts";
import { answer, newWorld, type World } from "./workspace-server.ts";

const CSRF = "fixture-csrf";
/** Puts the page in front of `world`, in English unless a test chose. */
export async function serveWorld(page: Page, world: World): Promise<void> {
  await page.clock.install({ time: data.NOW });
  await page.addInitScript((csrf) => {
    document.cookie = `aidash-csrf=${csrf}`;
    localStorage["aidash-locale"] ??= "en-US";
  }, CSRF);
  await page.route(/^https?:\/\/[^/]+\/(api|auth)\//, async (route) => {
    if (world.down) return route.abort("connectionrefused");
    const request = route.request();
    const url = new URL(request.url());
    const headers = request.headers();
    // A browser session proves each change with its own token.
    if (
      !["GET", "HEAD"].includes(request.method()) &&
      headers["x-aidash-csrf"] !== CSRF
    )
      return route.fulfill({ status: 403, json: { error: "CSRF" } });
    const { route: name, reply } = answer(world, {
      method: request.method(),
      url: url.pathname + url.search,
      headers,
      bytes: request.postDataBuffer(),
    });
    if (world.loseAnswerTo === name) {
      world.loseAnswerTo = null;
      return route.abort("connectionreset");
    }
    await route.fulfill(reply);
  });
}

/** A test in front of a fresh world, where nothing may fail unseen. */
export const test = base.extend<{ world: World }>({
  world: [
    async ({ page }, provide) => {
      const world = newWorld();
      const errors: string[] = [];
      page.on("pageerror", (error) => errors.push(error.message));
      await serveWorld(page, world);
      await provide(world);
      expect(errors).toEqual([]);
      expect(world.unknown).toEqual([]);
    },
    { auto: true },
  ],
});
export { expect };

/** Lets the page's own timers bring it up to date with the world. */
export async function catchUp(page: Page): Promise<void> {
  await page.clock.runFor(11_000);
}
