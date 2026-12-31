import { cn } from "../lib/utils";
import { SIMPLE_ICON_PATHS } from "../vendor-logos";

/** The provider's bundled logo, or its first letter; never fetched. */
export const ProviderMark = ({
  provider,
  className,
}: {
  provider: string;
  className?: string;
}) => {
  const path = SIMPLE_ICON_PATHS[provider.toLowerCase()];
  if (path)
    return (
      <svg
        viewBox="0 0 24 24"
        aria-hidden
        fill="currentColor"
        className={cn("size-4 shrink-0", className)}
      >
        <path d={path} />
      </svg>
    );
  return (
    <span
      aria-hidden
      className={cn(
        "grid size-4 shrink-0 place-items-center rounded-[4px] bg-muted text-[10px] font-semibold uppercase leading-none text-foreground",
        className,
      )}
    >
      {provider.slice(0, 1) || "?"}
    </span>
  );
};
