import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import {
  AlertTriangle,
  CalendarClock,
  ChevronRight,
  CircleHelp,
  Coins,
  Gauge,
  Inbox,
  KeyRound,
  ShieldQuestion,
  type LucideIcon,
} from "lucide-react";
import { queries } from "../api/queries";
import type { InboxItem, InboxItemKind } from "../api/types";
import { Loaded } from "../components/form";
import {
  EmptyState,
  Hint,
  MainColumn,
  RowList,
  ScreenHeader,
} from "../components/patterns";
import { formatDateTime, formatRelative } from "../format";
import { alertKinds } from "../monitoring/copy";
import { shellCopy } from "../shell/copy";
import { useTenant } from "../tenants/context";
import { hasOtherPlaces } from "../tenants/model";
import { useCopy, useI18n } from "../ui";
import { useNow } from "../use-now";
import { inboxCopy } from "./copy";
import { destinationOf, keyOf, orderInbox, titleOf } from "./model";

const icons: Record<InboxItemKind, LucideIcon> = {
  consent: ShieldQuestion,
  judge_question: CircleHelp,
  limit_reached: Gauge,
  budget_exhausted: Coins,
  duty_attention: CalendarClock,
  connection_reconnect: KeyRound,
  run_alert: AlertTriangle,
};

/** Everything that waits for this person, whichever Workspace it is in. */
export function InboxPage() {
  const copy = useCopy(inboxCopy);
  const shell = useCopy(shellCopy);
  const inbox = useQuery(queries.inbox());
  return (
    <>
      <ScreenHeader title={shell.inbox} />
      <MainColumn>
        <Loaded query={inbox}>
          {({ items, total }) =>
            items.length === 0 ? (
              <EmptyState icon={<Inbox />} title={copy.empty}>
                {copy.emptyBody}
              </EmptyState>
            ) : (
              <>
                <Hint>{copy.about}</Hint>
                <RowList>
                  {orderInbox(items).map((item) => (
                    <ItemRow key={keyOf(item)} item={item} />
                  ))}
                </RowList>
                {total > items.length && (
                  <Hint>{copy.rest(items.length, total)}</Hint>
                )}
              </>
            )
          }
        </Loaded>
      </MainColumn>
    </>
  );
}

function ItemRow({ item }: { item: InboxItem }) {
  const copy = useCopy(inboxCopy);
  const alerts = useCopy(alertKinds);
  const { locale } = useI18n();
  const { tenants, workspaces } = useTenant();
  const now = useNow(30_000);
  const Icon = icons[item.kind];
  const place = hasOtherPlaces(tenants, workspaces) && item.workspace_label;
  return (
    <Link
      {...destinationOf(item)}
      className="flex min-h-14 min-w-0 items-center gap-3 px-1.5 py-2.5 transition-colors duration-150 hover:bg-accent"
    >
      <Icon aria-hidden className="size-4 shrink-0 text-warning" />
      <span className="grid min-w-0 flex-1 gap-0.5">
        <span className="truncate text-[13px] font-medium">
          {titleOf(item)}
        </span>
        <span className="flex min-w-0 gap-2 text-xs text-muted-foreground">
          <span className="shrink-0">{copy.kinds[item.kind]}</span>
          {item.alert_kind && (
            <span className="truncate">{alerts[item.alert_kind]}</span>
          )}
          {place && <span className="truncate text-faint">{place}</span>}
        </span>
      </span>
      <time
        dateTime={item.created_at}
        title={formatDateTime(item.created_at, locale)}
        className="shrink-0 text-xs text-faint tabular"
      >
        {formatRelative(item.created_at, now, locale)}
      </time>
      <ChevronRight aria-hidden className="size-3.5 shrink-0 text-faint" />
    </Link>
  );
}
