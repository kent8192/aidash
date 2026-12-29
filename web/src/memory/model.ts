import type { MemoryNote, NewMemoryNote } from "../api/types.ts";

export const TITLE_MAX = 200;
export const TAG_MAX = 50;
export const TAGS_MAX = 20;

/**
 * Newest first. Who wrote a note does not move it: learned, edited and
 * handwritten notes are suggestions of equal standing.
 */
export function orderNotes(notes: MemoryNote[]): MemoryNote[] {
  return [...notes].sort((left, right) =>
    right.updated_at.localeCompare(left.updated_at),
  );
}
export function parseTags(value: string): string[] {
  return [
    ...new Set(
      value
        .split(/[,、]/)
        .map((tag) => tag.trim())
        .filter(Boolean),
    ),
  ];
}
export function noteDraft(note: MemoryNote | null): NewMemoryNote {
  return {
    title: note?.title ?? "",
    body: note?.body ?? "",
    tags: note?.tags ?? [],
  };
}
