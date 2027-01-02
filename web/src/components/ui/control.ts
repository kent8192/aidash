/** Shared surface for text-entry controls (input, textarea, native select). */
export const controlClass =
  "w-full min-w-0 rounded-md border border-input bg-surface px-2.5 text-[13px] text-foreground transition-colors placeholder:text-faint hover:border-edge focus-visible:border-brand-line focus-visible:outline-2 focus-visible:outline-offset-0 focus-visible:outline-brand-line aria-[invalid=true]:border-destructive/70 disabled:cursor-not-allowed disabled:opacity-50";

/** One frame around a text box and the buttons that belong to it. */
export const composerClass =
  "grid min-w-0 rounded-lg border border-input bg-surface transition-colors hover:border-edge focus-within:border-brand-line focus-within:outline-2 focus-within:outline-brand-line";
/** The text box in it, which grows with what it holds. */
export const composerInputClass =
  "min-w-0 resize-none bg-transparent text-[13px] leading-relaxed text-foreground outline-none [field-sizing:content] placeholder:text-faint";
