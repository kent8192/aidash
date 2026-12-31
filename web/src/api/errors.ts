/** `ApiError` seen structurally, so pure rules need no transport. */
type Answered = {
  status: number;
  responseReceived: boolean;
  detail: Record<string, unknown>;
};
const answered = (error: unknown): Answered | null => {
  return error instanceof Error &&
    (error as Partial<Answered>).responseReceived === true
    ? (error as Error & Answered)
    : null;
};
export const statusOf = (error: unknown): number | null => {
  return answered(error)?.status ?? null;
};
/** The fields of the error body; empty when no answer arrived. */
export const detailOf = (error: unknown): Record<string, unknown> => {
  return answered(error)?.detail ?? {};
};
export const messageOf = (error: unknown): string => {
  return error instanceof Error ? error.message : String(error);
};
/**
 * Sends one logical request under one idempotency key. A repeat after a lost
 * response keeps the key, so it cannot take effect twice; changed content, or
 * a repeat after an answer, is a new request.
 */
export const idempotentSender = (createKey = () => crypto.randomUUID()) => {
  let unanswered: { content: string; key: string } | null = null;
  return async <T>(
    content: unknown,
    request: (key: string) => Promise<T>,
  ): Promise<T> => {
    const text = JSON.stringify(content);
    if (unanswered?.content !== text)
      unanswered = { content: text, key: createKey() };
    try {
      const result = await request(unanswered.key);
      unanswered = null;
      return result;
    } catch (error) {
      const status = statusOf(error);
      if (status !== null && status < 500) unanswered = null;
      throw error;
    }
  };
};
