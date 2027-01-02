/**
 * One screen in the rail: a square with an icon, and a row with its label once
 * there is room for it.
 */
export const railItem =
  "relative flex size-10 shrink-0 items-center justify-center gap-2.5 rounded-md text-[13px] text-muted-foreground transition-colors duration-150 hover:bg-surface hover:text-foreground aria-expanded:bg-surface aria-expanded:text-foreground xl:h-8 xl:w-full xl:justify-start xl:px-2 [&_svg]:size-[18px] [&_svg]:shrink-0 xl:[&_svg]:size-4";
/** Added to the rail item of the open screen. */
export const railCurrent =
  "bg-raised text-brand before:absolute before:inset-y-[11px] before:-left-2 before:w-0.5 before:rounded-r-sm before:bg-brand-mark hover:bg-raised hover:text-brand xl:before:inset-y-[7px]";
/** One row of a flyout or of the phone menu. */
export const menuItem =
  "flex h-8 w-full items-center gap-2.5 rounded-md px-2 text-left text-[13px] text-foreground transition-colors duration-150 hover:bg-accent aria-[current=page]:bg-brand-soft [&_svg]:size-[15px] [&_svg]:shrink-0 [&_svg]:text-muted-foreground";
