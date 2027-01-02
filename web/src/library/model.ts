export const libraryKinds = ["files", "memory", "collections"] as const;
/** What a Workspace keeps besides its Tasks. */
export type LibraryKind = (typeof libraryKinds)[number];

/** What the address of the Library can name; without a kind it is the files. */
type LibrarySearch = { kind?: LibraryKind };
export const librarySearch = (
  search: Record<string, unknown>,
): LibrarySearch => {
  const kind = libraryKinds.find((known) => known === search.kind);
  return kind ? { kind } : {};
};
