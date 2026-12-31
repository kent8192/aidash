import { Link } from "@tanstack/react-router";
import { useState } from "react";
import type { MonitoringToolFailure } from "../api/types";
import { Hint, RowList } from "../components/patterns";
import { Button } from "../components/ui/button";
import { cn } from "../lib/utils";
import { historyOf } from "../tasks/model";
import { useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { monitoringCopy } from "./copy";
import { orderFailures } from "./model";

const FIRST = 8;

/** How often each tool failed, and the last Run in which it did. */
export const ToolFailures = ({ tools }: { tools: MonitoringToolFailure[] }) => {
  const copy = useCopy(monitoringCopy);
  const [all, setAll] = useState(false);
  if (tools.length === 0) return <Hint>{copy.noFailures}</Hint>;
  const ordered = orderFailures(tools);
  const shown = all ? ordered : ordered.slice(0, FIRST);
  const hidden = ordered.length - shown.length;
  return (
    <div className="grid min-w-0 gap-2">
      <RowList>
        {shown.map((tool) => (
          <ToolRow key={tool.tool_name} tool={tool} />
        ))}
      </RowList>
      {hidden > 0 && (
        <Button
          type="button"
          variant="ghost"
          size="sm"
          className="justify-self-start"
          onClick={() => setAll(true)}
        >
          {copy.more(hidden)}
        </Button>
      )}
    </div>
  );
};

const row =
  "grid min-h-10 min-w-0 grid-cols-[minmax(0,1fr)_auto] items-center gap-x-4 gap-y-1 px-1.5 py-2 text-xs sm:grid-cols-[minmax(0,14rem)_minmax(0,1fr)_3.5rem_11rem]";

const ToolRow = ({
  tool: {
    tool_name,
    total_calls,
    failed_calls,
    failure_rate,
    latest_failed_run,
  },
}: {
  tool: MonitoringToolFailure;
}) => {
  const copy = useCopy(monitoringCopy);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const count = new Intl.NumberFormat(locale);
  const rate = new Intl.NumberFormat(locale, {
    style: "percent",
    maximumFractionDigits: failure_rate > 0 && failure_rate < 0.1 ? 1 : 0,
  }).format(failure_rate);
  const cells = (
    <>
      <span className="truncate font-mono">{tool_name}</span>
      <span
        aria-hidden
        className="order-last col-span-2 h-2 overflow-hidden rounded-sm bg-raised sm:order-none sm:col-span-1"
      >
        <span
          className="block h-full rounded-r-sm bg-destructive"
          style={{ width: `${Math.min(1, failure_rate) * 100}%` }}
        />
      </span>
      <span className="text-right font-medium tabular">{rate}</span>
      <span className="col-span-2 text-muted-foreground tabular sm:col-span-1 sm:text-right">
        {copy.failedOf(count.format(failed_calls), count.format(total_calls))}
      </span>
    </>
  );
  return latest_failed_run ? (
    <Link
      {...historyOf(workspace.id, latest_failed_run)}
      className={cn(row, "transition-colors duration-150 hover:bg-accent")}
    >
      {cells}
    </Link>
  ) : (
    <div className={row}>{cells}</div>
  );
};
