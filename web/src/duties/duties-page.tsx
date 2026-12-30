import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link, useSearch } from "@tanstack/react-router";
import { CalendarClock, Plus } from "lucide-react";
import { useState } from "react";
import { api } from "../api/client";
import { messageOf } from "../api/errors";
import { queries } from "../api/queries";
import type { AdvanceConsent, Duty, DutyEvent, StopReason } from "../api/types";
import { CopyField } from "../components/copy-field";
import { ConfirmDialog, Loaded } from "../components/form";
import {
  Alert,
  Disclosure,
  EmptyState,
  Hint,
  MainColumn,
  Notice,
  Pre,
  RowList,
  ScreenHeader,
  StateBadge,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { formatDateTime, formatRelative, nameIn } from "../format";
import { cn } from "../lib/utils";
import { usePeople } from "../people";
import { localized, useCopy, useI18n } from "../ui";
import { useNow } from "../use-now";
import { useReveal } from "../use-reveal";
import { useWorkspace } from "../workspaces/context";
import { ConsentDialog } from "./consent-dialog";
import { dutyWords } from "./copy";
import { DutyDialog } from "./duty-dialog";
import { DutyFacts, useTriggerText } from "./duty-facts";
import { EnableDialog } from "./enable-dialog";
import { dutyActions, dutyTone, isLapsed } from "./model";

const text = localized(
  {
    title: "Duties",
    about:
      "A Duty starts ordinary Tasks at set times or when something happens. An Agent may draft one, but it runs only after its Requester has checked and enabled it.",
    add: "New Duty",
    empty: "No Duties yet",
    emptyBody: "Set one up for work that comes back or follows an event.",
    drafted: "An Agent drafted this.",
    requester: (name: string) => `Requester: ${name}`,
    noRequester: "No Requester",
    next: (when: string) => `next ${when}`,
    enable: "Enable…",
    stop: "Stop",
    takeOver: "Take over…",
    takeOverTitle: (duty: string) => `Take over “${duty}”`,
    takeOverBody:
      "You become its Requester, so the Tasks it starts run in your name. It stays stopped until you check it and enable it.",
    takeOverAction: "Take over",
    details: "What it does",
    consents: (count: number) => `Consents in advance (${count})`,
    consentsHelp: {
      personal: "Each covers one operation on one target until its end.",
      shared:
        "Only the Tenant's Owners and Administrators give them. Each covers one operation on one target until its end.",
    },
    addConsent: "Consent in advance…",
    ends: (when: string) => `ends ${when}`,
    lapsed: "Ended",
    events: (count: number) => `Recent events (${count})`,
    task: "Open the Task",
    gone: "The Duty that you came for no longer exists.",
  },
  {
    title: "職務",
    about:
      "職務は、決まった時刻や出来事をきっかけに、通常のタスクを始めます。エージェントが下書きすることもありますが、依頼者が確かめて有効にするまで動きません。",
    add: "新しい職務",
    empty: "職務はまだありません",
    emptyBody: "繰り返す作業や、出来事に合わせて始めたい作業を登録できます。",
    drafted: "エージェントが下書きしました。",
    requester: (name) => `依頼者: ${name}`,
    noRequester: "依頼者なし",
    next: (when) => `次回 ${when}`,
    enable: "有効にする…",
    stop: "停止",
    takeOver: "引き継ぐ…",
    takeOverTitle: (duty) => `「${duty}」を引き継ぐ`,
    takeOverBody:
      "あなたが依頼者になり、始まるタスクはあなたの依頼として動きます。内容を確かめて有効にするまでは、停止したままです。",
    takeOverAction: "引き継ぐ",
    details: "内容",
    consents: (count) => `事前の同意（${count}）`,
    consentsHelp: {
      personal: "1 件につき、1 つの対象への 1 つの操作を期限まで許可します。",
      shared:
        "テナントのオーナーと管理者だけが設定できます。1 件につき、1 つの対象への 1 つの操作を期限まで許可します。",
    },
    addConsent: "事前に同意する…",
    ends: (when) => `期限 ${when}`,
    lapsed: "終了",
    events: (count) => `最近のイベント（${count}）`,
    task: "タスクを開く",
    gone: "お探しの職務は、もうありません。",
  },
);

type Opened = { duty: Duty; dialog: "enable" | "takeOver" | "consent" };

export function DutiesPage() {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const { duty: named } = useSearch({ from: "/signed-in/w/$ws/duties" });
  const duties = useQuery(queries.duties(workspace.id));
  const [creating, setCreating] = useState(false);
  const [opened, setOpened] = useState<Opened>();
  const close = () => setOpened(undefined);
  const add = (
    <Button type="button" size="sm" onClick={() => setCreating(true)}>
      <Plus aria-hidden />
      {copy.add}
    </Button>
  );
  return (
    <>
      <ScreenHeader title={copy.title} actions={add} />
      <MainColumn>
        <Hint>{copy.about}</Hint>
        {named && duties.data?.every(({ id }) => id !== named) && (
          <Notice role="status">{copy.gone}</Notice>
        )}
        <Loaded query={duties}>
          {(all) =>
            all.length === 0 ? (
              <EmptyState
                icon={<CalendarClock />}
                title={copy.empty}
                action={add}
              >
                {copy.emptyBody}
              </EmptyState>
            ) : (
              <RowList>
                {all.map((duty) => (
                  <DutyRow
                    key={duty.id}
                    duty={duty}
                    named={duty.id === named}
                    open={(dialog) => setOpened({ duty, dialog })}
                  />
                ))}
              </RowList>
            )
          }
        </Loaded>
      </MainColumn>
      {creating && <DutyDialog close={() => setCreating(false)} />}
      {opened?.dialog === "enable" && (
        <EnableDialog duty={opened.duty} close={close} />
      )}
      {opened?.dialog === "takeOver" && (
        <TakeOverDialog duty={opened.duty} close={close} />
      )}
      {opened?.dialog === "consent" && (
        <ConsentDialog duty={opened.duty} close={close} />
      )}
    </>
  );
}

function DutyRow({
  duty,
  named,
  open,
}: {
  duty: Duty;
  /** Whether the person came for this one. */
  named: boolean;
  open: (dialog: Opened["dialog"]) => void;
}) {
  const copy = useCopy(text);
  const words = useCopy(dutyWords);
  const { locale } = useI18n();
  const client = useQueryClient();
  const now = useNow(30_000);
  const people = usePeople();
  const triggerText = useTriggerText();
  const { workspace, identity } = useWorkspace();
  const shared = workspace.tenant_kind === "shared";
  const may = dutyActions(duty, workspace, identity);
  const stop = useMutation({
    mutationFn: () => api.duties.stop(workspace.id, duty.id),
    onSuccess: () => client.invalidateQueries(queries.duties(workspace.id)),
  });
  const next = duty.status === "enabled" && duty.next_due_at;
  const row = useReveal<HTMLElement>(named);
  return (
    <article
      ref={row}
      aria-current={named || undefined}
      className={cn(
        "grid min-w-0 scroll-my-4 gap-2 py-3",
        named && "-mx-3 rounded-md bg-brand-soft px-3",
      )}
    >
      <div className="flex flex-wrap items-start justify-between gap-x-3 gap-y-2">
        <div className="grid min-w-0 flex-1 basis-64 gap-1">
          <h2 className="flex flex-wrap items-center gap-2 text-[13px] font-semibold [overflow-wrap:anywhere]">
            {duty.definition.title}
            <StateBadge tone={dutyTone[duty.status]}>
              {words.status[duty.status]}
            </StateBadge>
          </h2>
          <p className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
            {triggerText(duty.definition)}
            {next && (
              <>
                {" · "}
                <time dateTime={next} title={formatDateTime(next, locale)}>
                  {copy.next(formatRelative(next, now, locale))}
                </time>
              </>
            )}
          </p>
          <p className="text-[11px] text-faint">
            {[
              shared &&
                (duty.requester_identity_id === null
                  ? copy.noRequester
                  : copy.requester(people.nameOf(duty.requester_identity_id))),
              duty.drafted_by_run_id && copy.drafted,
            ]
              .filter(Boolean)
              .join(" · ")}
          </p>
        </div>
        <div className="flex flex-wrap gap-2">
          {may.takeOver && (
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => open("takeOver")}
            >
              {copy.takeOver}
            </Button>
          )}
          {may.enable && (
            <Button type="button" size="sm" onClick={() => open("enable")}>
              {copy.enable}
            </Button>
          )}
          {may.stop && (
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={stop.isPending}
              onClick={() => stop.mutate()}
            >
              {copy.stop}
            </Button>
          )}
        </div>
      </div>
      {duty.status === "stopped" && duty.stop_reason && (
        <Notice
          tone={duty.stop_reason === "requester_left" ? "warning" : "info"}
        >
          {words.stopReason[duty.stop_reason as StopReason] ?? duty.stop_reason}
        </Notice>
      )}
      {stop.isError && <Alert>{messageOf(stop.error)}</Alert>}
      <Disclosure summary={copy.details} open={named || undefined}>
        <Pre>{duty.definition.goal}</Pre>
        <DutyFacts definition={duty.definition} />
        {duty.webhook_url && (
          <CopyField label={words.webhookUrl} value={duty.webhook_url} />
        )}
      </Disclosure>
      {(may.consentInAdvance || duty.advance_consents.length > 0) && (
        <Disclosure summary={copy.consents(duty.advance_consents.length)}>
          <Hint>{copy.consentsHelp[workspace.tenant_kind]}</Hint>
          {duty.advance_consents.length > 0 && (
            <RowList>
              {duty.advance_consents.map((consent) => (
                <ConsentRow key={consent.id} consent={consent} now={now} />
              ))}
            </RowList>
          )}
          {may.consentInAdvance && (
            <Button
              type="button"
              variant="outline"
              size="sm"
              className="justify-self-start"
              onClick={() => open("consent")}
            >
              {copy.addConsent}
            </Button>
          )}
        </Disclosure>
      )}
      {duty.recent_events.length > 0 && (
        <Disclosure summary={copy.events(duty.recent_events.length)}>
          <RowList>
            {duty.recent_events.map((event) => (
              <EventRow key={event.id} event={event} />
            ))}
          </RowList>
        </Disclosure>
      )}
    </article>
  );
}

