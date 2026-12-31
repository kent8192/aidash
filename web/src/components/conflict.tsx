import type { ReactNode } from "react";
import { localized, useCopy } from "../ui";
import { Notice } from "./patterns";
import { Button } from "./ui/button";

const text = localized(
  {
    moved:
      "A newer version was saved while you were editing. Current stored content:",
    keep: "Keep my edits",
    take: "Use latest version",
  },
  {
    moved:
      "編集中に他のユーザーまたはエージェントによって更新されました。最新の保存内容:",
    keep: "自分の編集を維持して続行",
    take: "最新の内容を反映する",
  },
);

/**
 * A conditional save that lost to an earlier one. Nothing is overwritten until
 * the person has seen the stored value and decided what happens to their own.
 */
export const Conflict = ({
  children,
  keep,
  take,
}: {
  /** The value stored now. */
  children: ReactNode;
  keep: () => void;
  take: () => void;
}) => {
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
};
