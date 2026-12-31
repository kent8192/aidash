import type {
  Script,
  ScriptExample,
  ScriptLanguage,
  ScriptReplay,
} from "../api/types.ts";
import { parseJson, prettyJson } from "../json.ts";

export const SCRIPT_MAX_BYTES = 64 * 1024;

/** Two versions of a Script are two programs, so its version belongs to it. */
export const scriptLabel = ({ name, version }: Script): string => {
  return `${name} v${version}`;
};

export const languageNames: Record<ScriptLanguage, string> = {
  python: "Python",
  typescript: "TypeScript",
  shell: "Shell",
};
/** The smallest Script in each language: one JSON value in, one out. */
export const starters: Record<ScriptLanguage, string> = {
  python: `from aidash import run_script


def main(value):
    return value


run_script(main)
`,
  typescript: `import { runScript } from "aidash";

await runScript((input) => input);
`,
  shell: `# Reads one JSON value and writes one.
cat
`,
};
/** Another language brings its own starter, unless the person wrote something. */
export const sourceFor = (
  language: ScriptLanguage,
  written: string,
): string => {
  const untouched =
    written.trim() === "" || Object.values(starters).includes(written);
  return untouched ? starters[language] : written;
};
export const fitsSource = (source: string): boolean => {
  return new TextEncoder().encode(source).length <= SCRIPT_MAX_BYTES;
};

/** What the aidash module offers a Script that declares it. */
export const scriptEffects = [
  "records:read",
  "records:write",
  "aidash:tasks",
  "aidash:files",
  "aidash:members",
  "aidash:agents",
  "aidash:duties",
  "aidash:usage",
  "scripts:invoke",
] as const;
export type ScriptEffect = (typeof scriptEffects)[number];
const CALLS = "external:";
/** The effect that lets a Script call one Connection by its name. */
export const callEffect = (service: string): string => {
  return CALLS + service;
};
export const calledService = (effect: string): string | null => {
  return effect.startsWith(CALLS) ? effect.slice(CALLS.length) : null;
};
/**
 * What a Script can say about a repeated call. One that writes is no read,
 * even when another Script does the writing.
 */
export const replaysFor = (effects: readonly string[]): ScriptReplay[] => {
  const repeats: ScriptReplay[] = ["idempotent", "unsafe"];
  return effects.includes("records:write") || effects.includes("scripts:invoke")
    ? repeats
    : ["read_only", ...repeats];
};

/** An example as its fields hold it. */
export type ExampleDraft = {
  name: string;
  input: string;
  ends: "output" | "error";
  /** JSON for an output, plain words for an error. */
  expected: string;
};
/** The fields of an example that a Script already has. */
export const draftOf = (example: ScriptExample): ExampleDraft => {
  const { name } = example;
  const input = prettyJson(example.input);
  return "expected_error" in example
    ? { name, input, ends: "error", expected: example.expected_error }
    : {
        name,
        input,
        ends: "output",
        expected: prettyJson(example.expected_output),
      };
};
const exampleOf = (draft: ExampleDraft): ScriptExample | undefined => {
  const name = draft.name.trim();
  const input = parseJson(draft.input);
  if (!name || input === undefined) return undefined;
  if (draft.ends === "error") {
    const expected_error = draft.expected.trim();
    return expected_error ? { name, input, expected_error } : undefined;
  }
  const expected_output = parseJson(draft.expected);
  return expected_output === undefined
    ? undefined
    : { name, input, expected_output };
};
/** The examples to send, once there is one and every one of them is whole. */
export const examplesOf = (
  drafts: ExampleDraft[],
): ScriptExample[] | undefined => {
  const examples = drafts
    .map(exampleOf)
    .filter((example) => example !== undefined);
  return examples.length > 0 && examples.length === drafts.length
    ? examples
    : undefined;
};
