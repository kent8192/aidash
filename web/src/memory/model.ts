import type { FoundNote, MemoryNote, NewMemoryNote } from "../api/types.ts";

export const TITLE_MAX = 200;
export const TAG_MAX = 50;
export const TAGS_MAX = 20;

/** A note on screen; a search does not say who wrote it or where it is from. */
export type ShownNote = FoundNote &
  Partial<Pick<MemoryNote, "source" | "updated_by_kind">>;

/**
 * Newest first. Who wrote a note does not move it: learned, edited and
 * handwritten notes are suggestions of equal standing.
 */
export const orderNotes = (notes: MemoryNote[]): MemoryNote[] => {
  return [...notes].sort((left, right) =>
    right.updated_at.localeCompare(left.updated_at),
  );
};
export const parseTags = (value: string): string[] => {
  return [
    ...new Set(
      value
        .split(/[,、]/)
        .map((tag) => tag.trim())
        .filter(Boolean),
    ),
  ];
};
export const noteDraft = (note: FoundNote | null): NewMemoryNote => {
  return {
    title: note?.title ?? "",
    body: note?.body ?? "",
    tags: note?.tags ?? [],
  };
};
