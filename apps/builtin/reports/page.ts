/**
 * The document that loads the styles and scripts, and then the Report.
 *
 * Kept out of `server.ts`: Playwright runs the handler as CommonJS, where a
 * file that names `import.meta` cannot be part of the module graph.
 */
export function readPage(): Promise<string> {
  return Deno.readTextFile(new URL("./static/index.html", import.meta.url));
}
