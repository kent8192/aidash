import type { WorkspaceFile } from "../api/types.ts";
import { matcher } from "../search.ts";

/** Where a file goes: its own name, under the folder the person named. */
export const pathIn = (folder: string, name: string): string => {
  return [
    ...folder
      .split("/")
      .map((part) => part.trim())
      .filter(Boolean),
    name,
  ].join("/");
};
/** Whether `folder` stays inside the Workspace's files. */
export const isFolder = (folder: string): boolean => {
  return (
    !folder.includes("\\") &&
    folder.split("/").every((part) => !/^\.{1,2}$/.test(part.trim()))
  );
};
/** Files whose path holds every word of `query`, in path order. */
export const findFiles = (
  files: WorkspaceFile[],
  query: string,
): WorkspaceFile[] => {
  const finds = matcher(query);
  return files
    .filter(({ path }) => finds(path))
    .sort((left, right) => left.path.localeCompare(right.path));
};
