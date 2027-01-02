export type PatchLine = {
  kind: "added" | "removed" | "place" | "same";
  text: string;
};

/** Tells the lines of a unified diff, or of a bare patch, apart. */
export const patchLines = (patch: string): PatchLine[] => {
  const texts = patch.replace(/\n$/, "").split("\n");
  const lines: PatchLine[] = [];
  let inHunk = false;
  while (lines.length < texts.length) {
    const at = lines.length;
    const text = texts[at];
    const next = texts[at + 1] ?? "";
    // Inside a hunk, a removed `-- comment` looks like the name of a file.
    const namesFiles =
      text.startsWith("--- ") &&
      next.startsWith("+++ ") &&
      (!inHunk || (texts[at + 2] ?? "").startsWith("@@"));
    if (namesFiles) {
      lines.push({ kind: "place", text }, { kind: "place", text: next });
      inHunk = false;
    } else if (/^(@@|diff |index |\*\*\* )/.test(text)) {
      lines.push({ kind: "place", text });
      inHunk = text.startsWith("@@");
    } else if (text.startsWith("+")) lines.push({ kind: "added", text });
    else if (text.startsWith("-")) lines.push({ kind: "removed", text });
    else lines.push({ kind: "same", text });
  }
  return lines;
};
