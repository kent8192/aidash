import { readFile } from "node:fs/promises";

/** `/_aidash/bridge.js` as the Preview gateway serves it to an app's page. */
export async function bridgeScript(dashboard: string): Promise<string> {
  const script = await readFile(
    new URL(
      "../../crates/aidash-integrations/src/preview/bridge.js",
      import.meta.url,
    ),
    "utf8",
  );
  return script
    .replace("__ALLOWED_ORIGIN__", JSON.stringify(dashboard))
    .replace("__NAMED_EVENTS__", JSON.stringify(["data_change"]));
}
