import { CornerDownLeft } from "lucide-react";
import {
  useId,
  useState,
  type KeyboardEvent,
  type ReactNode,
  type RefObject,
} from "react";
import { onSubmit } from "../components/form";
import { Button } from "../components/ui/button";
import { cn } from "../lib/utils";
import { useTenant } from "../tenants/context";
import { useCopy } from "../ui";
import { configuratorCopy } from "./copy";
import { commandOf, matchingCommands, PROMPT_MAX, type Command } from "./model";

/** Safari ends a composition before the key that ended it arrives. */
const IME_KEY = 229;

/**
 * The prompt line. Enter sends and Shift+Enter starts a new line, as in a
 * terminal; a `/` at its start lists the commands.
 */
export function Composer({
  input,
  value,
  change,
  send,
  disabled,
  notice,
}: {
  input: RefObject<HTMLTextAreaElement | null>;
  value: string;
  change: (value: string) => void;
  send: () => void;
  /** Nothing can be sent now; typing goes on. */
  disabled: boolean;
  /** Why nothing can be sent, in place of the help on keys. */
  notice?: ReactNode;
}) {
  const copy = useCopy(configuratorCopy);
  const { tenant } = useTenant();
  const id = useId();
  const [at, setAt] = useState(0);
  // Escape closes the list until the prompt changes.
  const [dismissed, setDismissed] = useState<string>();
  const matches = dismissed === value ? [] : matchingCommands(value);
  const active = matches[Math.min(at, matches.length - 1)];
  const command = commandOf(value);
  const guide =
    command === "workspace"
      ? copy.workspaceGuide[tenant.kind]
      : command && copy.commandGuide[command];
  const option = (name: Command) => `${id}-${name}`;

  const complete = (name: Command) => {
    change(`/${name} `);
    setAt(0);
    input.current?.focus();
  };
  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    // While a word is being converted, every key belongs to the IME.
    if (event.nativeEvent.isComposing || event.keyCode === IME_KEY) return;
    const { key, shiftKey } = event;
    if (active) {
      const step = key === "ArrowDown" ? 1 : key === "ArrowUp" ? -1 : 0;
      if (step !== 0) {
        const from = matches.indexOf(active);
        setAt((from + step + matches.length) % matches.length);
      } else if (key === "Tab" || (key === "Enter" && !shiftKey))
        complete(active);
      else if (key === "Escape") setDismissed(value);
      else return;
      event.preventDefault();
    } else if (key === "Enter" && !shiftKey) {
      event.preventDefault();
      if (!disabled) send();
    }
  };
  return (
    <form
      className="relative grid gap-1.5"
      onSubmit={onSubmit(() => {
        if (!disabled) send();
      })}
    >
      {active && (
        <ul
          id={`${id}-commands`}
          role="listbox"
          aria-label={copy.commands}
          className="absolute inset-x-0 bottom-full z-10 mb-1.5 max-h-72 overflow-y-auto rounded-lg border border-border-strong bg-popover p-1 shadow-overlay"
        >
          {matches.map((name, index) => (
            // The textarea keeps the focus and handles every key.
            // eslint-disable-next-line jsx-a11y/click-events-have-key-events
            <li
              key={name}
              id={option(name)}
              role="option"
              aria-selected={name === active}
              className={cn(
                "flex cursor-pointer items-baseline gap-3 rounded-md px-2.5 py-1.5 text-xs",
                name === active && "bg-accent",
              )}
              onMouseMove={() => setAt(index)}
              onMouseDown={(event) => event.preventDefault()}
              onClick={() => complete(name)}
            >
              <span
                className={cn(
                  "w-24 shrink-0 font-mono text-[13px]",
                  name === active ? "text-brand" : "text-foreground",
                )}
              >
                /{name}
              </span>
              <span className="min-w-0 text-muted-foreground">
                {copy.commandHelp[name]}
              </span>
            </li>
          ))}
        </ul>
      )}
      <div className="flex min-w-0 items-end gap-2 rounded-md border border-input bg-surface py-1.5 pl-3 pr-1.5 transition-colors focus-within:border-brand-line focus-within:outline-2 focus-within:outline-brand-line hover:border-edge">
        <span
          aria-hidden
          className="select-none self-start font-mono text-[13px] font-semibold leading-7 text-brand"
        >
          ❯
        </span>
        <textarea
          ref={input}
          rows={1}
          value={value}
          maxLength={PROMPT_MAX}
          aria-label={copy.prompt}
          aria-describedby={`${id}-help`}
          aria-autocomplete="list"
          aria-controls={active && `${id}-commands`}
          aria-activedescendant={active && option(active)}
          placeholder={copy.placeholder}
          spellCheck={false}
          className="max-h-[40vh] min-w-0 flex-1 resize-none bg-transparent py-1 text-[13px] leading-5 text-foreground outline-none [field-sizing:content] placeholder:text-faint"
          onChange={(event) => {
            change(event.target.value);
            setAt(0);
          }}
          onKeyDown={onKeyDown}
        />
        <Button
          type="submit"
          size="icon"
          className="size-7 shrink-0"
          aria-label={copy.send}
          disabled={disabled || !value.trim()}
        >
          <CornerDownLeft aria-hidden />
        </Button>
      </div>
      <p id={`${id}-help`} className="px-0.5 text-[11px] text-faint">
        {notice ?? guide ?? copy.keys}
      </p>
    </form>
  );
}
