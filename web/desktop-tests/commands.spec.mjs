import { readFile } from "node:fs/promises";
import { test, expect } from "@playwright/test";

const read = (path) => readFile(new URL(path, import.meta.url), "utf8");
/** The names in the one list that `list` finds in a source file. */
const names = async (path, list, name) => {
  const found = list.exec(await read(path))?.[1];
  if (found === undefined) throw new Error(`No list of commands in ${path}`);
  return [...found.matchAll(name)].map(([, value]) => value).sort();
};

// Tauri refuses a command that one of these lists leaves out, and only in the
// built app: the web client cannot see it, and the Rust code compiles.
test("every native command the client uses is registered and allowed", async () => {
  const registered = await names(
    "../../desktop/src-tauri/src/main.rs",
    /generate_handler!\[([^\]]*)\]/,
    // A command may live in a module of its own, as in `notices::show_waiting`.
    /(\w+)\s*(?:,|$)/g,
  );
  const native = "../../desktop/src-tauri";
  expect(
    await names(`${native}/build.rs`, /\.commands\(&\[([^\]]*)\]/, /"(\w+)"/g),
  ).toEqual(registered);
  const { permissions } = JSON.parse(
    await read(`${native}/capabilities/main.json`),
  );
  expect([...permissions].sort()).toEqual(
    registered.map((command) => `allow-${command.replaceAll("_", "-")}`),
  );
  expect(
    await names(
      "../src/desktop.ts",
      /export const desktop = \{([\s\S]*)\};/,
      /command(?:<[^(]*>)?\(\s*"(\w+)"/g,
    ),
  ).toEqual(registered);
});
