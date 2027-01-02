import { ChevronRight } from "lucide-react";
import { useId, type ReactNode } from "react";
import { cn } from "../lib/utils";
import { useReveal } from "../use-reveal";

/**
 * One thing of a list. Its row says what it is; opened, it shows everything
 * about it. A button at the end of the row works without opening it.
 */
export const FoldRow = ({
  name,
  mark,
  aside,
  badges,
  note,
  end,
  marked = false,
  open,
  toggle,
  children,
}: {
  name: string;
  /** An icon; the name says what it stands for. */
  mark?: ReactNode;
  /** A few quiet words beside the name. */
  aside?: ReactNode;
  badges?: ReactNode;
  /** One line under the name, which an opened row shows in full. */
  note?: ReactNode;
  end?: ReactNode;
  /** Sets the row apart, for a reason that one of its badges gives. */
  marked?: boolean;
  open: boolean;
  /** Left out when there is nothing more to see. */
  toggle?: () => void;
  children?: ReactNode;
}) => {
  const details = useId();
  const row = useReveal<HTMLElement>(open);
  return (
    <article ref={row} className="min-w-0 scroll-my-4">
      <div
        className={cn(
          "relative flex min-h-12 min-w-0 items-center gap-2.5 px-1.5 py-2 transition-colors duration-150",
          toggle && "hover:bg-accent",
          marked && "bg-brand-soft",
        )}
      >
        {toggle && (
          <ChevronRight
            aria-hidden
            className={cn(
              "size-3.5 shrink-0 text-faint transition-transform duration-150 motion-reduce:transition-none",
              open && "rotate-90",
            )}
          />
        )}
        {mark}
        <div className="grid min-w-0 flex-1 gap-0.5">
          <div className="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1">
            <h3 className="min-w-0 text-[13px] font-medium [overflow-wrap:anywhere]">
              {toggle ? (
                <button
                  type="button"
                  aria-expanded={open}
                  aria-controls={open ? details : undefined}
                  // The whole row opens it, except for what stands above it.
                  className="text-left after:absolute after:inset-0"
                  onClick={toggle}
                >
                  {name}
                </button>
              ) : (
                name
              )}
            </h3>
            {aside && (
              <span className="min-w-0 text-xs text-faint [overflow-wrap:anywhere]">
                {aside}
              </span>
            )}
            {badges}
          </div>
          {note && (
            <p
              className={cn(
                "text-xs text-muted-foreground",
                open ? "max-w-[72ch] [overflow-wrap:anywhere]" : "truncate",
              )}
            >
              {note}
            </p>
          )}
        </div>
        {end && (
          <div className="relative flex shrink-0 items-center gap-2">{end}</div>
        )}
      </div>
      {open && (
        <div
          id={details}
          className="ml-3 grid min-w-0 grid-cols-[minmax(0,1fr)] gap-4 border-l border-border pb-5 pl-4 pt-2"
        >
          {children}
        </div>
      )}
    </article>
  );
};
