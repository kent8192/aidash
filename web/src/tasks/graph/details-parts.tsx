import { useState, type ReactNode } from "react";
import type { Fact } from "../../components/patterns";
import { Button } from "../../components/ui/button";
import { formatBytes, formatCredits } from "../../format";
import { useCopy, useI18n } from "../../ui";
import type { Picked } from "./canvas";
import { detailsCopy } from "./details-copy";
import type { Story, StoryEvent } from "./story";
import type { Used } from "./turns";
import type { Words } from "./words";

/** What every part of the details needs. */
export type DetailsProps = {
  story: Story;
  words: Words;
  /** Nothing that happened later is told. */
  at: number;
  /** Whether that is the present of a Task that still goes on. */
  live: boolean;
  pick: (picked: Picked) => void;
  /** Goes to an event and to the moment when it happened. */
  goTo: (event: StoryEvent) => void;
};

const FIRST = 10;
/** A list that starts short, because a Task can hold thousands of things. */
export const Some = <T,>({
  items,
  children,
}: {
  items: readonly T[];
  children: (item: T) => ReactNode;
}) => {
  const copy = useCopy(detailsCopy);
  const [shown, setShown] = useState(FIRST);
  const hidden = items.length - shown;
  return (
    <>
      <ul className="grid min-w-0 divide-y divide-border">
        {items.slice(0, shown).map(children)}
      </ul>
      {hidden > 0 && (
        <Button
          type="button"
          variant="ghost"
          size="sm"
          className="justify-self-start"
          onClick={() => setShown(shown + 5 * FIRST)}
        >
          {copy.more(Math.min(hidden, 5 * FIRST))}
        </Button>
      )}
    </>
  );
};

/** A node by its name, which leads to its own details. */
export const NodeLink = ({
  id,
  pick,
  children,
}: {
  id: string;
  pick: DetailsProps["pick"];
  children: ReactNode;
}) => {
  return (
    <button
      type="button"
      onClick={() => pick({ id })}
      className="max-w-full truncate text-left underline decoration-border-strong underline-offset-4 transition-colors hover:text-brand"
    >
      {children}
    </button>
  );
};

/** What was used, as far as anyone counted it. */
export const useUsedFacts = (): ((used: Used) => Fact[]) => {
  const copy = useCopy(detailsCopy);
  const { locale } = useI18n();
  const count = new Intl.NumberFormat(locale);
  return ({ calls, input, output, bytes, cost }) => [
    [copy.calls, count.format(calls), true],
    [copy.input, count.format(input), true],
    [copy.output, count.format(output), true],
    ...(bytes > 0
      ? [[copy.read, formatBytes(bytes, locale), true] as const]
      : []),
    ...(cost > 0
      ? [[copy.cost, formatCredits(cost, locale), true] as const]
      : []),
  ];
};
