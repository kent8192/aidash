/** The stored states of one Script tool invocation (#1657 d18). */
export type InvocationStatus =
  | "running"
  | "succeeded"
  | "refused"
  | "failed"
  | "cancelled"
  | "uncertain";

export interface InvocationRecord {
  id: string;
  status: InvocationStatus;
}

/** Polls the history until the invocation `id` has ended, and returns every page
 * to `onPage`. `null` when `active` turned false first. A failed request is
 * tried again, because the script goes on without it; `attempts` failures in a
 * row are reported. */
export async function followInvocation<T extends InvocationRecord>(options: {
  id: string;
  load: () => Promise<T[]>;
  onPage: (page: T[]) => void;
  active: () => boolean;
  wait: () => Promise<void>;
  attempts?: number;
}): Promise<T | null> {
  let failures = 0;
  while (options.active()) {
    try {
      const page = await options.load();
      failures = 0;
      if (!options.active()) return null;
      options.onPage(page);
      const record = page.find((item) => item.id === options.id);
      if (!record)
        throw new Error("The invocation is no longer in the recent history.");
      if (record.status !== "running") return record;
    } catch (error) {
      failures += 1;
      if (failures >= (options.attempts ?? 5)) throw error;
    }
    await options.wait();
  }
  return null;
}
