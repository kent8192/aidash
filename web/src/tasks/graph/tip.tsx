import { useLayoutEffect, useRef } from "react";
import { createPortal } from "react-dom";

type Tip = {
  /** Where the pointer is in the window. */
  x: number;
  y: number;
  time?: string;
  title: string;
  lines: string[];
};

const AWAY = 14;
const MARGIN = 8;

/** A few words beside the pointer. All of them are also said elsewhere. */
export const TipCard = ({ tip }: { tip: Tip }) => {
  const card = useRef<HTMLDivElement>(null);
  const { x, y, time, title, lines } = tip;
  useLayoutEffect(() => {
    const element = card.current;
    if (!element) return;
    const { offsetWidth: width, offsetHeight: height } = element;
    const right = x + AWAY + width <= window.innerWidth - MARGIN;
    const left = right ? x + AWAY : x - AWAY - width;
    const top = Math.min(window.innerHeight - MARGIN - height, y + AWAY);
    element.style.transform = `translate(${Math.max(MARGIN, left)}px, ${Math.max(MARGIN, top)}px)`;
  });
  return createPortal(
    <div
      ref={card}
      aria-hidden
      className="pointer-events-none fixed left-0 top-0 z-50 grid max-w-72 gap-0.5 rounded-md border border-border-strong bg-popover px-2.5 py-1.5 text-xs text-popover-foreground shadow-overlay"
    >
      {time && <span className="font-mono text-[11px] text-faint">{time}</span>}
      <span className="font-medium [overflow-wrap:anywhere]">{title}</span>
      {lines.map((line) => (
        <span
          key={line}
          className="line-clamp-3 text-muted-foreground [overflow-wrap:anywhere]"
        >
          {line}
        </span>
      ))}
    </div>,
    document.body,
  );
};
