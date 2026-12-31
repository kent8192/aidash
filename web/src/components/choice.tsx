import type { ReactNode } from "react";
import { cn } from "../lib/utils";

/**
 * One of a few options that need more than a word. The group around it is a
 * `fieldset` whose legend asks the question.
 */
export const Choice = <T extends string>({
  name,
  value,
  chosen,
  onChoose,
  mark,
  title,
  children,
}: {
  name: string;
  value: T;
  chosen: T;
  onChoose: (value: T) => void;
  mark?: ReactNode;
  title: ReactNode;
  /** What choosing it means. */
  children?: ReactNode;
}) => {
  return (
    <label
      className={cn(
        "flex min-w-0 cursor-pointer items-start gap-2 rounded-md border border-border px-3 py-2.5 transition-colors duration-150",
        "hover:border-border-strong has-[:checked]:border-brand-mark has-[:checked]:bg-brand-soft has-[:disabled]:cursor-not-allowed",
        "has-[:focus-visible]:outline-2 has-[:focus-visible]:outline-offset-2 has-[:focus-visible]:outline-ring",
      )}
    >
      <input
        type="radio"
        name={name}
        value={value}
        checked={value === chosen}
        className="mt-[3px] size-3.5 shrink-0 accent-primary outline-none"
        onChange={() => onChoose(value)}
      />
      <span className="grid min-w-0 flex-1 gap-0.5">
        <span className="flex min-w-0 items-center gap-1.5 text-[13px] font-medium">
          {mark}
          <span className="min-w-0 [overflow-wrap:anywhere]">{title}</span>
        </span>
        {children && (
          <span className="text-xs leading-relaxed text-muted-foreground">
            {children}
          </span>
        )}
      </span>
    </label>
  );
};
