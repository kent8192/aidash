import { readdir, readFile } from "node:fs/promises";
import { test, expect } from "@playwright/test";
import { japaneseErrors } from "../src/desktop-errors.ts";

const native = new URL("../../desktop/src-tauri/src/", import.meta.url);

/** Sentences that the native side writes for somebody else than the window. */
const elsewhere = [
  // Pages that the browser shows after a sign-in.
  /^(Sign-in|Authorization) received\. Return to Aidash Desktop\.$/,
  /^Invalid (sign-in|Plan|External Agent) callback\.$/,
  // What a native process says when it cannot start or answer at all.
  /^HTTP\/1\.1 /,
  /^\d{3} /,
  /^(build|run|prepare) /,
  /^The e2e WebDriver feature /,
  // A variable of the build.
  /^CARGO_/,
];
/** Every sentence in the shipped part of a source file, and every code. */
const sentences = (source) => {
  const shipped = source
    .split(/^#\[cfg\(test\)\]$/m)[0]
    .replaceAll(/^\s*\/\/.*$/gm, "");
  return [...shipped.matchAll(/"((?:[^"\\]|\\.)*)"/g)]
    .map(([, text]) => text)
    .filter((text) => /^[A-Z][A-Z_]+_[A-Z]+$/.test(text) || text.includes(" "))
    .filter((text) => !elsewhere.some((pattern) => pattern.test(text)))
    .map((text) => text.replaceAll(/\{[^}]*\}/g, "{}"));
};

// The app's own texts change with the language; an error that nobody
// translated would be the one English sentence on a Japanese screen.
test("every error of the native side has a translation, and none is left over", async () => {
  const files = (await readdir(native)).filter(
    (name) => name.endsWith(".rs") && name !== "e2e.rs",
  );
  const spoken = await Promise.all(
    files.map(async (name) =>
      sentences(await readFile(new URL(name, native), "utf8")),
    ),
  );
  expect([...new Set(spoken.flat())].sort()).toEqual(
    Object.keys(japaneseErrors).sort(),
  );
});
