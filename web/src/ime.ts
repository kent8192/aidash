import type { KeyboardEvent } from "react";

/** Safari ends a composition before the key that ended it arrives. */
const IME_KEY = 229;

/** While a word is being converted, every key belongs to the IME. */
export const inComposition = (event: KeyboardEvent): boolean => {
  return event.nativeEvent.isComposing || event.keyCode === IME_KEY;
};
