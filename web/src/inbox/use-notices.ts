import { useEffect, useEffectEvent, useRef } from "react";
import type { InboxResponse } from "../api/types";
import { desktop, desktopAvailable } from "../desktop";
import { useCopy } from "../ui";
import { inboxCopy } from "./copy";
import { keyOf, newItems, titleOf } from "./model";

/**
 * Tells the person through their operating system what has begun to wait. Only
 * the desktop app can; a browser shows the count beside the Inbox.
 */
export const useInboxNotices = (inbox: InboxResponse | undefined): void => {
  const copy = useCopy(inboxCopy);
  const known = useRef<ReadonlySet<string> | null>(null);
  const tell = useEffectEvent(({ items, total }: InboxResponse) => {
    const arrived = newItems(known.current, items);
    known.current = new Set(items.map(keyOf));
    const [first] = arrived;
    const notice = first && {
      title:
        arrived.length === 1
          ? copy.kinds[first.kind]
          : copy.arrived(arrived.length),
      body: arrived.slice(0, 3).map(titleOf).join("\n"),
    };
    // Without the system's leave to show it, the Inbox still says it all.
    void desktop.showWaiting(total, notice ?? null).catch(() => {});
  });
  useEffect(() => {
    if (inbox && desktopAvailable()) tell(inbox);
  }, [inbox]);
};
