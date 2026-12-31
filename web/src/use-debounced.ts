import { useEffect, useState } from "react";

/** `value` once it has stayed the same for a moment, to search by. */
export const useDebounced = (value: string, delayMs = 250): string => {
  const [settled, setSettled] = useState(value);
  useEffect(() => {
    const timer = setTimeout(() => setSettled(value), delayMs);
    return () => clearTimeout(timer);
  }, [value, delayMs]);
  return settled;
};
