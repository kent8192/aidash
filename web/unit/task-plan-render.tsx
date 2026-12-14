import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { renderToStaticMarkup } from "react-dom/server";
import { LocaleContext } from "../src/ui";
import { TaskPlanGraph } from "../src/topology/task-plan";
import { ThreadTopology } from "../src/topology/thread-view";
import type { Snapshot, TaskPlanSnapshot } from "../src/topology/api";

export function renderTaskPlan(options: {
  snapshot: TaskPlanSnapshot;
  canWrite?: boolean;
  canSave?: boolean;
  unconfirmed?: boolean;
  locale?: "en-US" | "ja-JP";
}) {
  const client = new QueryClient();
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <LocaleContext.Provider value={options.locale ?? "en-US"}>
        <TaskPlanGraph
          id="thread-1"
          snapshot={options.snapshot}
          canWrite={options.canWrite ?? true}
          canSave={options.canSave ?? true}
          unconfirmed={options.unconfirmed ?? false}
        />
      </LocaleContext.Provider>
    </QueryClientProvider>,
  );
}

export function renderThreadTopology(options: {
  snapshot: Snapshot;
  canSave?: boolean;
  locale?: "en-US" | "ja-JP";
}) {
  const client = new QueryClient();
  // QueryClient key uses transportGeneration() (starts at 0).
  client.setQueryData(["thread-topology", 0, "thread-1"], options.snapshot);
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <LocaleContext.Provider value={options.locale ?? "en-US"}>
        <ThreadTopology
          id="thread-1"
          canSave={options.canSave ?? true}
          exchange={() => {}}
        />
      </LocaleContext.Provider>
    </QueryClientProvider>,
  );
}
