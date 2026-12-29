import type { ReactNode } from "react";
import { localized, useCopy } from "../ui";
import { Notice } from "./patterns";
import { Button } from "./ui/button";

const text = localized(
  {
    moved:
      "Someone else saved a change while you were editing. This is what is stored now:",
    keep: "Go on with my changes",
    take: "Discard mine and use this",
  },
  {
    moved:
      "編集している間に、ほかの人かエージェントが先に保存しました。現在保存されている内容は次のとおりです。",
    keep: "自分の変更を残して続ける",
    take: "自分の変更を捨ててこの内容にする",
  },
);

/**
 * A conditional save that lost to an earlier one. Nothing is overwritten until
 * the person has seen the stored value and decided what happens to their own.
 */
export function Conflict({
  children,
  keep,
  take,
}: {
  /** The value stored now. */
  children: ReactNode;
  keep: () => void;
  take: () => void;
}) {
  const copy = useCopy(text);
  return (
    <Notice tone="warning" role="alert">
      <div className="grid min-w-0 gap-2.5">
        <p>{copy.moved}</p>
        {children}
        <div className="flex flex-wrap gap-2">
          <Button type="button" variant="outline" size="sm" onClick={keep}>
            {copy.keep}
          </Button>
          <Button type="button" variant="ghost" size="sm" onClick={take}>
            {copy.take}
          </Button>
        </div>
      </div>
    </Notice>
  );
}
