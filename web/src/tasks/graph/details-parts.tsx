import { useState, type ReactNode } from "react";
import { Button } from "../../components/ui/button";
import { useCopy } from "../../ui";
import type { Picked } from "./canvas";
import { detailsCopy } from "./details-copy";
import type { Story, StoryEvent } from "./story";
import type { Words } from "./words";

/** What every part of the details needs. */
export type DetailsProps = {
  story: Story;
  words: Words;
  /** Nothing that happened later is told. */
  at: number;
  pick: (picked: Picked) => void;
  /** Goes to an event and to the moment when it happened. */
  goTo: (event: StoryEvent) => void;
};

const FIRST = 10;
/** A list that starts short, because a Task can hold thousands of things. */
export function Some<T>({
  items,
  children,
}: {
  items: readonly T[];
  children: (item: T) => ReactNode;
}) {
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
}
