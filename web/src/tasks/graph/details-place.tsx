import type { ReactNode } from "react";
import { createPortal } from "react-dom";
import { Sheet, SheetContent, SheetTitle } from "../../components/ui/sheet";
import { useCopy, useI18n } from "../../ui";
import { detailsCopy } from "./details-copy";

/** Puts details beside the work, or above it where there is no room. */
export const DetailsPlace = ({
  pane,
  raised,
  setRaised,
  children,
}: {
  pane: HTMLElement | null;
  /** Whether they are open while they have no place of their own. */
  raised: boolean;
  setRaised: (raised: boolean) => void;
  children: ReactNode;
}) => {
  const copy = useCopy(detailsCopy);
  const { t } = useI18n();
  if (pane) return createPortal(children, pane);
  return (
    <Sheet open={raised} onOpenChange={setRaised}>
      <SheetContent
        closeLabel={t("close")}
        aria-describedby={undefined}
        className="gap-0 overflow-y-auto p-0"
      >
        <SheetTitle className="sr-only">{copy.did}</SheetTitle>
        {children}
      </SheetContent>
    </Sheet>
  );
};
