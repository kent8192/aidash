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

/** The invocation is gone, or its reader may no longer see it. */
export class InvocationGone extends Error {
  constructor() {
    super("The invocation can no longer be read.");
  }
}

/** Asks for one invocation until it has ended, and returns its record. `load`
 * looks it up by its ID, so finding nothing is final: it throws
 * `InvocationGone`. `null` when `active` turned false first. A failed request is
 * tried again, because the script goes on without it; `attempts` failures in a
 * row are reported. */
export async function followInvocation<T extends InvocationRecord>(options: {
  load: () => Promise<T | undefined>;
  active: () => boolean;
  wait: () => Promise<void>;
  attempts?: number;
}): Promise<T | null> {
  let failures = 0;
  while (options.active()) {
    let record: T | undefined;
    let answered = false;
    try {
      record = await options.load();
      answered = true;
    } catch (error) {
      if (!options.active()) return null;
      failures += 1;
      if (failures >= (options.attempts ?? 5)) throw error;
    }
    if (!options.active()) return null;
    if (answered) {
      if (!record) throw new InvocationGone();
      if (record.status !== "running") return record;
      failures = 0;
    }
    await options.wait();
  }
  return null;
}