function ConsentRow({
  consent,
  now,
}: {
  consent: AdvanceConsent;
  now: number;
}) {
  const copy = useCopy(text);
  const words = useCopy(dutyWords);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const connections = useQuery(queries.connections(workspace.id)).data;
  const lapsed = isLapsed(consent, now);
  return (
    <div className="flex flex-wrap items-center gap-x-3 gap-y-1 py-2 text-xs">
      <span className="min-w-0 flex-1 basis-56 [overflow-wrap:anywhere]">
        {nameIn(
          connections,
          consent.connection_id,
          ({ name }) => name,
          words.unknown,
        )}{" "}
        <span className="font-mono text-muted-foreground">
          {consent.operation} {consent.target} ({consent.destination})
        </span>
      </span>
      <StateBadge tone={lapsed ? "neutral" : "warning"}>
        {lapsed
          ? copy.lapsed
          : copy.ends(formatDateTime(consent.expires_at, locale))}
      </StateBadge>
    </div>
  );
}

function EventRow({ event }: { event: DutyEvent }) {
  const copy = useCopy(text);
  const words = useCopy(dutyWords);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  return (
    <div className="flex flex-wrap items-center gap-x-3 gap-y-1 py-2 text-xs">
      <time
        dateTime={event.received_at}
        className="font-mono text-[11px] text-faint tabular"
      >
        {formatDateTime(event.received_at, locale)}
      </time>
      <span className="min-w-0 flex-1 basis-32 font-mono text-muted-foreground [overflow-wrap:anywhere]">
        {event.external_event_key}
      </span>
      {event.task_id ? (
        <Link
          to="/w/$ws/tasks/$task"
          params={{ ws: workspace.id, task: event.task_id }}
          aria-label={`${words.outcome[event.outcome]}: ${copy.task}`}
          className="underline underline-offset-2"
        >
          {words.outcome[event.outcome]}
        </Link>
      ) : (
        <span>{words.outcome[event.outcome]}</span>
      )}
      {event.reason && (
        <span className="w-full text-muted-foreground [overflow-wrap:anywhere]">
          {event.reason}
        </span>
      )}
    </div>
  );
}

/** Makes this person the Requester of a Duty that lost its own. */
export function TakeOverDialog({
  duty,
  close,
}: {
  duty: Duty;
  close: () => void;
}) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const takeOver = useMutation({
    mutationFn: () => api.duties.takeOver(workspace.id, duty.id),
    onSuccess: async () => {
      close();
      await client.invalidateQueries(queries.duties(workspace.id));
    },
  });
  return (
    <ConfirmDialog
      title={copy.takeOverTitle(duty.definition.title)}
      label={copy.takeOverAction}
      destructive={false}
      pending={takeOver.isPending}
      error={takeOver.error}
      confirm={() => takeOver.mutate()}
      close={close}
    >
      <p>{copy.takeOverBody}</p>
    </ConfirmDialog>
  );
}
