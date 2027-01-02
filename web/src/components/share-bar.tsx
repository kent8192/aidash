import { cn } from "../lib/utils";
import type { StatusTone } from "../ui";
import { dotTone } from "./patterns";

/**
 * How a whole is taken up, as a thin bar. The numbers stand beside it in
 * text, so it stays silent for screen readers.
 */
export const ShareBar = ({
  parts,
  className,
}: {
  /** Shares between 0 and 1, from the left. */
  parts: readonly { share: number; tone: StatusTone; faded?: boolean }[];
  className?: string;
}) => {
  return (
    <span
      aria-hidden
      className={cn(
        "flex h-1.5 w-full overflow-hidden rounded-full bg-raised",
        className,
      )}
    >
      {parts.map(({ share, tone, faded }, index) => (
        <span
          key={index}
          style={{ width: `${Math.min(1, Math.max(0, share)) * 100}%` }}
          className={cn("h-full", dotTone[tone], faded && "opacity-40")}
        />
      ))}
    </span>
  );
};
