import {
  skipToken,
  useQuery,
  useQueryClient,
  type QueryKey,
} from "@tanstack/react-query";
import { useSyncExternalStore } from "react";

/**
 * What somebody is writing. It outlives the form it is written in, and goes
 * away with everything else that was read under the same key.
 */
export const useKept = <T extends string | object>(
  queryKey: QueryKey,
  initial: T,
) => {
  const client = useQueryClient();
  // Without this the cache drops the value a few minutes after the form.
  useQuery({ queryKey, queryFn: skipToken, gcTime: Infinity });
  const read = () => client.getQueryData<T>(queryKey) ?? initial;
  // `useQuery` tells of a change only after the event that made it. Until then
  // React puts the old text back into the field, which moves the cursor and
  // breaks off the conversion of a word.
  const value = useSyncExternalStore(client.getQueryCache().subscribe, read);
  return {
    value,
    /** The newest value, for work that ends long after it began. */
    read,
    write: (next: T) => void client.setQueryData<T>(queryKey, () => next),
  };
};
