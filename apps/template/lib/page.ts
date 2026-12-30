/**
 * Reads the app's own document.
 *
 * A module of its own, loaded only when a page opens: Playwright runs an app's
 * handler as CommonJS, where no loaded file may name `import.meta`.
 */
export function readPage(): Promise<string> {
  return Deno.readTextFile(new URL("../static/index.html", import.meta.url));
}
