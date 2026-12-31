import { cn } from "../lib/utils";

/** One choice out of a few that narrow a list down, as a row of buttons. */
export const FilterTabs = <T extends string>({
  label,
  options,
  value,
  onChange,
}: {
  label: string;
  options: readonly { value: T; label: string; count?: number }[];
  value: T;
  onChange: (value: T) => void;
}) => {
  return (
    <div role="group" aria-label={label} className="flex flex-wrap gap-1">
      {options.map((option) => (
        <button
          key={option.value}
          type="button"
          aria-pressed={option.value === value}
          onClick={() => onChange(option.value)}
          className={cn(
            "inline-flex h-7 items-center gap-1.5 rounded-md border border-transparent px-2.5 text-xs font-medium text-muted-foreground transition-colors duration-150 hover:bg-accent hover:text-foreground",
            "aria-pressed:border-border aria-pressed:bg-raised aria-pressed:text-foreground",
          )}
        >
          {option.label}
          {option.count !== undefined && (
            <span className="font-mono text-[11px] text-faint tabular">
              {option.count}
            </span>
          )}
        </button>
      ))}
    </div>
  );
};
