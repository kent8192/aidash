import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { historyOf } from "../tasks/model";
import { useState } from "react";
import { queries } from "../api/queries";
import type { WorkspaceMonitoring } from "../api/types";
import { FilterTabs } from "../components/filter-tabs";
import { Loaded } from "../components/form";
import {
  Hint,
  MainColumn,
  Notice,
  ScreenHeader,
  Section,
} from "../components/patterns";
import {
  formatBytes,
  formatCredits,
  formatDateTime,
  formatDuration,
  formatTime,
} from "../format";
import { cn } from "../lib/utils";
import { shellCopy } from "../shell/copy";
import { useCopy, useI18n } from "../ui";
import { costWords } from "../usage/model";
import { useWorkspace } from "../workspaces/context";
import { Alerts } from "./alerts";
import { monitoringCopy } from "./copy";
import { DEFAULT_WINDOW, missingBefore, windows, type Window } from "./model";
import { TimeChart } from "./time-chart";
import { ToolFailures } from "./tool-failures";

/** How the Runs of the Workspace are doing, what looks wrong first. */
export const MonitoringPage = () => {
  const copy = useCopy(monitoringCopy);
  const shell = useCopy(shellCopy);
  const { workspace } = useWorkspace();
  const [span, setSpan] = useState<Window>(DEFAULT_WINDOW);
  const query = useQuery({
    ...queries.monitoring(workspace.id, Number(span)),
    // Another window takes the place of this one without an empty screen in
    // between, but nothing is shown that belongs to another Workspace.
    placeholderData: (before, from) =>
      from?.queryKey[1] === workspace.id ? before : undefined,
  });
  return (
    <>
      <ScreenHeader
        title={shell.monitoring}
        status={<Refresh failed={query.isRefetchError} />}
        actions={
          <FilterTabs
            label={copy.window}
            value={span}
            onChange={setSpan}
            options={windows.map((value) => ({
              value,
              label: copy.windows[value],
            }))}
          />
        }
      />
      <MainColumn wide>
        <Loaded query={query}>
          {(monitoring) => (
            <div
              aria-busy={query.isPlaceholderData}
              className={cn(
                "grid min-w-0 grid-cols-[minmax(0,1fr)] gap-6 transition-opacity",
                query.isPlaceholderData && "opacity-60",
              )}
            >
              <Panels monitoring={monitoring} />
            </div>
          )}
        </Loaded>
      </MainColumn>
    </>
  );
};

const Refresh = ({ failed }: { failed: boolean }) => {
  const copy = useCopy(monitoringCopy);
  return (
    <span
      className={cn(
        "inline-flex items-center gap-1.5 text-[11px]",
        failed ? "text-warning" : "text-faint",
      )}
    >
      <span
        aria-hidden
        className={cn(
          "size-2 shrink-0 rounded-[2px] bg-current",
          !failed && "text-brand motion-safe:animate-pulse",
        )}
      />
      {failed ? copy.refreshFailed : copy.live}
    </span>
  );
};

