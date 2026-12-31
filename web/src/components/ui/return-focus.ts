import { useRef } from "react";

type Handlers = {
  onOpenAutoFocus?: (event: Event) => void;
  onCloseAutoFocus?: (event: Event) => void;
};

/**
 * Radix gives focus back to the trigger of a dialog. Dialogs that open from
 * state have none, so this remembers what had focus before. When that is gone,
 * such as the row that was just deleted, focus goes to the main content.
 */
export const useReturnFocus = ({
  onOpenAutoFocus,
  onCloseAutoFocus,
}: Handlers): Required<Handlers> => {
  const before = useRef<Element | null>(null);
  return {
    onOpenAutoFocus(event) {
      before.current = document.activeElement;
      onOpenAutoFocus?.(event);
    },
    onCloseAutoFocus(event) {
      onCloseAutoFocus?.(event);
      if (event.defaultPrevented) return;
      event.preventDefault();
      const target = before.current?.isConnected
        ? before.current
        : document.getElementById("main");
      if (target instanceof HTMLElement) target.focus({ preventScroll: true });
    },
  };
};
