import { useLayoutEffect, useState, type RefObject } from "react";

/**
 * Whether an element has at least `width` pixels for its content. A panel
 * beside the screen takes room that the size of the window does not show.
 */
export const useWide = (
  element: RefObject<HTMLElement | null>,
  width: number,
): boolean => {
  const [wide, setWide] = useState(false);
  useLayoutEffect(() => {
    const target = element.current;
    if (!target) return;
    const measure = () => setWide(target.clientWidth >= width);
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(target);
    return () => observer.disconnect();
  }, [element, width]);
  return wide;
};
