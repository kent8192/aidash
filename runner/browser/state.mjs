// Import or export the browser's storage state (cookies and localStorage) over CDP.
//
//   node state.mjs import <cdp-port>   reads the state as JSON from stdin
//   node state.mjs export <cdp-port>   writes the state as JSON to stdout
//
// The state is secret: it is never logged, and failures print only a short reason to stderr.
import { createRequire } from "node:module";

const require = createRequire("/opt/playwright-mcp/package.json");
const { chromium } = require(
  process.env.AIDASH_PLAYWRIGHT_CORE || "playwright-core",
);

const [action, port] = process.argv.slice(2);
if (!["import", "export"].includes(action) || !/^\d{2,5}$/.test(port || "")) {
  console.error("usage: state.mjs import|export <cdp-port>");
  process.exit(2);
}

const readStdin = async () => {
  const chunks = [];
  for await (const chunk of process.stdin) chunks.push(chunk);
  return Buffer.concat(chunks).toString("utf8");
};

const browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`);
try {
  const context = browser.contexts()[0] ?? (await browser.newContext());
  if (action === "import") {
    const state = JSON.parse(await readStdin());
    if (Array.isArray(state.cookies) && state.cookies.length)
      await context.addCookies(state.cookies);
    for (const origin of Array.isArray(state.origins) ? state.origins : []) {
      if (!origin.localStorage?.length) continue;
      // localStorage can only be set from a page of its origin. The page is fulfilled locally, so
      // nothing is fetched and the origin sees no request.
      const page = await context.newPage();
      try {
        await page.route(`${origin.origin}/**`, (route) =>
          route.fulfill({ body: "<html></html>", contentType: "text/html" }),
        );
        await page.goto(origin.origin);
        await page.evaluate((items) => {
          for (const { name, value } of items)
            localStorage.setItem(name, value);
        }, origin.localStorage);
      } finally {
        await page.close();
      }
    }
  } else {
    const state = await context.storageState();
    // Playwright only knows the origins it saw load through this connection, so also read
    // localStorage from every open tab, which covers what the Agent browsed before. An origin
    // no tab shows any more is not read: its saved localStorage stays as it was (a known gap).
    const known = new Map(
      (state.origins ?? []).map((entry) => [entry.origin, entry]),
    );
    for (const page of context.pages()) {
      try {
        const snapshot = await page.evaluate(() => ({
          origin: globalThis.location.origin,
          localStorage: Object.entries(localStorage).map(([name, value]) => ({
            name,
            value,
          })),
        }));
        // An empty one is exported too: it tells the merge that the site cleared its storage
        // (a sign-out), so the saved entries of that origin go.
        if (snapshot.origin !== "null") known.set(snapshot.origin, snapshot);
      } catch {
        // A tab on a page that denies storage access (or is still loading) adds nothing.
      }
    }
    process.stdout.write(
      JSON.stringify({
        cookies: state.cookies ?? [],
        origins: [...known.values()],
      }),
    );
  }
} finally {
  await browser.close();
}
