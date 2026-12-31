import { useMutation } from "@tanstack/react-query";
import { Link, useNavigate } from "@tanstack/react-router";
import { Bell, Check, ShieldCheck } from "lucide-react";
import { useEngineName } from "../agents/engine-mark";
import { api } from "../api/client";
import { messageOf } from "../api/errors";
import type { RunAlert } from "../api/types";
import { Alert, EmptyState, StateBadge } from "../components/patterns";
import { Button } from "../components/ui/button";
import { formatDateTime, formatDuration } from "../format";
import { historyOf } from "../tasks/model";
import { RunActions, useRefresh } from "../tasks/run-actions";
import { useCopy, useI18n } from "../ui";
import { useNow } from "../use-now";
import { useWorkspace } from "../workspaces/context";
import { alertKinds, monitoringCopy, useAlertSentence } from "./copy";
import { orderAlerts } from "./model";
import { useAgentName } from "./use-agent-name";

/** The Runs that look stuck, each with what a person can do about it. */
export const Alerts = ({ alerts }: { alerts: readonly RunAlert[] }) => {
  const copy = useCopy(monitoringCopy);
  if (alerts.length === 0)
    return (
      <EmptyState icon={<ShieldCheck />} title={copy.noAlerts}>
        {copy.noAlertsBody}
      </EmptyState>
    );
  return (
    <ul className="grid min-w-0 grid-cols-[minmax(0,1fr)] gap-3">
      {orderAlerts(alerts).map((alert) => (
        <li key={alert.id}>
          <AlertCard alert={alert} />
        </li>
      ))}
    </ul>
  );
};

const AlertCard = ({ alert }: { alert: RunAlert }) => {
  const copy = useCopy(monitoringCopy);
  const kinds = useCopy(alertKinds);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const navigate = useNavigate();
  const agentName = useAgentName();
  const engineName = useEngineName();
  const sentence = useAlertSentence();
  const { task_id, run_id, acknowledged, started_at } = alert;
  const name = agentName(alert.agent_id, alert.role_kind);
  const acknowledge = useAcknowledge(alert);
  return (
    <article className="grid min-w-0 gap-2 rounded-lg border border-border bg-surface p-3 text-xs">
      <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
        <StateBadge tone={acknowledged ? "neutral" : "warning"}>
          {alert.kind === "notice_delivery_blocked" && (
            <Bell aria-hidden className="size-3" />
          )}
          {acknowledged ? copy.acknowledged : copy.alert}
        </StateBadge>
        <h3 className="min-w-0 text-[13px] font-semibold">
          <Link
            {...historyOf(workspace.id, alert)}
            className="underline decoration-border-strong underline-offset-4 hover:text-brand [overflow-wrap:anywhere]"
          >
            {kinds[alert.kind]}: {name}
          </Link>
        </h3>
        <time
          dateTime={started_at}
          title={formatDateTime(started_at, locale)}
          className="ml-auto shrink-0 text-[11px] text-faint tabular"
        >
          <Elapsed since={started_at} />
        </time>
      </div>
      <p className="text-foreground [overflow-wrap:anywhere]">
        {sentence(alert)}
      </p>
      <p className="flex min-w-0 flex-wrap gap-x-2.5 text-muted-foreground">
        <span className="[overflow-wrap:anywhere]">{alert.task_title}</span>
        <span className="text-faint">{engineName(alert.engine_kind)}</span>
      </p>
      {alert.may_act && (
        <RunActions
          run={{
            ws: workspace.id,
            task: task_id,
            id: run_id,
            role: alert.role_kind,
            name,
          }}
          redone={(run) =>
            void navigate(historyOf(workspace.id, { task_id, run_id: run }))
          }
        >
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={acknowledged || acknowledge.isPending}
            onClick={() => acknowledge.mutate()}
          >
            <Check aria-hidden />
            {acknowledged ? copy.acknowledged : copy.acknowledge}
          </Button>
        </RunActions>
      )}
      {acknowledge.error && <Alert>{messageOf(acknowledge.error)}</Alert>}
    </article>
  );
};

const useAcknowledge = ({ kind, task_id: task, run_id }: RunAlert) => {
  const { workspace } = useWorkspace();
  const refresh = useRefresh({ ws: workspace.id, task });
  return useMutation({
    mutationFn: () =>
      api.tasks.acknowledgeRunAlert(workspace.id, task, run_id, { kind }),
    // The button stays closed until the alert itself says so.
    onSuccess: () => refresh(),
  });
};

/** Alone here, so that each second draws nothing but this. */
const Elapsed = ({ since }: { since: string }) => {
  const copy = useCopy(monitoringCopy);
  const { locale } = useI18n();
  const now = useNow(1_000);
  return copy.lasting(
    formatDuration(Math.max(0, now - Date.parse(since)), locale),
  );
};
