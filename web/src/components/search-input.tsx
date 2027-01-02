import { Search } from "lucide-react";
import type { ComponentProps } from "react";
import { cn } from "../lib/utils";
import { Input } from "./ui/input";

/** A search box named by its placeholder. */
export const SearchInput = ({
  label,
  className,
  ...props
}: Omit<ComponentProps<typeof Input>, "type"> & { label: string }) => {
  return (
    <span className={cn("relative block min-w-0", className)}>
      <Search
        aria-hidden
        className="pointer-events-none absolute left-2.5 top-1/2 size-3.5 -translate-y-1/2 text-faint"
      />
      <Input
        type="search"
        aria-label={label}
        placeholder={label}
        className="pl-8"
        {...props}
      />
    </span>
  );
};
