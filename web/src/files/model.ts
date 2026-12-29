import type { WorkspaceFile } from "../api/types.ts";

/** Where a file goes: its own name, under the folder the person named. */
export function pathIn(folder: string, name: string): string {
  return [
    ...folder
      .split("/")
      .map((part) => part.trim())
      .filter(Boolean),
    name,
  ].join("/");
}
/** Whether `folder` stays inside the Workspace's files. */
export function isFolder(folder: string): boolean {
  return (
    !folder.includes("\\") &&
    folder.split("/").every((part) => !/^\.{1,2}$/.test(part.trim()))
  );
}
/** Files whose path holds every word of `query`, in path order. */
export function findFiles(
  files: WorkspaceFile[],
  query: string,
): WorkspaceFile[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  return files
    .filter((file) => {
      const path = file.path.toLowerCase();
      return words.every((word) => path.includes(word));
    })
    .sort((left, right) => left.path.localeCompare(right.path));
}
