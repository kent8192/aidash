import { useSyncExternalStore } from "react";

/** Whether a media query matches, for what CSS alone cannot decide. */
export const useMedia = (query: string): boolean => {
  return useSyncExternalStore(
    (onChange) => {
      const media = window.matchMedia(query);
      media.addEventListener("change", onChange);
      return () => media.removeEventListener("change", onChange);
    },
    () => window.matchMedia(query).matches,
  );
};
