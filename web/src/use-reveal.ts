import { useEffect, useRef, type RefObject } from "react";

/** Scrolls an element into view once it is the one that the address names. */
export const useReveal = <T extends HTMLElement>(
  named: boolean,
): RefObject<T | null> => {
  const element = useRef<T>(null);
  useEffect(() => {
    if (named) element.current?.scrollIntoView({ block: "nearest" });
  }, [named]);
  return element;
};
