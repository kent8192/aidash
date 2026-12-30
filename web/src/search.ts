/**
 * Finds what holds every typed word, in any order and in any of its texts.
 * Nothing typed finds everything.
 */
export function matcher(
  query: string,
): (...texts: (string | null | undefined)[]) => boolean {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  return (...texts) => {
    const text = texts.filter(Boolean).join("\n").toLowerCase();
    return words.every((word) => text.includes(word));
  };
}