const Panels = ({ monitoring }: { monitoring: WorkspaceMonitoring }) => {
  const copy = useCopy(monitoringCopy);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  return (
    <>
      <Section title={copy.alerts} description={copy.alertsBody}>
        <Alerts alerts={monitoring.alerts} />
      </Section>
      {monitoring.scratch?.length ? (
        <Section title={copy.scratch}>
          <div className="max-h-80 divide-y overflow-y-auto">
            {monitoring.scratch.map(
              ({
                run,
                image,
                saved_at,
                archive_bytes,
                failed_at,
                recovery_gap,
              }) => (
                <Link
                  key={run.run_id}
                  {...historyOf(workspace.id, run)}
                  className="flex flex-wrap items-center gap-x-4 gap-y-1 px-2 py-2 text-xs hover:bg-accent"
                >
                  <span className="mr-auto truncate font-medium">
                    {run.task_title} · {run.agent_id}
                  </span>
                  {image && (
                    <code className="max-w-xs truncate" title={image}>
                      {image}
                    </code>
                  )}
                  {failed_at && (
                    <span className="text-destructive">
                      {copy.failedSave} {formatDateTime(failed_at, locale)}
                    </span>
                  )}
                  {recovery_gap && (
                    <span className="text-destructive">{copy.gap}</span>
                  )}
                  <span className="tabular text-muted-foreground">
                    {copy.saved}{" "}
                    {saved_at ? formatDateTime(saved_at, locale) : "—"}
                  </span>
                  {archive_bytes !== null && (
                    <span className="tabular">
                      {formatBytes(archive_bytes, locale)}
                    </span>
                  )}
                </Link>
              ),
            )}
          </div>
        </Section>
      ) : null}
      {monitoring.notice_delivery && (
        <Delivery metrics={monitoring.notice_delivery} />
      )}
      <Section title={copy.states} description={copy.statesBody}>
        <States monitoring={monitoring} />
      </Section>
      <Section title={copy.latency} description={copy.latencyBody}>
        <Latency buckets={monitoring.reply_latency_series} />
      </Section>
      <Section title={copy.failures} description={copy.failuresBody}>
        <ToolFailures tools={monitoring.tool_failures} />
      </Section>
      <Section title={copy.usage} description={copy.usageBody}>
        <Usage buckets={monitoring.usage_series} />
      </Section>
    </>
  );
};

const Delivery = ({
  metrics,
}: {
  metrics: NonNullable<WorkspaceMonitoring["notice_delivery"]>;
}) => {
  const copy = useCopy(monitoringCopy);
  const { locale } = useI18n();
  const count = new Intl.NumberFormat(locale);
  const latency = (value: number | null) =>
    value === null ? "—" : `${count.format(value)} ms`;
  const items = [
    ["p50", latency(metrics.p50_ms)],
    ["p95", latency(metrics.p95_ms)],
    [copy.interruptions, count.format(metrics.interruptions)],
    [copy.downgraded, count.format(metrics.downgraded)],
    [copy.deferred, count.format(metrics.deferred)],
    [copy.peers, count.format(metrics.peer_waiting_runs)],
  ];
  return (
    <Section title={copy.delivery} description={copy.deliveryHelp}>
      <dl className="grid grid-cols-2 gap-3 rounded-lg border border-border bg-surface p-3 sm:grid-cols-3 xl:grid-cols-6">
        {items.map(([label, value]) => (
          <div key={label} className="grid content-between gap-1">
            <dt className="text-xs text-muted-foreground">{label}</dt>
            <dd className="font-mono text-sm font-semibold tabular">{value}</dd>
          </div>
        ))}
      </dl>
    </Section>
  );
};

const States = ({ monitoring }: { monitoring: WorkspaceMonitoring }) => {
  const copy = useCopy(monitoringCopy);
  const { locale } = useI18n();
  const count = new Intl.NumberFormat(locale);
  const { state_series } = monitoring;
  const missing = missingBefore(monitoring);
  const wasActive = state_series.some(
    ({ ready, running, waiting, stalled }) =>
      ready + running + waiting + stalled > 0,
  );
  return (
    <div className="grid min-w-0 gap-3">
      {missing && (
        <Notice>
          {missing === "never"
            ? copy.neverRecorded
            : copy.recordedSince(formatDateTime(missing.since, locale))}
        </Notice>
      )}
      {wasActive ? (
        <TimeChart
          title={copy.states}
          buckets={state_series}
          shape="bars"
          whole
          format={count.format}
          runOf={({ focus_run }) => focus_run}
          series={[
            {
              label: copy.state.ready,
              color: "var(--edge)",
              value: ({ ready }) => ready,
            },
            {
              label: copy.state.running,
              color: "var(--graph-board)",
              value: ({ running }) => running,
            },
            {
              label: copy.state.waiting,
              color: "var(--graph-claim)",
              value: ({ waiting }) => waiting,
            },
            {
              label: copy.state.stalled,
              color: "var(--destructive)",
              value: ({ stalled }) => stalled,
            },
          ]}
        />
      ) : (
        missing !== "never" && <Hint>{copy.noStates}</Hint>
      )}
    </div>
  );
};

