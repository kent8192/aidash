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
      "Duties automatically launch Tasks on a schedule or in response to events. Agents may draft Duties, but nothing executes until the Requester reviews and enables it.",
    add: "Create Duty",
    empty: "No Duties configured",
    emptyBody:
      "Create a Duty to automate recurring schedules or event-driven workflows.",
    drafted: "Drafted by an Agent",
    requester: (name: string) => `Requester: ${name}`,
    noRequester: "Unassigned requester",
    next: (when: string) => `next run ${when}`,
    enable: "Review & enable…",
    stop: "Pause",
    takeOver: "Take ownership…",
    takeOverTitle: (duty: string) => `Take ownership of "${duty}"`,
    takeOverBody:
      "You will become the Requester and future Tasks will run under your authority. The Duty remains paused until you review and enable it.",
    takeOverAction: "Take ownership",
    details: "Configuration",
    consents: (count: number) => `Advance consents (${count})`,
    consentsHelp: {
      personal:
        "Each grant pre-authorizes one exact operation and target until expiration.",
      shared:
        "Managed by Tenant Owners and Administrators. Each grant pre-authorizes one exact operation and target until expiration.",
    },
    addConsent: "Add advance consent…",
    ends: (when: string) => `expires ${when}`,
    lapsed: "Expired",
    events: (count: number) => `Event log (${count})`,
    task: "View Task",
    gone: "The requested Duty no longer exists.",
  },
  {
    title: "定期タスク",
    about:
      "スケジュールや外部イベントをトリガーに通常タスクを自動起動します。エージェントが下書きを作成できますが、依頼者が内容を確認し有効化するまで実行されません。",
    add: "定期タスクを作成",
    empty: "定期タスクがありません",
    emptyBody: "定期実行やイベント駆動の自動化ワークフローを登録できます。",
    drafted: "エージェントによる下書き",
    requester: (name) => `依頼者: ${name}`,
    noRequester: "依頼者未設定",
    next: (when) => `次回予定: ${when}`,
    enable: "確認して有効化…",
    stop: "停止",
    takeOver: "引き継ぐ…",
    takeOverTitle: (duty) => `「${duty}」を引き継ぐ`,
    takeOverBody:
      "あなたが依頼者となり、起動されるタスクはあなたの権限で実行されます。確認して有効化するまで停止状態が維持されます。",
    takeOverAction: "引き継ぐ",
    details: "設定詳細",
    consents: (count) => `事前承認（${count}）`,
    consentsHelp: {
      personal:
        "1 件につき、指定した単一の対象・操作を有効期限まで自動承認します。",
      shared:
        "テナントオーナーおよび管理者のみ設定できます。1 件につき、単一の対象・操作を有効期限まで自動承認します。",
    },
    addConsent: "事前承認を追加…",
    ends: (when) => `期限: ${when}`,
    lapsed: "期限切れ",
    events: (count) => `最近のイベント（${count}）`,
    task: "タスクを開く",
    gone: "指定された定期タスクは削除されています。",
  },
);

type Opened = { duty: Duty; dialog: "enable" | "takeOver" | "consent" };

export const DutiesPage = () => {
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
};

const DutyRow = ({
  duty,
  named,
  open,
}: {
  duty: Duty;
  /** Whether the person came for this one. */
  named: boolean;
  open: (dialog: Opened["dialog"]) => void;
}) => {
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
};

const ConsentRow = ({
  consent,
  now,
}: {
  consent: AdvanceConsent;
  now: number;
}) => {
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
};

const EventRow = ({ event }: { event: DutyEvent }) => {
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
};

/** Makes this person the Requester of a Duty that lost its own. */
export const TakeOverDialog = ({
  duty,
  close,
}: {
  duty: Duty;
  close: () => void;
}) => {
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
};
