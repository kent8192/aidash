import { FILE_PREVIEW_BYTE_LIMIT } from "./limits.ts";

/** What JSON is made of: a string, a sign, or a number or a word. */
const TOKEN = /"[^"\\]*(?:\\.[^"\\]*)*"|[{}[\],:]|[^\s{}[\],:"]+/g;

/** Nesting deeper than this would mostly draw spaces. */
const DEEPEST = 200;
/** Indenting many short entries deep inside can make a small file huge. */
const LONGEST = 2 * FILE_PREVIEW_BYTE_LIMIT;

/**
 * JSON with a line for each entry; `null` when it is not valid, nested too
 * deep, or too long that way. Every value stays as it was written: to parse it
 * and write it again would round long numbers and drop keys that occur twice.
 */
export const formatJson = (text: string): string | null => {
  try {
    JSON.parse(text);
  } catch {
    return null;
  }
  const parts: string[] = [];
  let depth = 0;
  let before = "";
  let length = 0;
  const add = (part: string) => {
    parts.push(part);
    length += part.length;
  };
  const line = () => add(`\n${"  ".repeat(depth)}`);
  for (const [token] of text.matchAll(TOKEN)) {
    const opened = before === "{" || before === "[";
    if (token === "}" || token === "]") {
      depth -= 1;
      if (!opened) line();
    } else if (opened || before === ",") line();
    add(token === ":" ? ": " : token);
    if (token === "{" || token === "[") depth += 1;
    if (depth > DEEPEST || length > LONGEST) return null;
    before = token;
  }
  return parts.join("");
};