const Latency = ({
  buckets,
}: {
  buckets: WorkspaceMonitoring["reply_latency_series"];
}) => {
  const copy = useCopy(monitoringCopy);
  const { locale } = useI18n();
  if (!buckets.some(({ sample_count }) => sample_count > 0))
    return <Hint>{copy.noLatency}</Hint>;
  const inSeconds = (value: number | null) =>
    value === null ? null : value / 1000;
  return (
    <TimeChart
      title={copy.latency}
      buckets={buckets}
      shape="lines"
      format={(value) => formatDuration(value * 1000, locale)}
      tick={(value) => formatTime(value, "second", locale)}
      runOf={({ slowest_run }) => slowest_run}
      series={[
        {
          label: copy.p50,
          color: "var(--graph-board)",
          value: ({ p50_ms }) => inSeconds(p50_ms),
        },
        {
          label: copy.p95,
          color: "var(--graph-judgment)",
          dashed: true,
          value: ({ p95_ms }) => inSeconds(p95_ms),
        },
      ]}
    />
  );
};

const NANOCREDITS = 1_000_000_000;

/** Tokens and credits differ too much in size to share one scale. */
const Usage = ({
  buckets,
}: {
  buckets: WorkspaceMonitoring["usage_series"];
}) => {
  const copy = useCopy(monitoringCopy);
  const words = useCopy(costWords);
  const { locale } = useI18n();
  const count = new Intl.NumberFormat(locale);
  const compact = new Intl.NumberFormat(locale, {
    notation: "compact",
    maximumFractionDigits: 1,
  });
  if (
    !buckets.some(
      ({
        input_tokens,
        output_tokens,
        spent_nanocredits,
        unknown_cost_calls,
        included_calls,
      }) =>
        input_tokens +
          output_tokens +
          spent_nanocredits +
          unknown_cost_calls +
          included_calls >
        0,
    )
  )
    return <Hint>{copy.noUsage}</Hint>;
  const included = buckets.reduce((sum, b) => sum + b.included_calls, 0);
  const unknown = buckets.reduce((sum, b) => sum + b.unknown_cost_calls, 0);
  const uncounted = (
    [
      [words.included, included],
      [words.unknown, unknown],
    ] as const
  )
    .filter(([, calls]) => calls > 0)
    .map(([label, calls]) => `${label}: ${words.calls(calls)}`);
  return (
    <div className="grid min-w-0 grid-cols-[minmax(0,1fr)] gap-6 lg:grid-cols-2">
      <Section level={3} title={copy.tokens}>
        <TimeChart
          title={copy.tokens}
          buckets={buckets}
          shape="bars"
          whole
          format={count.format}
          tick={compact.format}
          runOf={({ top_run }) => top_run}
          series={[
            {
              label: copy.input,
              color: "var(--graph-board)",
              value: ({ input_tokens }) => input_tokens,
            },
            {
              label: copy.output,
              color: "var(--graph-claim)",
              value: ({ output_tokens }) => output_tokens,
            },
          ]}
        />
      </Section>
      <Section level={3} title={copy.credits} className="lg:border-t-0 lg:pt-0">
        <div className="grid min-w-0 gap-2">
          <TimeChart
            title={copy.credits}
            buckets={buckets}
            shape="bars"
            format={(value) => formatCredits(value * NANOCREDITS, locale)}
            runOf={({ top_run }) => top_run}
            series={[
              {
                label: copy.credits,
                color: "var(--graph-artifact)",
                value: ({ spent_nanocredits }) =>
                  spent_nanocredits / NANOCREDITS,
              },
            ]}
          />
          {uncounted.length > 0 && <Hint>{uncounted.join(" · ")}</Hint>}
        </div>
      </Section>
    </div>
  );
};
